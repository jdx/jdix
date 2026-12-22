//! Logical store paths per <https://nix.dev/manual/nix/2.36/protocols/store-path>.
//! These functions compute identities only. They do not verify the inputs,
//! serialize derivations, or access the host store.

use crate::{
    Error,
    metadata::{ALPHABET, PREFIX, path_hash},
};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

/// Return the deferred output token for a context-free Nix string. This is
/// plain text, never a path to resolve or evidence that the output exists.
pub fn placeholder(name: &str) -> String {
    let digest = Sha256::new_with_prefix(b"nix-output:")
        .chain_update(name)
        .finalize();
    let mut token = String::from("/");
    append_nix32(&mut token, &digest);
    token
}

/// The 32-character hash part of `path`, if `path` is a well-formed store
/// path directly in `/nix/store`. Paths below a store object have none.
pub fn hash_part(path: &str) -> Option<&str> {
    path_hash(path)
}

// Nix treats the digest as a little-endian integer, most significant digit first.
pub(crate) fn append_nix32(result: &mut String, bytes: &[u8]) {
    for bit in (0..bytes.len() * 8).step_by(5).rev() {
        let byte = bit / 8;
        let pair = u16::from_le_bytes([bytes[byte], bytes.get(byte + 1).copied().unwrap_or(0)]);
        result.push(ALPHABET[((pair >> (bit % 8)) & 31) as usize] as char);
    }
}

/// A recursive SHA-256 fixed output or source tree without self-references.
/// Pass the hash of the uncompressed NAR and the full store paths it
/// references, treated as a set. The caller must exclude self-referencing
/// objects because their digest cannot be computed from the raw NAR alone.
pub fn nar(name: &str, nar_sha256: [u8; 32], references: &[&str]) -> Result<String, Error> {
    finish(referenced("source", references)?, name, nar_sha256)
}

/// Text object, including any referenced paths from the string context.
pub fn text(name: &str, contents: &[u8], references: &[&str]) -> Result<String, Error> {
    text_digest(name, Sha256::digest(contents).into(), references)
}

/// [text], from the SHA-256 of the contents.
pub fn text_digest(
    name: &str,
    contents_sha256: [u8; 32],
    references: &[&str],
) -> Result<String, Error> {
    finish(referenced("text", references)?, name, contents_sha256)
}

/// Flat fixed output. Pass the SHA-256 of the file bytes, without NAR framing.
pub fn flat(name: &str, file_sha256: [u8; 32]) -> Result<String, Error> {
    fixed_output_path(name, "sha256", &hex(&file_sha256))
}

/// A single fixed `out` dependency. Its identity is independent of the
/// builder and fetch location used to supply the specified content.
#[derive(Debug, PartialEq, Eq)]
pub struct FixedOutput {
    pub path: String,
    /// Substitute this digest for the dependency's .drv path when masking.
    pub input_hash: [u8; 32],
}

impl FixedOutput {
    /// SHA-256 of the file bytes.
    pub fn flat(name: &str, file_sha256: [u8; 32]) -> Result<Self, Error> {
        Self::from_output_fingerprint(name, "sha256", &hex(&file_sha256))
    }

    /// SHA-256 of the uncompressed NAR, without references.
    pub fn nar(name: &str, nar_sha256: [u8; 32]) -> Result<Self, Error> {
        let path = nar(name, nar_sha256, &[])?;
        Ok(Self::new(path, "r:sha256", &hex(&nar_sha256)))
    }

    /// Any supported fixed `out` digest, flat or recursive.
    pub fn from_hash(name: &str, hash: crate::derivation::FixedHash) -> Result<Self, Error> {
        use crate::derivation::FixedHash;
        match hash {
            FixedHash::Flat(h) => Self::flat(name, h),
            FixedHash::Nar(h) => Self::nar(name, h),
            FixedHash::FlatSha512(h) => Self::from_output_fingerprint(name, "sha512", &hex(&h)),
            FixedHash::NarSha512(h) => Self::from_output_fingerprint(name, "r:sha512", &hex(&h)),
            FixedHash::FlatSha1(h) => Self::from_output_fingerprint(name, "sha1", &hex(&h)),
            FixedHash::NarSha1(h) => Self::from_output_fingerprint(name, "r:sha1", &hex(&h)),
            FixedHash::FlatMd5(h) => Self::from_output_fingerprint(name, "md5", &hex(&h)),
            FixedHash::NarMd5(h) => Self::from_output_fingerprint(name, "r:md5", &hex(&h)),
        }
    }

