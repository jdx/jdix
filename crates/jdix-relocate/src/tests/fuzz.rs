//! Property tests for in-place reference rewriting over arbitrary file bytes.
//! Run longer with `mise run fuzz` or `PROPTEST_CASES=100000`.

use super::{jq, private};
use crate::{Report, binary, paths::Paths};
use proptest::collection::vec;
use proptest::prelude::*;

/// Pieces that put store references, near misses and binary magic next to
/// each other. `/nix/store` before a closure path overlaps two mentions.
const PIECES: &[&[u8]] = &[
    b"",
    b"/nix/store/",
    b"/nix/store",
    b"/nix",
    b"/nix/store/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-scrubbed",
    b"/nix/store/00000000000000000000000000000000-unmapped",
    b"/nix/store/short-name",
    b"-",
    b"/lib",
    b"\0",
    b"\xff",
];

/// Leading bytes that select the archive, ELF, Mach-O, zsh wordcode and Erlang checks.
const MAGIC: &[&[u8]] = &[
    b"!<arch>\n",
    b"!<thin>\n",
    b"\x7fELF\x02\x01\x01\0",
    b"\x7fELF\x01\x01\x01\0",
    b"\xcf\xfa\xed\xfe",
    b"\xca\xfe\xba\xbe",
    b"\x07\x06\x05\x04",
    b"FOR1\0\0\0\x08BEAM",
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

fn fixture() -> (super::Temp, Paths, Vec<String>) {
    let prefix = private();
    let closure = jq();
    let paths = Paths::new(prefix.path(), &closure).unwrap();
    let names = closure.into_iter().map(|o| o.store_path).collect();
    (prefix, paths, names)
}

// Found by the relocate_rewrite cargo-fuzz target: the first mention's final
// slash also begins the reference, which a scan past the mention skipped.
#[test]
fn overlapping_store_mentions_still_rewrite_the_reference() {
    let (_prefix, paths, closure) = fixture();
    let mut bytes = format!("#!/nix/store{}/bin/jq\n", closure[0]).into_bytes();
    assert!(paths.rewrite(&mut bytes).unwrap());
    assert!(memchr::memmem::find(&bytes, closure[0].as_bytes()).is_none());
    assert!(bytes.starts_with(b"#!/nix/store/"));

    let dangling_path = format!("{}-x", &closure[0][..43]);
    let mut unmapped = format!("/nix/store{dangling_path}").into_bytes();
    assert!(paths.rewrite(&mut unmapped).unwrap());
    assert!(paths.dangling().contains(&dangling_path));
    assert!(memchr::memmem::find(&unmapped, dangling_path.as_bytes()).is_none());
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
        header in prop::sample::select(MAGIC),
        pieces in vec(piece(), 0..24),
        framed in any::<bool>(),
    ) {
        let (_prefix, paths, closure) = fixture();
        let mut bytes = header.to_vec();
        let contents = assemble(&pieces, &closure);
        let wrapped = framed && header.starts_with(b"FOR1");
        if wrapped {
            // One chunk that holds a binary term, so that its string is read.
            let len = u32::try_from(contents.len()).unwrap();
            bytes.extend(b"Attr");
            bytes.extend((len + 6).to_be_bytes());
            bytes.extend([131, 109]);
            bytes.extend(len.to_be_bytes());
            bytes.extend(contents);
            bytes.resize(bytes.len().next_multiple_of(4), 0);
        } else {
            bytes.extend(contents);
        }
        // A module that states another length is refused before its chunks.
        if header.starts_with(b"FOR1") {
            let rest = u32::try_from(bytes.len() - 8).unwrap();
            bytes[4..8].copy_from_slice(&rest.to_be_bytes());
        }
        let len = bytes.len();
        let result = binary::rewrite(&mut bytes, &paths, &mut Report::default());
        prop_assert_eq!(bytes.len(), len);
        if wrapped && result.is_ok() {
            for path in &closure {
                let found = memchr::memmem::find(&bytes, path.as_bytes());
                prop_assert!(found.is_none(), "{} survived", path);
            }
        }
    }
}
