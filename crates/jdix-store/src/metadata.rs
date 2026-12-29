use crate::{Client, Compression, Error, Object};
use base64::prelude::*;
use ed25519_dalek::{Signature, VerifyingKey};
use std::collections::HashMap;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::{
    io,
    panic::{RefUnwindSafe, UnwindSafe},
    path::Path,
    sync::Arc,
};

pub(crate) const PREFIX: &str = "/nix/store/";
pub(crate) const ALPHABET: &[u8; 32] = b"0123456789abcdfghijklmnpqrsvwxyz";

pub(crate) fn path_hash(path: &str) -> Option<&str> {
    let (hash, name) = path.strip_prefix(PREFIX)?.split_once('-')?;
    (hash.len() == 32
        && hash.bytes().all(|b| ALPHABET.contains(&b))
        && (1..=211).contains(&name.len())
        && !matches!(name, "." | "..")
        && !name.starts_with(".-")
        && !name.starts_with("..-")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+-._?=".contains(&b)))
    .then_some(hash)
}

pub(super) fn digest(hash: &str) -> bool {
    hash.len() == 52
        && matches!(hash.as_bytes()[0], b'0' | b'1')
        && hash.bytes().all(|b| ALPHABET.contains(&b))
}

fn archive_uuid(name: &str) -> bool {
    name.len() == 36
        && name.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => matches!(byte, b'0'..=b'9' | b'a'..=b'f'),
        })
}

