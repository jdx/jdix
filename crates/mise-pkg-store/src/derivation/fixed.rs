use super::{FixedHash, Result, invalid};
use crate::metadata::ALPHABET;
use base64::prelude::*;

impl FixedHash {
    /// The SRI form Nix's derivation JSON uses for a fixed output's hash.
    pub fn sri(&self) -> String {
        match self {
            Self::Flat(h) | Self::Nar(h) => format!("sha256-{}", BASE64_STANDARD.encode(h)),
            Self::FlatSha512(h) | Self::NarSha512(h) => {
                format!("sha512-{}", BASE64_STANDARD.encode(h))
            }
        }
    }

    /// Format the digest using a Nix hash format name.
    pub fn encode(&self, format: &str) -> Result<String> {
        let bytes: &[u8] = match self {
            Self::Flat(h) | Self::Nar(h) => h,
            Self::FlatSha512(h) | Self::NarSha512(h) => h,
        };
        match format {
            "sri" => Ok(self.sri()),
            "base16" => Ok(crate::identity::hex(bytes)),
            "base64" => Ok(BASE64_STANDARD.encode(bytes)),
            "nix32" | "base32" => {
                let mut encoded = String::with_capacity((bytes.len() * 8).div_ceil(5));
                crate::identity::append_nix32(&mut encoded, bytes);
                Ok(encoded)
            }
            _ => Err(invalid("unsupported hash format")),
        }
    }

    /// The content-addressing method name in Nix's derivation JSON.
    pub fn method(&self) -> &'static str {
        match self {
            Self::Flat(_) | Self::FlatSha512(_) => "flat",
            Self::Nar(_) | Self::NarSha512(_) => "nar",
        }
    }

    /// Parse canonical SHA-256 and SHA-512 hashes for a fixed `out`.
    /// SRI supports padded and unpadded Base64. Bare Base64, Nix base32 and
    /// lowercase hex require an explicit algorithm, either in outputHashAlgo
    /// or as a matching `sha256:` or `sha512:` prefix.
    pub fn parse(hash: &str, algo: Option<&str>, mode: Option<&str>) -> Result<Self> {
        let algorithm = match algo {
            None | Some("") => hash.split_once(['-', ':']).map(|(prefix, _)| prefix),
            explicit => explicit,
        };
        match algorithm {
            Some("sha256") => Self::parse_sha256(hash, algo, mode),
            Some("sha512") => {
                let digest =
                    decode(hash, "sha512").ok_or_else(|| invalid("invalid SHA-512 output hash"))?;
                match mode {
                    None | Some("flat") => Ok(Self::FlatSha512(digest)),
                    Some("recursive") => Ok(Self::NarSha512(digest)),
                    _ => Err(invalid("unsupported output hash mode")),
                }
            }
            _ => Err(invalid("unsupported output hash algorithm")),
        }
    }

    /// Parse outputHash, outputHashAlgo and outputHashMode for a fixed `out`.
    /// SHA-256 SRI with padded or unpadded Base64 may omit the algorithm.
    /// Base64, Nix base32 and lowercase hex require outputHashAlgo = `sha256`
    /// or a `sha256:` prefix.
    pub fn parse_sha256(hash: &str, algo: Option<&str>, mode: Option<&str>) -> Result<Self> {
        match algo {
            Some("sha256") => {}
            None | Some("") if hash.starts_with("sha256-") || hash.starts_with("sha256:") => {}
            _ => return Err(invalid("expected SHA-256 output hash algorithm")),
        }
        let digest =
            decode(hash, "sha256").ok_or_else(|| invalid("invalid SHA-256 output hash"))?;
        match mode {
            None | Some("flat") => Ok(Self::Flat(digest)),
            Some("recursive") => Ok(Self::Nar(digest)),
            _ => Err(invalid("unsupported output hash mode")),
        }
    }
}

