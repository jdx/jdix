//! zsh wordcode (`.zwc`) parsing and in-place rewriting over arbitrary
//! bytes, relocating into a prefix and renaming the store. Malformed dumps
//! must be refused, never panic. An accepted rewrite must keep the length,
//! leave no closure path behind and leave every prelude, header word and
//! instruction byte-identical. Read with zsh's tokens as text, it must equal
//! what the plain reference scan makes of the whole original, so every
//! reference passed the same checks, such as the case-alias refusal.
#![no_main]

use libfuzzer_sys::fuzz_target;
use mise_pkg_relocate::StoreObject;
use mise_pkg_relocate::fuzzing::{zsh_detokenized, zsh_instructions, zsh_wordcode};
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
        object("/nix/store/11111111111111111111111111111111-demo-1.0n"),
        object("/nix/store/22222222222222222222222222222222-zsh-5.9"),
    ];
    for (prefix, rename) in [("/tmp/fuzz-prefix", false), ("/tmp/abcde", true)] {
        let prefix = Path::new(prefix);
        let mut bytes = data.to_vec();
        let Ok(Some(changed)) = zsh_wordcode(prefix, &closure, rename, &mut bytes) else {
            continue;
        };
        assert_eq!(bytes.len(), data.len());
        assert_eq!(changed, bytes != data);
        if changed {
            // Only a dump that parses is changed.
            for range in zsh_instructions(data).unwrap() {
                assert_eq!(bytes[range.clone()], data[range]);
            }
            let (_, expected) = zsh_detokenized(prefix, &closure, rename, data)
                .expect("the plain scan refuses a reference the rewrite accepted");
            let (text, _) = zsh_detokenized(prefix, &closure, rename, &bytes).unwrap();
            assert!(text == expected, "a reference resolved differently");
        }
        for object in &closure {
            let found = bytes
                .windows(object.store_path.len())
                .any(|w| w == object.store_path.as_bytes());
            assert!(!found, "{} survived", object.store_path);
        }
    }
});