fn sha256_hash(value: &str, invalid: &'static str) -> Result<String, &'static str> {
    let hash = value.strip_prefix("sha256:").ok_or(invalid)?;
    if digest(hash) {
        return Ok(value.to_owned());
    }
    let bytes = crate::identity::decode_hex::<32>(hash).ok_or(invalid)?;
    let mut canonical = String::from("sha256:");
    crate::identity::append_nix32(&mut canonical, &bytes);
    Ok(canonical)
}

// Transfers and decoded NARs are hashed into separate temporary files.
pub(crate) const MAX_NAR_SIZE: u64 = 4 << 30;
/// A transfer of this size is allowed for every NAR, however small.
const MIN_TRANSFER_LIMIT: u64 = 1 << 30;

/// The limit on the bytes transferred for a NAR of this signed size. FileSize
/// is unsigned, so only the signed size justifies more than
/// [MIN_TRANSFER_LIMIT]. Archives that don't compress, such as a pnpm store
/// that is compressed already, transfer a little more than their NAR; bzip2
/// adds the most, about 1%.
pub(crate) fn transfer_limit(nar_size: u64) -> u64 {
    let nar_size = nar_size.min(MAX_NAR_SIZE);
    (nar_size + nar_size / 64).max(MIN_TRANSFER_LIMIT)
}

/// The per-closure limit on transferred bytes and on signed NAR sizes.
pub(crate) const MAX_CLOSURE_SIZE: u64 = 16 << 30;

fn parse_key(public_key: &str) -> Result<(String, VerifyingKey), Error> {
    let (name, encoded) = public_key.split_once(':').ok_or(Error::InvalidKey)?;
    let bytes = BASE64_STANDARD
        .decode(encoded)
        .map_err(|_| Error::InvalidKey)?;
    let key = VerifyingKey::from_bytes(&bytes.try_into().map_err(|_| Error::InvalidKey)?)
        .map_err(|_| Error::InvalidKey)?;
    if name.is_empty() || key.is_weak() {
        return Err(Error::InvalidKey);
    }
    Ok((name.into(), key))
}

impl Client {
    /// Use a trusted key in `name:base64` form, supplied independently of the cache.
    pub fn new(public_key: &str) -> Result<Self, Error> {
        Self::with_keys(&[public_key])
    }

    /// Trust each key in `name:base64` form, as Nix's `trusted-public-keys`
    /// setting lists them. A narinfo needs a valid signature from any one.
    /// Every key must be valid. With none, every narinfo is refused.
    pub fn with_keys(public_keys: &[&str]) -> Result<Self, Error> {
        let keys = public_keys
            .iter()
            .map(|public_key| parse_key(public_key))
            .collect::<Result<_, _>>()?;
        Ok(Self::from_keys(keys))
    }

    fn from_keys(keys: Vec<(String, VerifyingKey)>) -> Self {
        Self {
            keys,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            tree_check: None,
        }
    }

    /// Also pass the store path and the tree of each object that an install
    /// downloads to `check`, after the tree matched its signed NAR and before
    /// anything is published. If it returns an error, the object is not
    /// installed, and [Error::Store] has that error as its source. Objects
    /// that are in the store already are not checked. Installs can run `check`
    /// on several threads. The same goes for the download of
    /// `Client::replace_damaged`. A client that has a check already runs that
    /// first, and then this one.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn with_tree_check(
        mut self,
        check: impl Fn(&str, &Path) -> io::Result<()>
        + Send
        + Sync
        + UnwindSafe
        + RefUnwindSafe
        + 'static,
    ) -> Self {
        self.tree_check = Some(match self.tree_check.take() {
            Some(first) => Arc::new(move |path: &str, tree: &Path| {
                first(path, tree)?;
                check(path, tree)
            }),
            None => Arc::new(check),
        });
        self
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn tree_check(&self) -> Option<&crate::TreeCheck> {
        self.tree_check.as_deref()
    }

    fn verifies(&self, fingerprint: &str, sig: &str) -> bool {
        let Some((name, encoded)) = sig.split_once(':') else {
            return false;
        };
        let Some(signature) = BASE64_STANDARD
            .decode(encoded)
            .ok()
            .and_then(|bytes| Signature::from_slice(&bytes).ok())
        else {
            return false;
        };
        self.keys.iter().any(|(trusted, key)| {
            trusted == name
                && key
                    .verify_strict(fingerprint.as_bytes(), &signature)
                    .is_ok()
        })
    }

    /// Check a narinfo that a caller kept, as an install does with one from a
    /// cache, and return the store path it is for. `key` is the one it was
    /// fetched with, `<hash>.narinfo`.
    ///
    /// Returns None if other keys than this client's signed it. Everything else
    /// that an install would refuse is an error, such as a wrong signature under
    /// the name of a trusted key.
    pub fn check_narinfo(&self, key: &str, text: &str) -> Result<Option<String>, Error> {
        let path = text
            .lines()
            .find_map(|line| line.strip_prefix("StorePath: "))
            .filter(|path| {
                path_hash(path).is_some_and(|hash| key.strip_suffix(".narinfo") == Some(hash))
            })
            .ok_or(Error::InvalidPath)?;
        let mut signers = text
            .lines()
            .filter_map(|line| line.strip_prefix("Sig: ")?.split_once(':'))
            .map(|(name, _)| name)
            .peekable();
        let foreign = signers.peek().is_some()
            && signers.all(|name| self.keys.iter().all(|(trusted, _)| trusted != name));
        match self.parse_with(path, text, !foreign) {
            Ok(_) => Ok((!foreign).then(|| path.to_owned())),
            Err(reason) => Err(Error::Metadata {
                path: path.to_owned(),
                reason,
            }),
        }
    }

    pub(crate) fn parse(&self, path: &str, text: &str) -> Result<Object, &'static str> {
        self.parse_with(path, text, true)
    }

    /// [Self::parse] without checking any signature, for metadata this
    /// store recorded after it was authenticated, and only to register a
    /// root against: a root retains an object and authorizes nothing.
    pub(crate) fn parse_recorded(path: &str, text: &str) -> Result<Object, &'static str> {
        Self::from_keys(Vec::new()).parse_with(path, text, false)
    }

    fn parse_with(&self, path: &str, text: &str, verify: bool) -> Result<Object, &'static str> {
        let mut fields = HashMap::new();
        let mut signatures = Vec::new();
        for line in text.lines() {
            let (key, value) = line.split_once(": ").ok_or("malformed narinfo")?;
            if key == "Sig" {
                if signatures.len() >= 16 {
                    return Err("too many signatures");
                }
                signatures.push(value);
            } else if fields.insert(key, value).is_some() {
                return Err("duplicate narinfo field");
            }
        }
        let field = |key| fields.get(key).copied().ok_or("missing narinfo field");
        if field("StorePath")? != path {
            return Err("store path mismatch");
        }
        let size = |value: &str, limit, refused| {
            let size = value.parse::<u64>().map_err(|_| "invalid size")?;
            if !(1..=limit).contains(&size) || size.to_string() != value {
                return Err(refused);
            }
            Ok(size)
        };
        let nar_hash = sha256_hash(
            field("NarHash")?,
            "expected a SHA-256 hash in Nix base32 or lowercase hex",
        )?;
        let nar_size = size(
            field("NarSize")?,
            MAX_NAR_SIZE,
            "invalid or excessive NarSize",
        )?;
        let mut references = Vec::new();
        for name in fields
            .get("References")
            .copied()
            .unwrap_or("")
            .split_ascii_whitespace()
        {
            let reference = format!("{PREFIX}{name}");
            path_hash(&reference).ok_or("invalid reference")?;
            references.push(reference);
        }
        references.sort_unstable();
        if references.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err("duplicate reference");
        }
        let fingerprint = format!("1;{path};{nar_hash};{nar_size};{}", references.join(","));
        if verify
            && !signatures
                .iter()
                .any(|sig| self.verifies(&fingerprint, sig))
        {
            return Err("no valid trusted signature");
        }

        // Transport fields are unsigned. Never hand arbitrary URLs to the caller.
        let (compression, suffix) = match field("Compression")? {
            "zstd" => (Compression::Zstd, ".nar.zst"),
            "xz" => (Compression::Xz, ".nar.xz"),
            "bzip2" => (Compression::Bzip2, ".nar.bz2"),
            "none" => (Compression::None, ".nar"),
            _ => return Err("unsupported compression"),
        };
        let url = field("URL")?;
        if !url
            .strip_prefix("nar/")
            .and_then(|s| s.strip_suffix(suffix))
            .is_some_and(|name| digest(name) || archive_uuid(name))
        {
            return Err("invalid archive URL");
        }
        Ok(Object {
            store_path: path.into(),
            nar_hash,
            nar_size,
            references,
            url: url.into(),
            compression,
            // Some caches don't state these. They are unsigned, and the signed fields
            // decide what is installed.
            file_hash: match field("FileHash") {
                Ok(hash) => sha256_hash(
                    hash,
                    "expected a SHA-256 file hash in Nix base32 or lowercase hex",
                )?,
                Err(_) => String::new(),
            },
            file_size: match field("FileSize") {
                Ok(value) => size(
                    value,
                    transfer_limit(nar_size),
                    "invalid or excessive FileSize",
                )?,
                Err(_) => 0,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leading_periods_are_allowed_except_for_reserved_names() {
        let valid =
            |name| path_hash(&format!("{PREFIX}00000000000000000000000000000000-{name}")).is_some();
        for name in [".foo", "..foo", "...", ".config-1"] {
            assert!(valid(name));
        }
        for name in [".", "..", ".-foo", "..-foo", "../nested"] {
            assert!(!valid(name));
        }
    }

    #[test]
    fn no_trusted_keys_trusts_no_signature() {
        use ed25519_dalek::{Signer, SigningKey};
        let signer = SigningKey::from_bytes(&[7; 32]);
        let public = BASE64_STANDARD.encode(signer.verifying_key().as_bytes());
        let sig = BASE64_STANDARD.encode(signer.sign(b"fingerprint").to_bytes());
        let sig = format!("test:{sig}");
        let keyed = Client::with_keys(&[&format!("test:{public}")]).unwrap();
        assert!(keyed.verifies("fingerprint", &sig));
        assert!(
            !Client::with_keys(&[])
                .unwrap()
                .verifies("fingerprint", &sig)
        );
    }

    #[test]
    fn a_kept_narinfo_is_checked_against_the_current_keys() {
        use ed25519_dalek::{Signer, SigningKey};
        let (hash, nar) = ("0".repeat(32), "0".repeat(52));
        let (path, key) = (format!("{PREFIX}{hash}-a"), format!("{hash}.narinfo"));
        let sign = |name: &str, secret: u8| {
            let signer = SigningKey::from_bytes(&[secret; 32]);
            let signature = signer.sign(format!("1;{path};sha256:{nar};1;").as_bytes());
            format!(
                "Sig: {name}:{}\n",
                BASE64_STANDARD.encode(signature.to_bytes())
            )
        };
        let public = SigningKey::from_bytes(&[7; 32]).verifying_key();
        let public = BASE64_STANDARD.encode(public.as_bytes());
        let client = Client::new(&format!("ours:{public}")).unwrap();
        let unsigned = format!(
            "StorePath: {path}\nURL: nar/{nar}.nar\nCompression: none\n\
             FileHash: sha256:{nar}\nFileSize: 1\nNarHash: sha256:{nar}\nNarSize: 1\n"
        );
        let check = |text: &str| client.check_narinfo(&key, text);
        let (ours, theirs) = (sign("ours", 7), sign("theirs", 8));
        for sigs in [ours.clone(), format!("{theirs}{ours}")] {
            let found = check(&format!("{unsigned}{sigs}")).unwrap();
            assert_eq!(found.as_deref(), Some(&*path));
        }
        assert_eq!(check(&format!("{unsigned}{theirs}")).unwrap(), None);
        // No signature, one by another key under our key's name, other contents,
        // and nonsense that another key would have signed.
        let bigger = unsigned.replace("NarSize: 1", "NarSize: 2");
        for bad in [
            unsigned.clone(),
            format!("{unsigned}{}", sign("ours", 8)),
            format!("{unsigned}{}{theirs}", sign("ours", 8)),
            format!("{bigger}{ours}"),
            format!("{unsigned}{theirs}cut"),
        ] {
            assert!(matches!(check(&bad), Err(Error::Metadata { .. })), "{bad}");
        }
        let other = format!("{}.narinfo", "1".repeat(32));
        let good = format!("{unsigned}{ours}");
        assert!(matches!(
            client.check_narinfo(&other, &good),
            Err(Error::InvalidPath)
        ));
        assert!(matches!(check(""), Err(Error::InvalidPath)));
    }

    #[test]
    fn lowercase_hex_nar_hash_canonicalizes_to_nix32_before_signature_verification() {
        use ed25519_dalek::{Signer, SigningKey};
        use sha2::{Digest, Sha256};

        let path = "/nix/store/00000000000000000000000000000000-example";
        let raw: [u8; 32] = Sha256::digest(b"synthetic-nar").into();
        let hex_digest = crate::identity::hex(&raw);
        let hex_hash = format!("sha256:{hex_digest}");
        let mut nix32_digest = String::new();
        crate::identity::append_nix32(&mut nix32_digest, &raw);
        let canonical_hash = format!("sha256:{nix32_digest}");

        let signer = SigningKey::from_bytes(&[7; 32]);
        let public = BASE64_STANDARD.encode(signer.verifying_key().as_bytes());
        let client = Client::new(&format!("test:{public}")).unwrap();

        let canonical_sig = BASE64_STANDARD.encode(
            signer
                .sign(format!("1;{path};{canonical_hash};123;").as_bytes())
                .to_bytes(),
        );
        let narinfo = format!(
            "StorePath: {path}\n\
             URL: nar/{nix32_digest}.nar.zst\n\
             Compression: zstd\n\
             FileHash: {hex_hash}\n\
             FileSize: 45\n\
             NarHash: {hex_hash}\n\
             NarSize: 123\n\
             Sig: test:{canonical_sig}\n"
        );
        let object = client.parse(path, &narinfo).unwrap();
        assert_eq!(object.nar_hash, canonical_hash);
        assert_eq!(object.file_hash, canonical_hash);

        let hex_sig = BASE64_STANDARD.encode(
            signer
                .sign(format!("1;{path};{hex_hash};123;").as_bytes())
                .to_bytes(),
        );
        let hex_signed = narinfo.replace(&canonical_sig, &hex_sig);
        assert_eq!(
            client.parse(path, &hex_signed),
            Err("no valid trusted signature")
        );
    }

    #[test]
    fn a_cache_can_leave_out_the_hash_and_size_of_the_transfer() {
        let path = "/nix/store/00000000000000000000000000000000-example";
        let hash = format!("sha256:{}", "0".repeat(52));
        let (file_hash, file_size) = (format!("FileHash: {hash}\n"), "FileSize: 45\n");
        let rest = format!(
            "StorePath: {path}\nURL: nar/{}.nar.zst\nCompression: zstd\n\
             NarHash: {hash}\nNarSize: 123\n",
            &hash[7..]
        );
        let parse = |text: &str| Client::parse_recorded(path, text);
        let stated = parse(&format!("{rest}{file_hash}{file_size}")).unwrap();
        assert_eq!((&*stated.file_hash, stated.file_size), (&*hash, 45));
        for (fields, hash, size) in [(&*file_hash, &*hash, 0), (file_size, "", 45), ("", "", 0)] {
            let object = parse(&format!("{rest}{fields}")).unwrap();
            assert_eq!((&*object.file_hash, object.file_size), (hash, size));
            // All else is as with both.
            let expected = Object {
                file_hash: hash.into(),
                file_size: size,
                ..stated.clone()
            };
            assert_eq!(object, expected);
        }
        // One that is there is still checked, whether or not the other one is.
        for bad in ["FileSize: 0\n", "FileSize: 045\n", "FileSize: \n"] {
            for other in ["", &*file_hash] {
                assert!(parse(&format!("{rest}{other}{bad}")).is_err(), "{bad}");
            }
        }
        for bad in ["FileHash: \n", "FileHash: sha256:0\n"] {
            for other in ["", file_size] {
                assert!(parse(&format!("{rest}{other}{bad}")).is_err(), "{bad}");
            }
        }
        // Nothing else can be left out, and here nobody signed it.
        for name in ["StorePath", "URL", "Compression", "NarHash", "NarSize"] {
            let lines = rest.lines().filter(|line| !line.starts_with(name));
            let text: String = lines.map(|line| format!("{line}\n")).collect();
            assert_eq!(parse(&text), Err("missing narinfo field"), "{name}");
        }
        let client = Client::from_keys(Vec::new());
        assert_eq!(client.parse(path, &rest), Err("no valid trusted signature"));
    }

    #[test]
    fn rejects_uppercase_malformed_and_non_sha256_hashes() {
        let path = "/nix/store/00000000000000000000000000000000-example";
        let valid_nix32 = "0000000000000000000000000000000000000000000000000000";
        let upper_hex = format!("sha256:{}", "A0".repeat(32));
        let mixed_hex = format!("sha256:aA{}", "0".repeat(62));
        let short_hex = format!("sha256:{}", "a".repeat(63));
        let long_hex = format!("sha256:{}", "a".repeat(65));
        let non_hex = format!("sha256:g{}", "0".repeat(63));
        let bare_hex = "a".repeat(64);
        let wrong_algo = format!("sha512:{}", "a".repeat(64));

        for bad in [
            upper_hex.as_str(),
            mixed_hex.as_str(),
            short_hex.as_str(),
            long_hex.as_str(),
            non_hex.as_str(),
            bare_hex.as_str(),
            wrong_algo.as_str(),
            "sha256:",
        ] {
            let bad_nar = format!(
                "StorePath: {path}\n\
                 URL: nar/{valid_nix32}.nar.zst\n\
                 Compression: zstd\n\
                 FileHash: sha256:{valid_nix32}\n\
                 FileSize: 45\n\
                 NarHash: {bad}\n\
                 NarSize: 123\n"
            );
            assert_eq!(
                Client::parse_recorded(path, &bad_nar),
                Err("expected a SHA-256 hash in Nix base32 or lowercase hex"),
                "NarHash should reject {bad:?}"
            );

            let bad_file = format!(
                "StorePath: {path}\n\
                 URL: nar/{valid_nix32}.nar.zst\n\
                 Compression: zstd\n\
                 FileHash: {bad}\n\
                 FileSize: 45\n\
                 NarHash: sha256:{valid_nix32}\n\
                 NarSize: 123\n"
            );
            assert_eq!(
                Client::parse_recorded(path, &bad_file),
                Err("expected a SHA-256 file hash in Nix base32 or lowercase hex"),
                "FileHash should reject {bad:?}"
            );
        }
    }
}
