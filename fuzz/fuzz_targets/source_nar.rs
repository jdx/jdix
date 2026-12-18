//! Source NARs pinned by a flake lock: decode, index and look up files.
#![no_main]

use base64::prelude::*;
use libfuzzer_sys::fuzz_target;
use mise_pkg_store::source::{Entry, VerifiedSource};
use sha2::{Digest, Sha256};

fuzz_target!(|nar: &[u8]| {
    // Pin the input's own hash so the decoder, not the digest check, sees it.
    let pin = format!("sha256-{}", BASE64_STANDARD.encode(Sha256::digest(nar)));
    let Ok(source) = VerifiedSource::verify(nar, &pin) else {
        return;
    };
    let mut previous: Option<&[u8]> = None;
    for (path, entry) in source.entries() {
        assert!(previous.is_none_or(|p| p < path), "entries out of order");
        previous = Some(path);
        if let (Ok(path), Entry::Regular { contents, .. }) = (std::str::from_utf8(path), entry)
            && !path.is_empty()
            && let Ok(found) = source.file(path)
        {
            assert_eq!(found, contents.bytes().unwrap());
        }
    }
});
