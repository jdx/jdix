use super::{FixedHash, Result, invalid};
use crate::metadata::ALPHABET;
use base64::{
    alphabet,
    engine::general_purpose::{GeneralPurpose, NO_PAD},
    prelude::*,
};

impl FixedHash {
    /// The SRI form Nix's derivation JSON uses for a fixed output's hash.
    pub fn sri(&self) -> String {
        match self {
            Self::Flat(h) | Self::Nar(h) => format!("sha256-{}", BASE64_STANDARD.encode(h)),
            Self::FlatSha512(h) | Self::NarSha512(h) => {
                format!("sha512-{}", BASE64_STANDARD.encode(h))
            }
            Self::FlatSha1(h) | Self::NarSha1(h) => format!("sha1-{}", BASE64_STANDARD.encode(h)),
            Self::FlatMd5(h) | Self::NarMd5(h) => format!("md5-{}", BASE64_STANDARD.encode(h)),
        }
    }

    /// Format the digest using a Nix hash format name.
    pub fn encode(&self, format: &str) -> Result<String> {
        let bytes: &[u8] = match self {
            Self::Flat(h) | Self::Nar(h) => h,
            Self::FlatSha512(h) | Self::NarSha512(h) => h,
            Self::FlatSha1(h) | Self::NarSha1(h) => h,
            Self::FlatMd5(h) | Self::NarMd5(h) => h,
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
            Self::Flat(_) | Self::FlatSha512(_) | Self::FlatSha1(_) | Self::FlatMd5(_) => "flat",
            Self::Nar(_) | Self::NarSha512(_) | Self::NarSha1(_) | Self::NarMd5(_) => "nar",
        }
    }

