//! Re-signing ad hoc Mach-O signatures in place over arbitrary bytes, as
//! relocation does after rewriting an image. Malformed images must be
//! refused with nothing changed, never panic. An accepted image keeps its
//! length, and signing it again changes nothing.
#![no_main]

use libfuzzer_sys::fuzz_target;
use mise_pkg_relocate::fuzzing::adhoc_resign;

fuzz_target!(|data: &[u8]| {
    let mut bytes = data.to_vec();
    if adhoc_resign(&mut bytes) {
        assert_eq!(bytes.len(), data.len());
        let signed = bytes.clone();
        assert!(adhoc_resign(&mut bytes));
        assert_eq!(bytes, signed);
    } else {
        assert_eq!(bytes, data);
    }
});