    /// Used for flat outputs and recursive outputs with a non-SHA-256 digest.
    pub(crate) fn from_output_fingerprint(
        name: &str,
        method: &str,
        digest: &str,
    ) -> Result<Self, Error> {
        let path = fixed_output_path(name, method, digest)?;
        Ok(Self::new(path, method, digest))
    }

    fn new(path: String, method: &str, digest: &str) -> Self {
        Self {
            input_hash: fixed_hash(method, digest, &path),
            path,
        }
    }
}

fn fixed_output_path(name: &str, method: &str, digest: &str) -> Result<String, Error> {
    let inner = fixed_hash(method, digest, "");
    finish(Sha256::new_with_prefix("output:out"), name, inner)
}

// The output fingerprint uses an empty suffix. An input hash includes the
// final logical path, even for recursive SHA-256 outputs using source hashing.
fn fixed_hash(method: &str, digest: &str, path: &str) -> [u8; 32] {
    Sha256::digest(format!("fixed:out:{method}:{digest}:{path}")).into()
}

/// Input-addressed output. The caller supplies the SHA-256 of the fully
/// masked derivation and its original name (without an output suffix).
pub fn output(derivation_name: &str, id: &str, masked_sha256: [u8; 32]) -> Result<String, Error> {
    if derivation_name.is_empty()
        || id.is_empty()
        || id == "drvPath"
        || derivation_name.len() > 211
        || id.len() > 211
    {
        return Err(Error::InvalidPath);
    }
    let name = if id == "out" {
        derivation_name.to_owned()
    } else {
        format!("{derivation_name}-{id}")
    };
    finish(
        Sha256::new_with_prefix(format!("output:{id}")),
        &name,
        masked_sha256,
    )
}

fn referenced(kind: &str, references: &[&str]) -> Result<Sha256, Error> {
    let mut state = Sha256::new_with_prefix(kind);
    let mut unique = BTreeSet::new();
    for path in references {
        path_hash(path).ok_or(Error::InvalidPath)?;
        unique.insert(*path);
    }
    for path in unique {
        state.update(b":");
        state.update(path);
    }
    Ok(state)
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut result = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        result.push(HEX[(byte >> 4) as usize] as char);
        result.push(HEX[(byte & 15) as usize] as char);
    }
    result
}

