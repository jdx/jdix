//! The catalog channel pointer, the only feed input read before a signature.
#![no_main]

use libfuzzer_sys::fuzz_target;
use mise_pkg_index::feed::Checkpoint;

fuzz_target!(|bytes: &[u8]| {
    if let Ok(checkpoint) = Checkpoint::from_pointer(bytes) {
        assert!(checkpoint.sequence() > 0);
        let digest = checkpoint.snapshot_sha256();
        assert!(digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()));
    }
});
