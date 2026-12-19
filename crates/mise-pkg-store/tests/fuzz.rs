//! Property tests for the parsers that read cache and source bytes.
//! Run longer with `mise run fuzz` or `PROPTEST_CASES=100000`.

use base64::prelude::*;
use mise_pkg_store::Client;
use mise_pkg_store::source::{Entry, VerifiedSource};
use proptest::collection::{btree_map, vec};
use proptest::prelude::*;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{self, Cursor};

#[derive(Clone, Debug)]
enum Node {
    File { contents: Vec<u8>, executable: bool },
    Link(Vec<u8>),
    Dir(BTreeMap<Vec<u8>, Node>),
}

fn name() -> impl Strategy<Value = Vec<u8>> {
    "[a-z0-9_.-]{1,8}"
        .prop_filter("reserved name", |n| n != "." && n != "..")
        .prop_map(String::into_bytes)
}

fn node() -> impl Strategy<Value = Node> {
    let leaf = prop_oneof![
        (vec(any::<u8>(), 0..64), any::<bool>()).prop_map(|(contents, executable)| Node::File {
            contents,
            executable
        }),
        "[a-z/.]{1,16}".prop_map(|t| Node::Link(t.into_bytes())),
    ];
    leaf.prop_recursive(4, 32, 4, |inner| {
        btree_map(name(), inner, 0..4).prop_map(Node::Dir)
    })
}

fn root() -> impl Strategy<Value = BTreeMap<Vec<u8>, Node>> {
    btree_map(name(), node(), 0..5)
}

fn token(out: &mut Vec<u8>, value: &[u8]) {
    out.extend_from_slice(&(value.len() as u64).to_le_bytes());
    out.extend_from_slice(value);
    out.resize(out.len().next_multiple_of(8), 0);
}

fn encode_node(out: &mut Vec<u8>, node: &Node) {
    token(out, b"(");
    token(out, b"type");
    match node {
        Node::File {
            contents,
            executable,
        } => {
            token(out, b"regular");
            if *executable {
                token(out, b"executable");
                token(out, b"");
            }
            token(out, b"contents");
            token(out, contents);
        }
        Node::Link(target) => {
            token(out, b"symlink");
            token(out, b"target");
            token(out, target);
        }
        Node::Dir(entries) => {
            token(out, b"directory");
            for (name, child) in entries {
                token(out, b"entry");
                token(out, b"(");
                token(out, b"name");
                token(out, name);
                token(out, b"node");
                encode_node(out, child);
                token(out, b")");
            }
        }
    }
    token(out, b")");
}

fn nar(root: &BTreeMap<Vec<u8>, Node>) -> Vec<u8> {
    let mut out = Vec::new();
    token(&mut out, b"nix-archive-1");
    encode_node(&mut out, &Node::Dir(root.clone()));
    out
}

fn sri(bytes: &[u8]) -> String {
    format!("sha256-{}", BASE64_STANDARD.encode(Sha256::digest(bytes)))
}

fn files(prefix: &[u8], dir: &BTreeMap<Vec<u8>, Node>, out: &mut Vec<(Vec<u8>, Vec<u8>)>) {
    for (name, node) in dir {
        let path = if prefix.is_empty() {
            name.clone()
        } else {
            [prefix, b"/", name].concat()
        };
        match node {
            Node::File { contents, .. } => out.push((path, contents.clone())),
            Node::Dir(children) => files(&path, children, out),
            Node::Link(_) => {}
        }
    }
}

/// Check every invariant that holds for an accepted archive.
fn check_accepted(source: &VerifiedSource<'_>) {
    let mut previous: Option<&[u8]> = None;
    for (path, entry) in source.entries() {
        if let Some(previous) = previous {
            assert!(previous < path, "entries must be strictly ordered");
        }
        previous = Some(path);
        // Raw archive names may contain bytes that lookups refuse, such as
        // `:` or `\`. A lookup either returns the same bytes or refuses.
        if let (Ok(path), Entry::Regular { contents, .. }) = (std::str::from_utf8(path), entry)
            && !path.is_empty()
        {
            match source.file(path) {
                Ok(found) => assert_eq!(found, contents.bytes().unwrap()),
                Err(err) => assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{path:?}"),
            }
        }
    }
}

