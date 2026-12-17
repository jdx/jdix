//! Property tests for the unauthenticated channel pointer, the only feed input
//! parsed before a signature check. Run longer with `mise run fuzz`.

use mise_pkg_index::feed::Checkpoint;
use proptest::collection::vec;
use proptest::prelude::*;

proptest! {
    #[test]
    fn fuzz_valid_pointers_round_trip(sequence in 1u64.., digest in "[0-9a-f]{64}") {
        let pointer = format!(r#"{{"sequence":{sequence},"snapshot_sha256":"{digest}"}}"#);
        let checkpoint = Checkpoint::from_pointer(pointer.as_bytes()).unwrap();
        prop_assert_eq!(checkpoint.sequence(), sequence);
        prop_assert_eq!(checkpoint.snapshot_sha256(), digest.as_str());
    }

    #[test]
    fn fuzz_mutated_pointers_never_panic(
        sequence in 1u64..,
        digest in "[0-9a-f]{64}",
        edits in vec((any::<prop::sample::Index>(), any::<u8>()), 1..6),
    ) {
        let mut bytes =
            format!(r#"{{"sequence":{sequence},"snapshot_sha256":"{digest}"}}"#).into_bytes();
        for (at, value) in edits {
            let i = at.index(bytes.len());
            bytes[i] = value;
        }
        if let Ok(checkpoint) = Checkpoint::from_pointer(&bytes) {
            // Anything accepted is still a usable path component.
            prop_assert!(checkpoint.sequence() > 0);
            prop_assert_eq!(checkpoint.snapshot_sha256().len(), 64);
            prop_assert!(checkpoint.snapshot_sha256().bytes().all(|b| b.is_ascii_hexdigit()));
        }
    }

    #[test]
    fn fuzz_random_pointers_never_panic(bytes in vec(any::<u8>(), 0..300)) {
        let _ = Checkpoint::from_pointer(&bytes);
    }
}
