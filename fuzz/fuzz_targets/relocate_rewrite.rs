//! In-place store reference rewriting over arbitrary file bytes, including
//! the ELF and Mach-O checks. Rewrites must never change the file length.
#![no_main]

use libfuzzer_sys::fuzz_target;
use mise_pkg_relocate::StoreObject;
use mise_pkg_relocate::fuzzing::rewrite;
use std::path::Path;

fn object(store_path: &str) -> StoreObject {
    StoreObject {
        store_path: store_path.into(),
        nar_hash: format!("sha256:{}", "1".repeat(52)),
    }
}

fuzz_target!(|data: &[u8]| {
    let closure = [
        object("/nix/store/11111111111111111111111111111111-demo-1.0"),
        object("/nix/store/22222222222222222222222222222222-glibc-2.40"),
    ];
    let mut bytes = data.to_vec();
    if rewrite(Path::new("/tmp/fuzz-prefix"), &closure, &mut bytes).is_ok() {
        assert_eq!(bytes.len(), data.len());
        for object in &closure {
            let found = bytes
                .windows(object.store_path.len())
                .any(|w| w == object.store_path.as_bytes());
            assert!(!found, "{} survived", object.store_path);
        }
    }
});