// A synthetic narinfo signed with the Ed25519 seed [7; 32].
const KEY: &str = "test:6kpsY+KcUgq+9VB7Ey7F+ZVHdq6+vnuSQh7qaRRG0iw=";
const ROOT: &str = "/nix/store/00000000000000000000000000000000-demo";
const INFO: &str = "StorePath: /nix/store/00000000000000000000000000000000-demo\n\
URL: nar/04zwf782yjwnh3q6hz5izfd6jyip8kgw6g6yj43fiqhbyhdd0dqw.nar\n\
Compression: none\n\
FileHash: sha256:04zwf782yjwnh3q6hz5izfd6jyip8kgw6g6yj43fiqhbyhdd0dqw\n\
FileSize: 120\n\
NarHash: sha256:04zwf782yjwnh3q6hz5izfd6jyip8kgw6g6yj43fiqhbyhdd0dqw\n\
NarSize: 120\n\
References: \n\
Sig: test:DLXjzaxcgoytK7eV91dIFpON2SfC3n84f1y/+ByM8SHRVThEq2lDFuu0W5xfPt1OLE0FnlcISTj8/kZ2vW13Cw==\n";

fn resolve(info: Vec<u8>) -> Result<usize, mise_pkg_store::Error> {
    let client = Client::new(KEY).unwrap();
    client
        .resolve(ROOT, |_| Ok::<_, io::Error>(Cursor::new(info.clone())))
        .map(|objects| objects.len())
}

proptest! {
    #[test]
    fn fuzz_generated_source_trees_round_trip(tree in root()) {
        let bytes = nar(&tree);
        let source = VerifiedSource::verify(&bytes, &sri(&bytes)).unwrap();
        check_accepted(&source);
        let mut expected = Vec::new();
        files(b"", &tree, &mut expected);
        for (path, contents) in expected {
            let path = String::from_utf8(path).unwrap();
            prop_assert_eq!(source.file(&path).unwrap(), contents.as_slice());
        }
    }

    #[test]
    fn fuzz_mutated_source_nars_never_panic(
        tree in root(),
        edits in vec((any::<prop::sample::Index>(), any::<u8>()), 1..8),
        cut in any::<prop::sample::Index>(),
        truncate in any::<bool>(),
    ) {
        let mut bytes = nar(&tree);
        for (at, value) in edits {
            let i = at.index(bytes.len());
            bytes[i] = value;
        }
        if truncate {
            bytes.truncate(cut.index(bytes.len() + 1));
        }
        if let Ok(source) = VerifiedSource::verify(&bytes, &sri(&bytes)) {
            check_accepted(&source);
        }
    }

    #[test]
    fn fuzz_random_source_nars_never_panic(bytes in vec(any::<u8>(), 0..512)) {
        if let Ok(source) = VerifiedSource::verify(&bytes, &sri(&bytes)) {
            check_accepted(&source);
        }
    }

    #[test]
    fn fuzz_mutated_narinfos_never_panic(
        edits in vec((any::<prop::sample::Index>(), any::<u8>()), 0..6),
        extra in vec(any::<u8>(), 0..32),
        insert_at in any::<prop::sample::Index>(),
    ) {
        let mut info = INFO.as_bytes().to_vec();
        for (at, value) in &edits {
            let i = at.index(info.len());
            info[i] = *value;
        }
        let at = insert_at.index(info.len() + 1);
        info.splice(at..at, extra.iter().copied());
        let unchanged = info == INFO.as_bytes();
        let result = resolve(info);
        if unchanged {
            prop_assert_eq!(result.unwrap(), 1);
        }
    }

    #[test]
    fn fuzz_random_narinfos_never_panic(info in vec(any::<u8>(), 0..1024)) {
        prop_assert!(resolve(info).is_err());
    }
}
