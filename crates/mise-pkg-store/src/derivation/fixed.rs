use super::{FixedHash, Result, invalid};
use crate::metadata;
use base64::prelude::*;

impl FixedHash {
    /// Parse outputHash, outputHashAlgo and outputHashMode for a fixed `out`.
    /// Only canonical SHA-256 SRI may omit the algorithm or leave it empty.
    /// Bare base64, Nix base32 and lowercase hex require an explicit `sha256`.
    pub fn parse_sha256(hash: &str, algo: Option<&str>, mode: Option<&str>) -> Result<Self> {
        match algo {
            Some("sha256") => {}
            None | Some("") if hash.starts_with("sha256-") => {}
            _ => return Err(invalid("expected SHA-256 output hash algorithm")),
        }
        let digest = decode(hash).ok_or_else(|| invalid("invalid SHA-256 output hash"))?;
        match mode {
            None | Some("flat") => Ok(Self::Flat(digest)),
            Some("recursive") => Ok(Self::Nar(digest)),
            _ => Err(invalid("unsupported output hash mode")),
        }
    }
}

fn decode(hash: &str) -> Option<[u8; 32]> {
    let mut digest = [0; 32];
    if hash.starts_with("sha256-") || hash.len() == 44 {
        let encoded = hash.strip_prefix("sha256-").unwrap_or(hash);
        // Standard base64 enforces canonical padding and zero trailing bits.
        if encoded.len() != 44 || BASE64_STANDARD.decode_slice(encoded, &mut digest).ok()? != 32 {
            return None;
        }
    } else if metadata::digest(hash) {
        // Nix prints the most significant group first, with byte 0 at
        // the little end. The leading group contains only one useful bit.
        for (i, c) in hash.bytes().rev().enumerate() {
            let value = metadata::ALPHABET.iter().position(|&b| b == c)?;
            let bit = i * 5;
            let [lo, hi] = ((value as u16) << (bit % 8)).to_le_bytes();
            digest[bit / 8] |= lo;
            if let Some(next) = digest.get_mut(bit / 8 + 1) {
                *next |= hi;
            }
        }
    } else if hash.len() == 64 && hash.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')) {
        for (i, byte) in digest.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&hash[i * 2..i * 2 + 2], 16).ok()?;
        }
    } else {
        return None;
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
        for hash in [SRI, BASE64, NIX, HEX] {
            assert!(
                matches!(FixedHash::parse_sha256(hash, ALGO, None), Ok(FixedHash::Flat(h)) if h == bytes)
            );
            assert!(
                matches!(FixedHash::parse_sha256(hash, ALGO, Some("recursive")), Ok(FixedHash::Nar(h)) if h == bytes)
            );
        }
        for algo in [None, Some("")] {
            assert!(
                matches!(FixedHash::parse_sha256(SRI, algo, Some("flat")), Ok(FixedHash::Flat(h)) if h == bytes)
            );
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
    fn reject_noncanonical_or_unsupported_hashes() {
        for hash in [
            SRI.trim_end_matches('=').to_owned(),
            SRI.replace("8=", "9="),   // nonzero padding bits
            SRI.replace("h8=", "Q=="), // only 31 bytes
            SRI.replace("sha256-", "sha512-"),
            BASE64.trim_end_matches('=').to_owned(),
            BASE64.replace("8=", "9="),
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
}