    /// Parse SHA-256, SHA-512, SHA-1, and MD5 hashes for a fixed `out`.
    /// SRI supports padded and unpadded Base64. Bare Base64, Nix base32 and
    /// ASCII hex require an explicit algorithm, either in outputHashAlgo
    /// or as a matching `<algo>:` prefix.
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
            Some("sha1") => {
                let digest =
                    decode(hash, "sha1").ok_or_else(|| invalid("invalid SHA-1 output hash"))?;
                match mode {
                    None | Some("flat") => Ok(Self::FlatSha1(digest)),
                    Some("recursive") => Ok(Self::NarSha1(digest)),
                    _ => Err(invalid("unsupported output hash mode")),
                }
            }
            Some("md5") => {
                let digest =
                    decode(hash, "md5").ok_or_else(|| invalid("invalid MD5 output hash"))?;
                match mode {
                    None | Some("flat") => Ok(Self::FlatMd5(digest)),
                    Some("recursive") => Ok(Self::NarMd5(digest)),
                    _ => Err(invalid("unsupported output hash mode")),
                }
            }
            _ => Err(invalid("unsupported output hash algorithm")),
        }
    }

    /// Like [`FixedHash::parse`], but reads Base64 as loosely as Nix 2.36.0
    /// reads a derivation's `outputHash`. Newlines are skipped, the digest
    /// ends at the first `=` whatever follows, and unused low bits of its last
    /// character are ignored. Other hashes, such as a lock's `narHash`, should
    /// use the strict form.
    pub fn parse_output_hash(hash: &str, algo: Option<&str>, mode: Option<&str>) -> Result<Self> {
        let canonical = canonical_base64(hash, algo);
        Self::parse(canonical.as_deref().unwrap_or(hash), algo, mode)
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

/// The canonical SRI form of a loosely written Base64 hash, or `None` when
/// `hash` is something else.
fn canonical_base64(hash: &str, algo: Option<&str>) -> Option<String> {
    let (name, text, sri) = if let Some((name, text)) = hash.split_once(':') {
        (name, text, false)
    } else if let Some((name, text)) = hash.split_once('-') {
        (name, text, true)
    } else {
        (algo?, hash, false)
    };
    let len: usize = match name {
        "sha256" => 32,
        "sha512" => 64,
        "sha1" => 20,
        "md5" => 16,
        _ => return None,
    };
    // Without a dash, the length of the whole text selects the encoding.
    if !sri && text.len() != len.div_ceil(3) * 4 {
        return None;
    }
    let digits: String = text
        .chars()
        .take_while(|&c| c != '=')
        .filter(|&c| c != '\n')
        .collect();
    let engine = GeneralPurpose::new(
        &alphabet::STANDARD,
        NO_PAD.with_decode_allow_trailing_bits(true),
    );
    let digest = engine.decode(digits).ok()?;
    (digest.len() == len).then(|| format!("{name}-{}", BASE64_STANDARD.encode(digest)))
}

fn decode<const N: usize>(hash: &str, prefix: &str) -> Option<[u8; N]> {
    let mut digest = [0; N];
    let base64_len = N.div_ceil(3) * 4;
    // Only the dash form is SRI. A colon supplies the algorithm for an
    // ordinary digest, so it must keep the bare encoding's length rules.
    let sri = hash.strip_prefix(prefix).and_then(|s| s.strip_prefix('-'));
    let hash = match hash.split_once(':') {
        Some((name, encoded)) if name == prefix => encoded,
        Some(_) => return None,
        None => hash,
    };
    if sri.is_some() || hash.len() == base64_len {
        let encoded = sri.unwrap_or(hash);
        let engine = if encoded.len() == base64_len {
            &BASE64_STANDARD
        } else if sri.is_some() && encoded.len() == (N * 8).div_ceil(6) {
            &BASE64_STANDARD_NO_PAD
        } else {
            return None;
        };
        // Both engines enforce zero trailing bits and their padding mode.
        if engine.decode_slice(encoded, &mut digest).ok()? != N {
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
        return decode_hex_case_insensitive(hash);
    }
    Some(digest)
}

fn decode_hex_case_insensitive<const N: usize>(hash: &str) -> Option<[u8; N]> {
    if hash.len() != N * 2 || !hash.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let mut digest = [0; N];
    for (i, byte) in digest.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hash[i * 2..i * 2 + 2], 16).ok()?;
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
        for hash in [
            SRI,
            SRI.trim_end_matches('='),
            BASE64,
            NIX,
            HEX,
            &HEX.to_uppercase(),
        ] {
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
            for encoding in [HEX, &HEX.to_uppercase(), NIX, BASE64] {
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
                format!("sha256:{}", BASE64.replace("8=", "9=")),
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
            SRI.replace("8=", "9="), // nonzero padding bits
            SRI.replace("8=", "9"),
            SRI.replace("h8=", "Q=="), // only 31 bytes
            SRI.trim_end_matches("8=").to_owned(),
            SRI.replace("-A", "-?"),
            format!("{SRI}="),
            SRI.replace("sha256-", "sha512-"),
            BASE64.trim_end_matches('=').to_owned(),
            BASE64.replace("8=", "9="),
            BASE64.replace("h8=", "Q=="),
            BASE64.replace('A', "_"),
            format!("2{}", &NIX[1..]),
            NIX.replace('0', "e"),
            NIX[1..].to_owned(),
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
            sri.replace("w==", "x=="),
            sri.replace("w==", "x"),
            sri.trim_end_matches("w==").to_owned(),
            sri.strip_suffix('=').unwrap().to_owned(),
            base64.trim_end_matches('=').to_owned(),
            SRI.to_owned(),
            BASE64.to_owned(),
        ] {
            assert!(FixedHash::parse(&hash, algo, None).is_err(), "{hash}");
        }
        assert!(FixedHash::parse(&sri, ALGO, None).is_err());
        assert!(FixedHash::parse(&sri, algo, Some("text")).is_err());
    }

    #[test]
    fn canonical_sha1_hashes() {
        let algo = Some("sha1");
        // SHA-1 of "payload" checked with Nix 2.36.1.
        let bytes: [u8; 20] = [
            0x46, 0x20, 0x0b, 0x71, 0x52, 0xb9, 0x7e, 0x2f, 0x4b, 0x50, 0xf1, 0x61, 0x37, 0xb1,
            0x79, 0x31, 0x12, 0x64, 0x01, 0x5a,
        ];
        let hex = "46200b7152b97e2f4b50f16137b179311264015a";
        let hex_upper = hex.to_uppercase();
        let nix = "b80n84iig6qkfqgia15jyzmra9qhn826";
        let base64 = "RiALcVK5fi9LUPFhN7F5MRJkAVo=";
        let sri = "sha1-RiALcVK5fi9LUPFhN7F5MRJkAVo=";
        let sri_unpadded = sri.trim_end_matches('=');

        let flat = FixedHash::FlatSha1(bytes);
        let nar = FixedHash::NarSha1(bytes);
        assert_eq!(flat.sri(), sri);
        assert_eq!(nar.sri(), sri);
        assert_eq!(flat.method(), "flat");
        assert_eq!(nar.method(), "nar");
        assert_eq!(flat.encode("sri").unwrap(), sri);
        assert_eq!(flat.encode("base16").unwrap(), hex);
        assert_eq!(flat.encode("base64").unwrap(), base64);
        assert_eq!(flat.encode("nix32").unwrap(), nix);
        assert_eq!(flat.encode("base32").unwrap(), nix);

        for encoding in [hex, hex_upper.as_str(), nix, base64] {
            let typed = format!("sha1:{encoding}");
            for supplied in [None, Some(""), algo] {
                assert_eq!(FixedHash::parse(&typed, supplied, None).unwrap(), flat);
                assert_eq!(
                    FixedHash::parse(&typed, supplied, Some("recursive")).unwrap(),
                    nar
                );
            }
            assert!(FixedHash::parse(&typed, ALGO, None).is_err());
            assert!(FixedHash::parse_sha256(&typed, None, None).is_err());
        }
        for hash in [sri, sri_unpadded, base64, nix, hex, hex_upper.as_str()] {
            assert_eq!(FixedHash::parse(hash, algo, None).unwrap(), flat);
            assert_eq!(
                FixedHash::parse(hash, algo, Some("recursive")).unwrap(),
                nar
            );
        }
        for supplied in [None, Some("")] {
            for hash in [sri, sri_unpadded] {
                assert_eq!(
                    FixedHash::parse(hash, supplied, Some("flat")).unwrap(),
                    flat
                );
            }
            for bare in [base64, nix, hex] {
                assert!(FixedHash::parse(bare, supplied, None).is_err());
            }
        }
        for bad in [
            sri.replace("o=", "p="), // nonzero padding bits
            sri.replace("o=", "p"),
            format!("{sri}="),
            base64.trim_end_matches('=').to_owned(),
            nix.replace('0', "e"),
            nix[1..].to_owned(),
            format!("+{}", &hex[1..]),
            SRI.to_owned(),
            HEX.to_owned(),
        ] {
            assert!(FixedHash::parse(&bad, algo, None).is_err(), "{bad}");
        }
        assert!(FixedHash::parse(sri, ALGO, None).is_err());
        assert!(FixedHash::parse_sha256(sri, None, None).is_err());
        assert!(FixedHash::parse(sri, algo, Some("text")).is_err());
    }

    #[test]
    fn canonical_md5_hashes() {
        let algo = Some("md5");
        // MD5 of "payload" checked with Nix 2.36.1.
        let bytes: [u8; 16] = [
            0x32, 0x1c, 0x3c, 0xf4, 0x86, 0xed, 0x50, 0x91, 0x64, 0xed, 0xec, 0x1e, 0x19, 0x81,
            0xfe, 0xc8,
        ];
        let hex = "321c3cf486ed509164edec1e1981fec8";
        let hex_upper = hex.to_uppercase();
        let nix = "68zs0ij7pcxmj92l7dhvs3q71j";
        let base64 = "Mhw89IbtUJFk7eweGYH+yA==";
        let sri = "md5-Mhw89IbtUJFk7eweGYH+yA==";
        let sri_unpadded = sri.trim_end_matches('=');

        let flat = FixedHash::FlatMd5(bytes);
        let nar = FixedHash::NarMd5(bytes);
        assert_eq!(flat.sri(), sri);
        assert_eq!(nar.sri(), sri);
        assert_eq!(flat.method(), "flat");
        assert_eq!(nar.method(), "nar");
        assert_eq!(flat.encode("sri").unwrap(), sri);
        assert_eq!(flat.encode("base16").unwrap(), hex);
        assert_eq!(flat.encode("base64").unwrap(), base64);
        assert_eq!(flat.encode("nix32").unwrap(), nix);
        assert_eq!(flat.encode("base32").unwrap(), nix);

        for encoding in [hex, hex_upper.as_str(), nix, base64] {
            let typed = format!("md5:{encoding}");
            for supplied in [None, Some(""), algo] {
                assert_eq!(FixedHash::parse(&typed, supplied, None).unwrap(), flat);
                assert_eq!(
                    FixedHash::parse(&typed, supplied, Some("recursive")).unwrap(),
                    nar
                );
            }
            assert!(FixedHash::parse(&typed, ALGO, None).is_err());
            assert!(FixedHash::parse_sha256(&typed, None, None).is_err());
        }
        for hash in [sri, sri_unpadded, base64, nix, hex, hex_upper.as_str()] {
            assert_eq!(FixedHash::parse(hash, algo, None).unwrap(), flat);
            assert_eq!(
                FixedHash::parse(hash, algo, Some("recursive")).unwrap(),
                nar
            );
        }
        for supplied in [None, Some("")] {
            for hash in [sri, sri_unpadded] {
                assert_eq!(
                    FixedHash::parse(hash, supplied, Some("flat")).unwrap(),
                    flat
                );
            }
            for bare in [base64, nix, hex] {
                assert!(FixedHash::parse(bare, supplied, None).is_err());
            }
        }
        for bad in [
            format!("8{}", &nix[1..]), // overflow above 128 bits
            sri.replace("A==", "B=="), // nonzero padding bits
            sri.replace("A==", "B"),
            sri.strip_suffix('=').unwrap().to_owned(),
            base64.trim_end_matches('=').to_owned(),
            nix.replace('0', "e"),
            nix[1..].to_owned(),
            format!("+{}", &hex[1..]),
            SRI.to_owned(),
            HEX.to_owned(),
        ] {
            assert!(FixedHash::parse(&bad, algo, None).is_err(), "{bad}");
        }
        assert!(FixedHash::parse(sri, ALGO, None).is_err());
        assert!(FixedHash::parse_sha256(sri, None, None).is_err());
        assert!(FixedHash::parse(sri, algo, Some("text")).is_err());
    }

    // Every expectation comes from Nix 2.36.0, which was given the same
    // endings as the `outputHash` of a derivation.
    #[test]
    fn output_hashes_read_base64_loosely() {
        for (name, padding) in [("sha256", 1), ("sha512", 2), ("sha1", 1), ("md5", 2)] {
            let len = match name {
                "sha256" => 32,
                "sha512" => 64,
                "sha1" => 20,
                _ => 16,
            };
            let bytes: Vec<u8> = (0..len).map(|i| i * 3 + 3).collect();
            let sri = format!("{name}-{}", BASE64_STANDARD.encode(bytes));
            let expected = FixedHash::parse(&sri, None, None).unwrap();
            let digits = sri[name.len() + 1..].trim_end_matches('=');
            let accepts = |hash: &str, algo| match FixedHash::parse_output_hash(hash, algo, None) {
                Ok(actual) => {
                    assert_eq!(actual, expected, "{hash:?}");
                    true
                }
                Err(_) => false,
            };

            for end in [
                "",
                "=",
                "==",
                "===",
                "=r",
                "==r",
                "=rr",
                "=r=",
                "=\n",
                "\n",
                "\n\n",
                "=\nr",
                "= ",
                "=\t",
                "=\r",
                "=!",
                "=-",
                "=é",
                "=AAAAAAAAAAAA",
            ] {
                let hash = format!("{name}-{digits}{end}");
                assert!(accepts(&hash, None), "{hash:?}");
                assert!(accepts(&hash, Some(name)), "{hash:?}");
            }
            for end in [
                "r", "r=", "\nr", " ", "\t", "\r", "!", "A", "AAAA", "A=", "=:",
            ] {
                let hash = format!("{name}-{digits}{end}");
                assert!(!accepts(&hash, None), "{hash:?}");
            }

            // Without a dash, the padded length has to be exact.
            let (exact, other): (&[&str], &[&str]) = if padding == 1 {
                (&["=", "\n"], &["", "==", "=r", "=\n", "\n\n", " ", "r"])
            } else {
                (
                    &["==", "=r", "=\n", "\n\n", "= ", "=!"],
                    &["", "=", "===", "==r", "\n", "\nr", " ", "r="],
                )
            };
            for (ends, accepted) in [(exact, true), (other, false)] {
                for end in ends {
                    let bare = format!("{digits}{end}");
                    assert_eq!(accepts(&bare, Some(name)), accepted, "{bare:?}");
                    let typed = format!("{name}:{bare}");
                    assert_eq!(accepts(&typed, None), accepted, "{typed:?}");
                }
            }
            // A dash names the algorithm, unless a colon already has.
            if padding == 2 {
                assert!(accepts(&format!("{name}:{digits}=-"), None));
                assert!(!accepts(&format!("{digits}=-"), Some(name)));
            }

            let (head, tail) = digits.split_at(10);
            assert!(accepts(&format!("{name}-{head}\n{tail}"), None));
            assert!(!accepts(&format!("{name}-{head} {tail}"), None));
            assert!(!accepts(&format!("{name}-{head}={tail}"), None));
            assert!(!accepts(&format!("{name}-={digits}"), None));
            assert!(!accepts(&format!("\n{name}-{digits}"), None));
            assert!(!accepts(&sri, Some("blake3")));

            // Unused low bits of the last character do not count.
            let last = digits.as_bytes()[digits.len() - 1] as char;
            let next = (last as u8 + 1) as char;
            let loose = format!("{name}-{}{next}=", &digits[..digits.len() - 1]);
            assert!(accepts(&loose, None), "{loose}");
            assert!(FixedHash::parse(&loose, None, None).is_err());
            assert!(FixedHash::parse(&format!("{name}-{digits}=r"), None, None).is_err());
        }
    }
}
