//! zsh wordcode (`.zwc`) parsing and in-place rewriting over arbitrary
//! bytes. Malformed dumps must be refused, never panic. An accepted rewrite
//! must keep the length, leave no closure path behind and leave every
//! prelude, header word and instruction byte-identical.
#![no_main]

use libfuzzer_sys::fuzz_target;
use mise_pkg_relocate::StoreObject;
use mise_pkg_relocate::fuzzing::{zsh_instructions, zsh_wordcode};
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
        object("/nix/store/22222222222222222222222222222222-zsh-5.9"),
    ];
    let mut bytes = data.to_vec();
    if let Ok(changed) = zsh_wordcode(Path::new("/tmp/fuzz-prefix"), &closure, &mut bytes) {
        assert_eq!(bytes.len(), data.len());
        assert_eq!(changed, bytes != data);
        if changed {
            // Only a dump that parses is changed.
            for range in zsh_instructions(data).unwrap() {
                assert_eq!(bytes[range.clone()], data[range]);
            }
        }
        for object in &closure {
            let found = bytes
                .windows(object.store_path.len())
                .any(|w| w == object.store_path.as_bytes());
            assert!(!found, "{} survived", object.store_path);
        }
    }
});
