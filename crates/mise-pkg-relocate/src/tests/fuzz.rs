//! Property tests for in-place reference rewriting over arbitrary file bytes.
//! Run longer with `mise run fuzz` or `PROPTEST_CASES=100000`.

use super::{jq, private};
use crate::{Report, binary, paths::Paths};
use proptest::collection::vec;
use proptest::prelude::*;

/// Pieces that put store references, near misses and binary magic next to
/// each other. Index 0 is replaced by real closure paths.
const PIECES: &[&[u8]] = &[
    b"",
    b"/nix/store/",
    b"/nix/store/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-scrubbed",
    b"/nix/store/00000000000000000000000000000000-unmapped",
    b"/nix/store/short-name",
    b"-",
    b"/lib",
    b"\0",
    b"\x7fELF\x02\x01\x01\0",
    b"\xcf\xfa\xed\xfe",
    b"\xca\xfe\xba\xbe",
    b"\xff",
];

#[derive(Clone, Debug)]
enum Piece {
    Closure(prop::sample::Index),
    Fixed(prop::sample::Index),
    Random(Vec<u8>),
}

fn piece() -> impl Strategy<Value = Piece> {
    prop_oneof![
        any::<prop::sample::Index>().prop_map(Piece::Closure),
        any::<prop::sample::Index>().prop_map(Piece::Fixed),
        vec(any::<u8>(), 0..16).prop_map(Piece::Random),
    ]
}

fn assemble(pieces: &[Piece], closure: &[String]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for piece in pieces {
        match piece {
            Piece::Closure(i) => bytes.extend_from_slice(i.get(closure).as_bytes()),
            Piece::Fixed(i) => bytes.extend_from_slice(i.get(PIECES)),
            Piece::Random(random) => bytes.extend_from_slice(random),
        }
    }
    bytes
}

fn fixture() -> (tempfile::TempDir, Paths, Vec<String>) {
    let prefix = private();
    let closure = jq();
    let paths = Paths::new(prefix.path(), &closure).unwrap();
    let names = closure.into_iter().map(|o| o.store_path).collect();
    (prefix, paths, names)
}

proptest! {
    #[test]
    fn fuzz_reference_rewrites_keep_length_and_remove_every_reference(
        pieces in vec(piece(), 0..24),
    ) {
        let (_prefix, paths, closure) = fixture();
        let original = assemble(&pieces, &closure);
        let mut bytes = original.clone();
        match paths.rewrite(&mut bytes) {
            Ok(changed) => {
                prop_assert_eq!(bytes.len(), original.len());
                prop_assert_eq!(changed, bytes != original);
                for path in &closure {
                    let found = memchr::memmem::find(&bytes, path.as_bytes());
                    prop_assert!(found.is_none(), "{} survived", path);
                }
            }
            Err(err) => prop_assert_eq!(err.kind(), std::io::ErrorKind::InvalidData),
        }
    }

    #[test]
    fn fuzz_binary_rewrites_never_panic_or_resize(
        header in prop::sample::select(&PIECES[8..]),
        pieces in vec(piece(), 0..24),
    ) {
        let (_prefix, paths, closure) = fixture();
        let mut bytes = header.to_vec();
        bytes.extend(assemble(&pieces, &closure));
        let len = bytes.len();
        let _ = binary::rewrite(&mut bytes, &paths, &mut Report::default());
        prop_assert_eq!(bytes.len(), len);
    }
}