/// Nix 2.36 decodes Base64 up to the first `=` and ignores the rest. The
/// characters before it must all be Base64 and give exactly the digest,
/// whatever bits are left over. SRI text may have any length. Bare and
/// `algo:` Base64 must also have the padded length, which selects Base64
/// over the other encodings.
const NIX_BASE64: base64::engine::GeneralPurpose = base64::engine::GeneralPurpose::new(
    &base64::alphabet::STANDARD,
    base64::engine::GeneralPurposeConfig::new()
        .with_decode_allow_trailing_bits(true)
        .with_decode_padding_mode(base64::engine::DecodePaddingMode::RequireNone),
);

fn decode<const N: usize>(hash: &str, prefix: &str) -> Option<[u8; N]> {
    let mut digest = [0; N];
    let base64_len = N.div_ceil(3) * 4;
    // Only the dash form is SRI. A colon supplies the algorithm for an
    // ordinary digest, so it must keep the bare encoding's length rules.
    let sri = hash.strip_prefix(prefix).and_then(|s| s.strip_prefix('-'));
    let hash = match (sri, hash.split_once(':')) {
        (Some(encoded), _) => encoded,
        (None, Some((name, encoded))) if name == prefix => encoded,
        (None, Some(_)) => return None,
        (None, None) => hash,
    };
    if sri.is_some() || hash.len() == base64_len {
        let encoded = hash;
        let data = encoded.split_once('=').map_or(encoded, |(data, _)| data);
        if data.len() != (N * 8).div_ceil(6)
            || NIX_BASE64.decode_slice(data, &mut digest).ok()? != N
        {
            return None;
        }
    } else if hash.len() == (N * 8).div_ceil(5) {
        // Nix prints the most significant group first, with byte 0 at
        // the little end. Reject any leading bits outside the digest.
        for (i, c) in hash.bytes().rev().enumerate() {
            let value = ALPHABET.iter().position(|&b| b == c)?;
            let bit = i * 5;
            let [lo, hi] = ((value as u16) << (bit % 8)).to_le_bytes();
            digest[bit / 8] |= lo;
            if let Some(next) = digest.get_mut(bit / 8 + 1) {
                *next |= hi;
            } else if hi != 0 {
                return None;
            }
        }
    } else {
        return crate::identity::decode_hex(hash);
    }
    Some(digest)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SRI: &str = "sha256-AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
    const BASE64: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
    const NIX: &str = "07qy3lf1n6hr30bic58l2c91240g1q6hq2qa1440f1h50h1h4080";
    const HEX: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
    const ALGO: Option<&str> = Some("sha256");

    #[test]
    fn canonical_fixed_hashes() {
        let bytes: [u8; 32] = std::array::from_fn(|i| i as u8);
        for hash in [SRI, SRI.trim_end_matches('='), BASE64, NIX, HEX] {
            assert!(
                matches!(FixedHash::parse_sha256(hash, ALGO, None), Ok(FixedHash::Flat(h)) if h == bytes)
            );
            assert!(
                matches!(FixedHash::parse_sha256(hash, ALGO, Some("recursive")), Ok(FixedHash::Nar(h)) if h == bytes)
            );
        }
        for algo in [None, Some("")] {
            for hash in [SRI, SRI.trim_end_matches('=')] {
                assert!(
                    matches!(FixedHash::parse_sha256(hash, algo, Some("flat")), Ok(FixedHash::Flat(h)) if h == bytes)
                );
            }
            for hash in [HEX, NIX, BASE64] {
                assert!(FixedHash::parse_sha256(hash, algo, None).is_err());
            }
        }
        let high = format!("1{}", "z".repeat(51));
        assert!(
            matches!(FixedHash::parse_sha256(&high, ALGO, None), Ok(FixedHash::Flat(h)) if h == [255; 32])
        );
    }

    #[test]
    fn typed_digests_preserve_the_bare_encoding_rules() {
        let bytes = std::array::from_fn(|i| i as u8);
        for algo in [None, Some(""), ALGO] {
            for encoding in [HEX, NIX, BASE64] {
                let hash = format!("sha256:{encoding}");
                assert!(
                    matches!(FixedHash::parse(&hash, algo, None), Ok(FixedHash::Flat(h)) if h == bytes)
                );
                assert!(
                    matches!(FixedHash::parse_sha256(&hash, algo, Some("recursive")), Ok(FixedHash::Nar(h)) if h == bytes)
                );
            }
            for hash in [
                format!("sha512:{HEX}"),
                format!("sha256:sha256:{HEX}"),
                format!("sha256:{SRI}"),
                format!("sha256:{}", BASE64.trim_end_matches('=')),
                format!("sha256:{}", HEX.to_uppercase()),
                format!("sha256:2{}", &NIX[1..]),
            ] {
                assert!(FixedHash::parse(&hash, algo, None).is_err(), "{hash}");
            }
        }
        assert!(FixedHash::parse(&format!("sha256:{HEX}"), Some("sha512"), None).is_err());
    }

    #[test]
    fn reject_noncanonical_or_unsupported_hashes() {
        for hash in [
            SRI.replace("h8=", "Q=="), // only 31 bytes
            SRI.trim_end_matches("8=").to_owned(),
            SRI.replace("-A", "-?"),
            SRI.replace("sha256-", "sha512-"),
            BASE64.trim_end_matches('=').to_owned(),
            BASE64.replace("h8=", "Q=="),
            BASE64.replace('A', "_"),
            format!("2{}", &NIX[1..]),
            NIX.replace('0', "e"),
            NIX[1..].to_owned(),
            HEX.to_uppercase(),
            format!("+{}", &HEX[1..]),
            format!("é{}", &HEX[2..]),
            String::new(),
        ] {
            assert!(
                FixedHash::parse_sha256(&hash, ALGO, None).is_err(),
                "{hash}"
            );
        }
        assert!(FixedHash::parse_sha256(SRI, Some("sha1"), None).is_err());
        for mode in ["", "nar", "text"] {
            assert!(FixedHash::parse_sha256(SRI, ALGO, Some(mode)).is_err());
        }
    }

    #[test]
    fn canonical_sha512_hashes() {
        let algo = Some("sha512");
        let base64 = format!("{}w==", "/".repeat(85));
        let sri = format!("sha512-{base64}");
        let nix = format!("3{}", "z".repeat(102));
        let hex = "ff".repeat(64);
        for encoding in [&base64, &nix, &hex] {
            let hash = format!("sha512:{encoding}");
            for supplied in [None, Some(""), algo] {
                assert!(
                    matches!(FixedHash::parse(&hash, supplied, None), Ok(FixedHash::FlatSha512(bytes)) if bytes == [255; 64])
                );
            }
            assert!(FixedHash::parse(&hash, ALGO, None).is_err());
        }
        for hash in [sri.as_str(), sri.trim_end_matches('='), &base64, &nix, &hex] {
            assert!(matches!(
                FixedHash::parse(hash, algo, None),
                Ok(FixedHash::FlatSha512(bytes)) if bytes == [255; 64]
            ));
            assert!(matches!(
                FixedHash::parse(hash, algo, Some("recursive")),
                Ok(FixedHash::NarSha512(bytes)) if bytes == [255; 64]
            ));
        }
        for algo in [None, Some("")] {
            for hash in [sri.as_str(), sri.trim_end_matches('=')] {
                assert!(matches!(
                    FixedHash::parse(hash, algo, Some("flat")),
                    Ok(FixedHash::FlatSha512(bytes)) if bytes == [255; 64]
                ));
            }
            assert!(FixedHash::parse(&base64, algo, None).is_err());
        }
        for hash in [
            format!("4{}", &nix[1..]),
            sri.trim_end_matches("w==").to_owned(),
            format!("{}=", sri.trim_end_matches("w==")),
            base64.trim_end_matches('=').to_owned(),
            SRI.to_owned(),
            BASE64.to_owned(),
        ] {
            assert!(FixedHash::parse(&hash, algo, None).is_err(), "{hash}");
        }
        assert!(FixedHash::parse(&sri, ALGO, None).is_err());
        assert!(FixedHash::parse(&sri, algo, Some("text")).is_err());
    }

    /// Observed with Nix 2.36.0: Base64 is decoded up to the first `=`,
    /// leftover bits are ignored, and the result must be the digest. The
    /// spelling is kept where the caller keeps it; the digest is canonical.
    #[test]
    fn base64_digests_decode_like_nix_2_36() {
        let bytes: [u8; 32] = std::array::from_fn(|i| i as u8);
        let data = SRI.trim_end_matches('=');
        let bare = BASE64.trim_end_matches('=');
        for hash in [
            format!("{SRI}io"),
            format!("{SRI}="),
            format!("{SRI}=io"),
            format!("{SRI}AAAA"),
            format!("{SRI} "),
            format!("{SRI}\n"),
            format!("{SRI}é"),
            format!("{SRI}:x"),
            SRI.replace("8=", "9="),
            SRI.replace("8=", "9=io"),
            SRI.replace("8=", "9"),
            SRI.replace("8=", "/"),
            format!("sha256:{}", BASE64.replace("8=", "9=")),
        ] {
            for algo in [None, ALGO] {
                assert!(
                    matches!(FixedHash::parse(&hash, algo, None), Ok(FixedHash::Flat(h)) if h == bytes),
                    "{hash}"
                );
            }
        }
        assert!(matches!(
            FixedHash::parse(&BASE64.replace("8=", "9="), ALGO, None),
            Ok(FixedHash::Flat(h)) if h == bytes
        ));
        for hash in [
            format!("{data}io"), // 33 bytes before any `=`
            format!("{data}A"),  // 33 bytes
            format!("{data}!"),  // not Base64
            format!("{}!{}", &data[..20], &data[20..]),
            format!("{}={}", &data[..20], &data[20..]),
            format!("{}={}", &data[..42], &data[42..]),
            format!("{} {}", &data[..20], &data[20..]),
            SRI.replace('-', "-="),
            SRI.replace("-A", "-_"), // URL-safe alphabet
            format!(" {SRI}"),
            SRI.replace("sha256-", "sha256- "),
            SRI.replace("sha256", "SHA256"),
            SRI.replace("sha256", "Sha256"),
            "sha256-".to_owned(),
            format!("sha256:{BASE64}io"), // not the padded length
            format!("sha256:{bare}"),
            format!("sha256:{bare}A"),
            format!("sha256:{}=AAA", &bare[..40]),
            format!("{BASE64}io"),
        ] {
            for algo in [None, ALGO] {
                assert!(FixedHash::parse(&hash, algo, None).is_err(), "{hash}");
            }
        }
        // Without an algorithm, bare Base64 is ambiguous.
        assert!(FixedHash::parse(BASE64, None, None).is_err());

        let digest: [u8; 64] = std::array::from_fn(|i| i as u8);
        let sha512 = format!("sha512-{}", BASE64_STANDARD.encode(digest));
        let data = sha512.trim_end_matches('=');
        for hash in [
            format!("{sha512}io"),
            format!("{sha512}="),
            format!("{data}=io"),
            data.to_owned(),
            format!("{}x", &data[..data.len() - 1]),
            format!("sha512:{}=A", &data[7..]),
        ] {
            assert!(
                matches!(FixedHash::parse(&hash, None, None), Ok(FixedHash::FlatSha512(h)) if h == digest),
                "{hash}"
            );
        }
        for hash in [
            format!("{data}A="),
            data[..data.len() - 1].to_owned(),
            format!("sha512:{}A=", &data[7..]),
        ] {
            assert!(FixedHash::parse(&hash, None, None).is_err(), "{hash}");
        }
    }
}