pub(crate) fn decode_hex<const N: usize>(hash: &str) -> Option<[u8; N]> {
    if hash.len() != N * 2 || !hash.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let mut digest = [0; N];
    for (i, byte) in digest.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hash[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(digest)
}

fn finish(mut state: Sha256, name: &str, inner: [u8; 32]) -> Result<String, Error> {
    if name.len() > 211 {
        return Err(Error::InvalidPath);
    }
    state.update(format!(":sha256:{}:/nix/store:{name}", hex(&inner)));
    let mut folded = [0u8; 20];
    for (i, byte) in state.finalize().into_iter().enumerate() {
        folded[i % 20] ^= byte;
    }
    let mut path = String::from(PREFIX);
    append_nix32(&mut path, &folded);
    path.push('-');
    path.push_str(name);
    path_hash(&path).ok_or(Error::InvalidPath)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Synthetic vectors checked with an offline Nix 2.36.0 local store.
    #[test]
    fn flat_and_recursive_fixed_outputs() {
        let hash = Sha256::digest(b"payload").into();
        assert_eq!(
            flat("demo", hash).unwrap(),
            "/nix/store/93d9n0r8mz8dm8q2a66n38aw4wfgxd1j-demo"
        );
        assert_eq!(
            nar("demo", hash, &[]).unwrap(),
            "/nix/store/q1bjr16r5p69iq3kbgfwynfnb6mcyxgw-demo"
        );
        use crate::derivation::FixedHash;
        assert_eq!(
            FixedOutput::from_hash("demo", FixedHash::Flat(hash)).unwrap(),
            FixedOutput::flat("demo", hash).unwrap()
        );
        assert_eq!(
            FixedOutput::from_hash("demo", FixedHash::Nar(hash)).unwrap(),
            FixedOutput::nar("demo", hash).unwrap()
        );
    }

    // Synthetic SHA-1 and MD5 vectors checked with an offline Nix 2.36.1 store.
    #[test]
    fn flat_and_recursive_sha1_and_md5_fixed_outputs() {
        use crate::derivation::{Derivation, FixedHash, Input};
        use std::collections::BTreeMap;

        let sha1_payload: [u8; 20] = [
            0x46, 0x20, 0x0b, 0x71, 0x52, 0xb9, 0x7e, 0x2f, 0x4b, 0x50, 0xf1, 0x61, 0x37, 0xb1,
            0x79, 0x31, 0x12, 0x64, 0x01, 0x5a,
        ];
        let md5_payload: [u8; 16] = [
            0x32, 0x1c, 0x3c, 0xf4, 0x86, 0xed, 0x50, 0x91, 0x64, 0xed, 0xec, 0x1e, 0x19, 0x81,
            0xfe, 0xc8,
        ];
        let sha1_hex = "46200b7152b97e2f4b50f16137b179311264015a";
        let md5_hex = "321c3cf486ed509164edec1e1981fec8";

        for (hash, algo, mode, expected_out, expected_drv, expected_dep_out) in [
            (
                FixedHash::FlatSha1(sha1_payload),
                "sha1",
                "flat",
                "/nix/store/h7vlc41yl8rk9qv38wd15v5ajc7jq1as-demo",
                "/nix/store/wp9fi9dzsgk6l517j10rjbzb9q65nmhd-demo.drv",
                "/nix/store/r2kycicrz101f2wfs6yqhncxqs32f78p-next",
            ),
            (
                FixedHash::NarSha1(sha1_payload),
                "sha1",
                "recursive",
                "/nix/store/g32adn0n4hrsk1hf5bliqax50hgsr6w1-demo",
                "/nix/store/gl3laqzzambi0502jjcl90cxccri9frh-demo.drv",
                "/nix/store/435fh8zgii3k181j3prwg27lvfka749j-next",
            ),
            (
                FixedHash::FlatMd5(md5_payload),
                "md5",
                "flat",
                "/nix/store/jnl44dj45jw95j5ccdm8vwvww0fklgil-demo",
                "/nix/store/kjbmy2h2014mpibx4flfiavp39mspvh6-demo.drv",
                "/nix/store/83ifqh2gnygfw2ipwsnmvjr878sg697x-next",
            ),
            (
                FixedHash::NarMd5(md5_payload),
                "md5",
                "recursive",
                "/nix/store/fv7k8xaqnscdlrky92h9s3bn2d08ww8m-demo",
                "/nix/store/jw80bayf4ygkhfjb8hll3c7a6s3jxvkp-demo.drv",
                "/nix/store/2lvppdgnyw192ydcm52x1n984p51b55d-next",
            ),
        ] {
            let fixed = FixedOutput::from_hash("demo", hash).unwrap();
            assert_eq!(fixed.path, expected_out);

            let hex_val = if algo == "sha1" { sha1_hex } else { md5_hex };
            let drv = Derivation {
                name: "demo",
                outputs: BTreeSet::from(["out"]),
                inputs: BTreeMap::new(),
                sources: BTreeSet::new(),
                system: "x86_64-linux",
                builder: "/dummy",
                args: vec![],
                env: BTreeMap::from([
                    ("builder", "/dummy"),
                    ("name", "demo"),
                    ("outputHash", hex_val),
                    ("outputHashAlgo", algo),
                    ("outputHashMode", mode),
                    ("system", "x86_64-linux"),
                ]),
            };
            let computed = drv.compute_fixed(hash).unwrap();
            assert_eq!(computed.drv_path, expected_drv);
            assert_eq!(computed.output, fixed);

            let next = Derivation {
                name: "next",
                outputs: BTreeSet::from(["out"]),
                inputs: BTreeMap::from([(
                    computed.drv_path.as_str(),
                    Input {
                        input_hash: computed.output.input_hash,
                        outputs: BTreeSet::from(["out"]),
                    },
                )]),
                sources: BTreeSet::new(),
                system: "x86_64-linux",
                builder: "/dummy",
                args: vec![],
                env: BTreeMap::from([
                    ("builder", "/dummy"),
                    ("name", "next"),
                    ("system", "x86_64-linux"),
                    ("x", computed.output.path.as_str()),
                ]),
            };
            assert_eq!(next.compute().unwrap().outputs["out"], expected_dep_out);
        }
    }

    fn digest(hex: &str) -> [u8; 32] {
        std::array::from_fn(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap())
    }

    #[test]
    fn recursive_tree() {
        // nix store add-path --name sample-tree on a directory containing
        // a single non-executable file named sample with bytes "synthetic\n".
        let hash = digest("a63c07935db77778031e9d9bd50cd48bf9e8da04d713c8d9e50ab97126308d6b");
        assert_eq!(
            nar("sample-tree", hash, &[]).unwrap(),
            "/nix/store/8rsq1zfi96lh9brm2qc86dxmbwl5nh0j-sample-tree"
        );
    }

    #[test]
    fn text_context_is_a_set() {
        let a = text("a", b"x", &[]).unwrap();
        let b = text("b", b"y", &[]).unwrap();
        let contents = format!("{b}:{a}:{b}");
        assert_eq!(
            text("joined", contents.as_bytes(), &[&b, &a, &b]).unwrap(),
            "/nix/store/0cv47b0p6lj8s1lixzlp2d0vllpgmjsi-joined"
        );
        let hash = Sha256::digest(&contents).into();
        assert_eq!(
            text_digest("joined", hash, &[&a, &b]).unwrap(),
            "/nix/store/0cv47b0p6lj8s1lixzlp2d0vllpgmjsi-joined"
        );
    }

    #[test]
    fn recursive_references() {
        // nix store make-content-addressed on the joined text above.
        // The NAR contains the rewritten references in the same b:a:b order.
        let a = "/nix/store/bgx7nx44cfl4yl5cqgmq9vnszn9xmk2q-a";
        let b = "/nix/store/8b478wsg6sg4nf9dyii1r7vcgqz9hmpk-b";
        let hash = digest("f4a9264d2373d51110709cde485862cdb78ee5261995ccfbada0a058a59e95cc");
        let joined = nar("joined", hash, &[a, b]).unwrap();
        assert_eq!(joined, "/nix/store/kxldldj9ri6d7axn6v7s051grf5xkh1h-joined");
        assert_eq!(joined, nar("joined", hash, &[b, a, b]).unwrap());
    }

    #[test]
    fn multiple_outputs_share_the_masked_digest() {
        let masked = br#"Derive([("dev","","",""),("out","","","")],[],[],"x86_64-linux","/dummy",[],[("builder","/dummy"),("dev",""),("name","sample"),("out",""),("outputs","out dev"),("system","x86_64-linux")])"#;
        let hash = Sha256::digest(masked).into();
        assert_eq!(
            output("sample", "out", hash).unwrap(),
            "/nix/store/qzib80bv33qcxhfl6f1wrxq7bc9ld2qj-sample"
        );
        assert_eq!(
            output("sample", "dev", hash).unwrap(),
            "/nix/store/ww576i2rwhp2w0cfqamcpxrchvhzqjdp-sample-dev"
        );
    }

    #[test]
    fn reject_noncanonical_inputs() {
        for name in [
            "",
            ".",
            "..",
            ".-a",
            "..-b",
            "a/b",
            "a:b",
            "abc\0",
            "é",
            &"x".repeat(212),
        ] {
            assert!(flat(name, [0; 32]).is_err());
        }
        for id in ["", "drvPath", "bad:id", "bad/id"] {
            assert!(output("name", id, [0; 32]).is_err());
        }
        assert!(output(&"x".repeat(211), "out", [0; 32]).is_ok());
        assert!(output(&"x".repeat(211), "dev", [0; 32]).is_err());
        for path in [
            "/nix/store/short-a",
            "/tmp/a",
            "self",
            "/nix/store/12wigjpizrn8axaqxj288q1b751qmwya-a/sub",
        ] {
            assert!(text("a", b"", &[path]).is_err());
            assert!(nar("a", [0; 32], &[path]).is_err());
        }
    }
}
