//! Locking against a synthetic transport: GitHub-shaped archives and Git
//! protocol version 2 ref listings written here, a local repository created
//! with gix, and expected output recorded from Nix 2.36.1.

use super::graph::{Graph, PathBudget};
use super::*;
use flate2::{Compression, write::GzEncoder};
use sha2::{Digest, Sha256};
use std::cell::{Cell, RefCell};
use std::io::Write;
use std::path::PathBuf;

mod arguments;
mod converted;
mod immutable_links;
mod kept;
mod kept_overrides;
mod local_inputs;
mod messages;
mod origins;
mod overridden;
mod relative_flakes;
mod relative_parents;
mod relative_paths;

thread_local! {
    // The NAR bytes that sources in memory may have, instead of the real limit.
    pub(super) static MOST_IN_MEMORY: Cell<Option<usize>> = const { Cell::new(None) };
}

const REV_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const REV_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const REV_C: &str = "cccccccccccccccccccccccccccccccccccccccc";
const REV_D: &str = "dddddddddddddddddddddddddddddddddddddddd";
const LEAF: &[u8] = b"{ outputs = { self }: { }; }\n";
// 2026-12-03 09:05:35 UTC, as in the recorded nixpkgs lock.
const TIME: u64 = 1_796_288_735;
const LOCK_PATH: &str = "/work/fx/flake.lock";

// Recorded from Nix 2.36.1 (`nix flake lock` in the nixpkgs fixture).
const RECORDED_NP_LOCK: &str = r#"{
  "nodes": {
    "nixpkgs": {
      "locked": {
        "lastModified": 1796288735,
        "narHash": "sha256-T8KUB70oTLD9fjeCP0yS2gNVD4FiVTParnFUtZy42oI=",
        "owner": "NixOS",
        "repo": "nixpkgs",
        "rev": "dd3cfcafd3168dacca0c76edcb40f60247041ade",
        "type": "github"
      },
      "original": {
        "owner": "NixOS",
        "repo": "nixpkgs",
        "rev": "dd3cfcafd3168dacca0c76edcb40f60247041ade",
        "type": "github"
      }
    },
    "root": {
      "inputs": {
        "nixpkgs": "nixpkgs"
      }
    }
  },
  "root": "root",
  "version": 7
}
"#;

// Recorded from Nix 2.36.1 (`nix flake lock` with a git+file input).
const RECORDED_GIT_LOCK: &str = r#"{
  "nodes": {
    "dep": {
      "locked": {
        "lastModified": 1797707685,
        "narHash": "sha256-8nlXeX5WBkeew456O4lP0fADc3HMg1rKCe7dK3UFwe0=",
        "ref": "refs/heads/main",
        "rev": "26a6c301df7e4765e0bc4fbf2124c8b63fe7addf",
        "revCount": 1,
        "type": "git",
        "url": "file:///work/dep"
      },
      "original": {
        "type": "git",
        "url": "file:///work/dep"
      }
    },
    "root": {
      "inputs": {
        "dep": "dep"
      }
    }
  },
  "root": "root",
  "version": 7
}
"#;

// The recorded dependency flake. Its git tree hashes to the recorded
// narHash and store path.
const DEP_FLAKE: &[u8] = b"{\n  outputs = { self }: { lib.value = \"from-dep\"; };\n}\n";

fn pkt(out: &mut Vec<u8>, line: &str) {
    out.extend_from_slice(format!("{:04x}{line}\n", line.len() + 5).as_bytes());
}

fn sri(bytes: &[u8]) -> String {
    use base64::prelude::*;
    format!("sha256-{}", BASE64_STANDARD.encode(Sha256::digest(bytes)))
}

// The NAR of a directory of regular files, written from the published format.
fn flat_nar(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut files = files.to_vec();
    files.sort();
    let mut tokens: Vec<&[u8]> = vec![b"nix-archive-1", b"(", b"type", b"directory"];
    for (name, contents) in &files {
        tokens.extend_from_slice(&[
            b"entry",
            b"(",
            b"name",
            name.as_bytes(),
            b"node",
            b"(",
            b"type",
            b"regular",
            b"contents",
            contents,
            b")",
            b")",
        ]);
    }
    tokens.push(b")");
    let mut out = Vec::new();
    for token in tokens {
        out.extend_from_slice(&(token.len() as u64).to_le_bytes());
        out.extend_from_slice(token);
        out.resize(out.len().next_multiple_of(8), 0);
    }
    out
}

// Shaped like a GitHub archive: a PAX global header with the commit, then
// everything under one "<repo>-<rev>/" directory, every mtime the commit's.
fn github_tarball(rev: &str, files: &[(&str, &[u8])], mtime: u64) -> Vec<u8> {
    let mut tar = tar::Builder::new(Vec::new());
    let mut append = |path: &str, kind: tar::EntryType, mode: u32, data: &[u8]| {
        let mut header = tar::Header::new_ustar();
        header.set_path(path).unwrap();
        header.set_entry_type(kind);
        header.set_mode(mode);
        header.set_mtime(mtime);
        header.set_size(data.len() as u64);
        header.set_cksum();
        tar.append(&header, data).unwrap();
    };
    let comment = format!("52 comment={rev}\n");
    append(
        "pax_global_header",
        tar::EntryType::XGlobalHeader,
        0o666,
        comment.as_bytes(),
    );
    let top = format!("repo-{rev}/");
    append(&top, tar::EntryType::Directory, 0o775, b"");
    for (name, data) in files {
        append(
            &format!("{top}{name}"),
            tar::EntryType::Regular,
            0o664,
            data,
        );
    }
    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
    gz.write_all(&tar.into_inner().unwrap()).unwrap();
    gz.finish().unwrap()
}

/// A fake HTTPS transport. Git repositories answer the protocol version 2
/// advertisement and `ls-refs`; other URLs serve fixed bodies.
#[derive(Default)]
struct Fake {
    bodies: BTreeMap<String, Vec<u8>>,
    // Repository base URL → (name, id, symref target).
    refs: BTreeMap<String, Vec<(String, String, Option<String>)>>,
    // The `Link` headers of every archive.
    links: Option<String>,
    log: RefCell<Vec<String>>,
}

impl Fake {
    fn github(&mut self, owner: &str, repo: &str, rev: &str, files: &[(&str, &[u8])]) {
        self.bodies.insert(
            format!("https://github.com/{owner}/{repo}/archive/{rev}.tar.gz"),
            github_tarball(rev, files, TIME),
        );
    }

    fn head(&mut self, owner: &str, repo: &str, rev: &str) {
        self.refs.insert(
            format!("https://github.com/{owner}/{repo}.git"),
            vec![
                (
                    "HEAD".into(),
                    rev.into(),
                    Some("refs/heads/main".to_owned()),
                ),
                ("refs/heads/main".into(), rev.into(), None),
            ],
        );
    }

    fn send(&self, request: &Request<'_>) -> io::Result<io::Cursor<Vec<u8>>> {
        let url = request.url;
        self.log.borrow_mut().push(url.to_owned());
        if let Some(base) = url.strip_suffix("/info/refs?service=git-upload-pack")
            && self.refs.contains_key(base)
        {
            assert_eq!(request.headers, [("Git-Protocol", "version=2")]);
            let mut out = Vec::new();
            pkt(&mut out, "# service=git-upload-pack");
            out.extend_from_slice(b"0000");
            for line in [
                "version 2",
                "ls-refs=unborn",
                "fetch=shallow filter",
                "object-format=sha1",
            ] {
                pkt(&mut out, line);
            }
            out.extend_from_slice(b"0000");
            return Ok(io::Cursor::new(out));
        }
        if let Some(base) = url.strip_suffix("/git-upload-pack")
            && let Some(refs) = self.refs.get(base)
        {
            let body = String::from_utf8_lossy(request.body.expect("a POST")).into_owned();
            assert!(body.contains("command=ls-refs"), "{body}");
            let prefixes: Vec<&str> = body
                .split('\n')
                .filter_map(|line| line.split_once("ref-prefix ").map(|(_, p)| p))
                .collect();
            let mut out = Vec::new();
            for (name, id, symref) in refs {
                if prefixes.iter().any(|p| name.starts_with(p)) {
                    let mut line = format!("{id} {name}");
                    if let Some(target) = symref {
                        line += &format!(" symref-target:{target}");
                    }
                    pkt(&mut out, &line);
                }
            }
            out.extend_from_slice(b"0000");
            return Ok(io::Cursor::new(out));
        }
        if let (Some(slot), Some(links)) = (request.link, &self.links) {
            slot.set(links.clone()).unwrap();
        }
        match self.bodies.get(url) {
            Some(body) => Ok(io::Cursor::new(body.clone())),
            None => Err(io::Error::new(io::ErrorKind::NotFound, "404")),
        }
    }

    fn take_log(&self) -> Vec<String> {
        std::mem::take(&mut self.log.borrow_mut())
    }
}

fn offline(request: &Request<'_>) -> io::Result<io::Empty> {
    panic!("unexpected request for {}", request.url)
}

#[test]
fn reserializes_recorded_locks_byte_for_byte() {
    for recorded in [RECORDED_NP_LOCK, RECORDED_GIT_LOCK] {
        assert_eq!(Graph::parse(recorded).unwrap().serialize(), recorded);
    }
    let empty = r#"{"nodes":{"root":{}},"root":"root","version":7}"#;
    assert_eq!(
        Graph::parse(empty).unwrap().serialize(),
        "{\n  \"nodes\": {\n    \"root\": {}\n  },\n  \"root\": \"root\",\n  \"version\": 7\n}\n"
    );
}

#[test]
fn formats_dates_in_utc() {
    assert_eq!(date(0), "1970-01-01");
    assert_eq!(date(TIME), "2026-12-03");
    assert_eq!(date(1_797_707_685), "2026-12-19");
    assert_eq!(date(951_782_400), "2000-02-29");
}

#[test]
fn keeps_a_recorded_lock_without_any_request() {
    let flake = "{\n  inputs.nixpkgs.url = \"github:NixOS/nixpkgs/dd3cfcafd3168dacca0c76edcb40f60247041ade\";\n  outputs = { self, nixpkgs }: { };\n}\n";
    let outcome = FlakeLocker::new(flake, Some(RECORDED_NP_LOCK))
        .resolve(offline)
        .unwrap();
    assert!(!outcome.should_write());
    assert!(outcome.changes().is_empty());
    assert_eq!(outcome.message(Path::new(LOCK_PATH)), None);
    assert_eq!(outcome.lock(), RECORDED_NP_LOCK);
}

#[test]
fn creates_a_lock_for_a_github_branch() {
    let mut fake = Fake::default();
    fake.head("demo", "lib", REV_A);
    fake.github("demo", "lib", REV_A, &[("flake.nix", LEAF)]);
    let flake = r#"{ inputs.lib.url = "github:demo/lib"; outputs = { self, lib }: { }; }"#;
    let outcome = FlakeLocker::new(flake, None)
        .resolve(|request| fake.send(request))
        .unwrap();
    assert_eq!(
        fake.take_log(),
        [
            "https://github.com/demo/lib.git/info/refs?service=git-upload-pack",
            "https://github.com/demo/lib.git/git-upload-pack",
            &format!("https://github.com/demo/lib/archive/{REV_A}.tar.gz"),
        ]
    );
    let hash = sri(&flat_nar(&[("flake.nix", LEAF)]));
    let expected = format!(
        r#"{{
  "nodes": {{
    "lib": {{
      "locked": {{
        "lastModified": {TIME},
        "narHash": "{hash}",
        "owner": "demo",
        "repo": "lib",
        "rev": "{REV_A}",
        "type": "github"
      }},
      "original": {{
        "owner": "demo",
        "repo": "lib",
        "type": "github"
      }}
    }},
    "root": {{
      "inputs": {{
        "lib": "lib"
      }}
    }}
  }},
  "root": "root",
  "version": 7
}}
"#
    );
    assert_eq!(outcome.lock(), expected);
    assert!(outcome.created() && outcome.should_write());
    let encoded = hash.replace('=', "%3D").replace('+', "%2B");
    assert_eq!(
        outcome.message(Path::new(LOCK_PATH)).unwrap(),
        format!(
            "warning: creating lock file \"{LOCK_PATH}\": \n\
             • Added input 'lib':\n    \
             'github:demo/lib/{REV_A}?narHash={encoded}' (2026-12-03)\n"
        )
    );

    // Locking again changes nothing and fetches nothing.
    let again = FlakeLocker::new(flake, Some(outcome.lock()))
        .resolve(offline)
        .unwrap();
    assert!(!again.should_write());

    // A new commit on the branch: update re-resolves it.
    fake.head("demo", "lib", REV_B);
    let leaf_b: &[u8] = b"{ outputs = { self }: { b = 1; }; }\n";
    fake.github("demo", "lib", REV_B, &[("flake.nix", leaf_b)]);
    let updated = FlakeLocker::new(flake, Some(outcome.lock()))
        .update_all()
        .resolve(|request| fake.send(request))
        .unwrap();
    assert!(updated.should_write() && !updated.created());
    let hash_b = sri(&flat_nar(&[("flake.nix", leaf_b)]))
        .replace('=', "%3D")
        .replace('+', "%2B");
    assert_eq!(
        updated.message(Path::new(LOCK_PATH)).unwrap(),
        format!(
            "warning: updating lock file \"{LOCK_PATH}\":\n\
             • Updated input 'lib':\n    \
             'github:demo/lib/{REV_A}?narHash={encoded}' (2026-12-03)\n  \
             → 'github:demo/lib/{REV_B}?narHash={hash_b}' (2026-12-03)\n"
        )
    );
}

// A dependency flake "a" whose own lock pins "nixpkgs" and "utils".
fn dependency(fake: &mut Fake) -> String {
    let child_lock = Graph::parse(&format!(
        r#"{{"nodes": {{
            "nixpkgs": {{"locked": {{"lastModified": 1, "narHash": "sha256-n", "owner": "o", "repo": "nixpkgs", "rev": "{REV_C}", "type": "github"}},
                        "original": {{"owner": "o", "repo": "nixpkgs", "type": "github"}}}},
            "utils": {{"inputs": {{"nixpkgs": ["nixpkgs"]}},
                      "locked": {{"lastModified": 2, "narHash": "sha256-u", "owner": "o", "repo": "utils", "rev": "{REV_D}", "type": "github"}},
                      "original": {{"owner": "o", "repo": "utils", "type": "github"}}}},
            "root": {{"inputs": {{"nixpkgs": "nixpkgs", "utils": "utils"}}}}
        }}, "root": "root", "version": 7}}"#
    ))
    .unwrap()
    .serialize();
    let child_flake = r#"{
      inputs.nixpkgs.url = "github:o/nixpkgs";
      inputs.utils = { url = "github:o/utils"; inputs.nixpkgs.follows = "nixpkgs"; };
      outputs = _: { };
    }"#;
    fake.github(
        "o",
        "a",
        REV_A,
        &[
            ("flake.nix", child_flake.as_bytes()),
            ("flake.lock", child_lock.as_bytes()),
        ],
    );
    fake.github("o", "nixpkgs", REV_B, &[("flake.nix", LEAF)]);
    fake.github("o", "data", REV_B, &[("data.json", b"{}\n")]);
    child_lock
}

#[test]
fn copies_an_input_flakes_own_lock_and_renames_collisions() {
    let mut fake = Fake::default();
    dependency(&mut fake);
    let flake = format!(
        r#"{{
          inputs.a.url = "github:o/a/{REV_A}";
          inputs.nixpkgs.url = "github:o/nixpkgs/{REV_B}";
          inputs.data = {{ url = "github:o/data/{REV_B}"; flake = false; }};
          outputs = _: {{ }};
        }}"#
    );
    let outcome = FlakeLocker::new(&flake, None)
        .resolve(|request| fake.send(request))
        .unwrap();
    // The child's own inputs come from its lock, without a fetch.
    let mut log = fake.take_log();
    log.sort();
    assert_eq!(
        log,
        [
            format!("https://github.com/o/a/archive/{REV_A}.tar.gz"),
            format!("https://github.com/o/data/archive/{REV_B}.tar.gz"),
            format!("https://github.com/o/nixpkgs/archive/{REV_B}.tar.gz"),
        ]
    );
    let lock: Value = serde_json::from_str(outcome.lock()).unwrap();
    let nodes = &lock["nodes"];
    assert_eq!(
        nodes["root"]["inputs"],
        json(r#"{"a": "a", "data": "data", "nixpkgs": "nixpkgs_2"}"#)
    );
    assert_eq!(
        nodes["a"]["inputs"],
        json(r#"{"nixpkgs": "nixpkgs", "utils": "utils"}"#)
    );
    assert_eq!(nodes["nixpkgs"]["locked"]["rev"], REV_C);
    assert_eq!(nodes["nixpkgs_2"]["locked"]["rev"], REV_B);
    // Follows paths from the child's lock are rebased below "a".
    assert_eq!(
        nodes["utils"]["inputs"],
        json(r#"{"nixpkgs": ["a", "nixpkgs"]}"#)
    );
    assert_eq!(nodes["data"]["flake"], false);
    assert_eq!(nodes["data"].get("inputs"), None);
    assert_eq!(nodes["a"].get("flake"), None);
    let changes: Vec<String> = outcome.changes().iter().map(ToString::to_string).collect();
    assert_eq!(changes.len(), 6, "{changes:#?}");
    assert_eq!(
        changes[3],
        "• Added input 'a/utils/nixpkgs':\n    follows 'a/nixpkgs'"
    );

    // A parent override replaces the child's input with a follows.
    let with_follows = flake.replace(
        "inputs.data",
        "inputs.a.inputs.nixpkgs.follows = \"nixpkgs\";\n inputs.data",
    );
    let followed = FlakeLocker::new(&with_follows, Some(outcome.lock()))
        .resolve(offline)
        .unwrap();
    let lock: Value = serde_json::from_str(followed.lock()).unwrap();
    assert_eq!(
        lock["nodes"]["root"]["inputs"]["nixpkgs"],
        "nixpkgs",
        "{}",
        followed.lock()
    );
    assert_eq!(
        lock["nodes"]["a"]["inputs"]["nixpkgs"],
        json(r#"["nixpkgs"]"#)
    );
    assert_eq!(
        followed.message(Path::new(LOCK_PATH)).unwrap(),
        format!(
            "warning: updating lock file \"{LOCK_PATH}\":\n\
             • Updated input 'a/nixpkgs':\n    \
             'github:o/nixpkgs/{REV_C}?narHash=sha256-n' (1970-01-01)\n  \
             → follows 'nixpkgs'\n"
        )
    );

    // Dropping the override again fetches "a" to read its declaration.
    let restored = FlakeLocker::new(&flake, Some(followed.lock()))
        .resolve(|request| fake.send(request))
        .unwrap();
    assert_eq!(
        fake.take_log(),
        [format!("https://github.com/o/a/archive/{REV_A}.tar.gz")]
    );
    // Its own lock pins the input again, so the first lock comes back.
    assert_eq!(restored.lock(), outcome.lock());
}

fn json(text: &str) -> Value {
    serde_json::from_str(text).unwrap()
}

// Path syntax that nixpkgs and other flakes use in their outputs.
const PATHS: &str = r#"
    lib = import ./lib;
    here = import ./. { };
    parent = ../sibling;
    named = name: ./pkgs/${name}/default.nix;
    absolute = /etc/hosts;
    lookup = <nixpkgs/lib>;
    position = __curPos;
"#;

#[test]
fn paths_in_outputs_do_not_affect_locking() {
    let mut fake = Fake::default();
    let child = format!(
        r#"{{
          inputs.leaf.url = "github:o/leaf/{REV_B}";
          outputs = {{ self, leaf }}: {{ {PATHS} }};
        }} # no newline after this comment"#
    );
    fake.github("o", "child", REV_A, &[("flake.nix", child.as_bytes())]);
    fake.head("o", "child", REV_A);
    fake.github("o", "leaf", REV_B, &[("flake.nix", LEAF)]);
    let flake = format!(
        r#"{{
          inputs.child.url = "github:o/child";
          outputs = {{ self, child }}: {{ {PATHS} }};
        }}"#
    );
    let created = FlakeLocker::new(&flake, None)
        .resolve(|request| fake.send(request))
        .unwrap();
    let lock: Value = serde_json::from_str(created.lock()).unwrap();
    assert_eq!(lock["nodes"]["child"]["locked"]["rev"], REV_A);
    assert_eq!(
        lock["nodes"]["child"]["inputs"],
        json(r#"{"leaf": "leaf"}"#)
    );
    assert_eq!(lock["nodes"]["leaf"]["locked"]["rev"], REV_B);

    // Updating reads both declarations again.
    fake.take_log();
    for locker in [
        FlakeLocker::new(&flake, Some(created.lock())).update_all(),
        FlakeLocker::new(&flake, Some(created.lock())).update_inputs(["child"]),
    ] {
        let updated = locker.resolve(|request| fake.send(request)).unwrap();
        assert!(!fake.take_log().is_empty());
        assert_eq!(updated.lock(), created.lock());
    }
}

#[test]
fn a_path_in_an_input_declaration_is_still_refused() {
    for inputs in [
        "inputs.a.url = /etc;",
        "inputs.a.url = <nixpkgs>;",
        "inputs = import ./inputs.nix;",
        "inputs.a.url = builtins.readFile ./url;",
        "inputs.a = { type = \"path\"; path = ./sub; };",
    ] {
        let flake = format!("{{ {inputs} outputs = _: {{ }}; }}");
        let error = FlakeLocker::new(&flake, None).resolve(offline).unwrap_err();
        assert!(matches!(error, BuildError::Invalid(_)), "{inputs}: {error}");
        assert!(
            error.to_string().contains("flake.nix: "),
            "{inputs}: {error}"
        );
    }
}

#[test]
fn updates_only_named_inputs_and_warns_about_unknown_ones() {
    let mut fake = Fake::default();
    fake.head("o", "x", REV_A);
    fake.head("o", "y", REV_A);
    fake.github("o", "x", REV_A, &[("flake.nix", LEAF)]);
    fake.github("o", "y", REV_A, &[("flake.nix", LEAF)]);
    let flake =
        r#"{ inputs.x.url = "github:o/x"; inputs.y.url = "github:o/y"; outputs = _: { }; }"#;
    let first = FlakeLocker::new(flake, None)
        .resolve(|request| fake.send(request))
        .unwrap();
    fake.take_log();

    let unknown = FlakeLocker::new(flake, Some(first.lock()))
        .update_inputs(["nope"])
        .resolve(offline)
        .unwrap();
    assert_eq!(
        unknown.warnings(),
        ["'nope' does not match any input of this flake"]
    );
    assert!(!unknown.should_write());

    fake.head("o", "x", REV_B);
    fake.head("o", "y", REV_B);
    fake.github("o", "x", REV_B, &[("flake.nix", LEAF)]);
    let updated = FlakeLocker::new(flake, Some(first.lock()))
        .update_inputs(["x"])
        .resolve(|request| fake.send(request))
        .unwrap();
    assert!(fake.take_log().iter().all(|url| !url.contains("/o/y")));
    let lock: Value = serde_json::from_str(updated.lock()).unwrap();
    assert_eq!(lock["nodes"]["x"]["locked"]["rev"], REV_B);
    assert_eq!(lock["nodes"]["y"]["locked"]["rev"], REV_A);
    assert_eq!(updated.changes().len(), 1);
}

#[test]
fn fails_closed() {
    let mut fake = Fake::default();
    fake.github("o", "x", REV_A, &[("flake.nix", LEAF)]);
    // A pinned narHash must match.
    let flake = format!(
        r#"{{ inputs.x.url = "github:o/x/{REV_A}?narHash=sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="; outputs = _: {{ }}; }}"#
    );
    let err = FlakeLocker::new(&flake, None)
        .resolve(|request| fake.send(request))
        .unwrap_err();
    assert!(matches!(err, BuildError::Invalid(_)), "{err}");
    // A transport failure stops the resolution.
    let flake = r#"{ inputs.x.url = "github:o/x/0000000000000000000000000000000000000000"; outputs = _: { }; }"#;
    let err = FlakeLocker::new(flake, None)
        .resolve(|request| fake.send(request))
        .unwrap_err();
    assert!(matches!(err, BuildError::Fetch { .. }), "{err}");
    // An input flake without flake.nix.
    fake.github("o", "y", REV_A, &[("README", b"hi\n")]);
    let flake = format!(r#"{{ inputs.y.url = "github:o/y/{REV_A}"; outputs = _: {{ }}; }}"#);
    let err = FlakeLocker::new(&flake, None)
        .resolve(|request| fake.send(request))
        .unwrap_err();
    assert!(
        err.to_string().contains("does not contain a 'flake.nix'"),
        "{err}"
    );
    // Registry references are never resolved, but a locked one is kept.
    let flake = r#"{ inputs.nixpkgs = { }; outputs = _: { }; }"#;
    let err = FlakeLocker::new(flake, None).resolve(offline).unwrap_err();
    assert!(matches!(err, BuildError::Unsupported(_)), "{err}");
    let registry_lock = RECORDED_NP_LOCK.replace(
        "\"original\": {\n        \"owner\": \"NixOS\",\n        \"repo\": \"nixpkgs\",\n        \"rev\": \"dd3cfcafd3168dacca0c76edcb40f60247041ade\",\n        \"type\": \"github\"\n      }",
        "\"original\": {\n        \"id\": \"nixpkgs\",\n        \"type\": \"indirect\"\n      }",
    );
    let kept = FlakeLocker::new(flake, Some(&registry_lock))
        .resolve(offline)
        .unwrap();
    assert!(!kept.should_write());
}

#[test]
fn prefetches_a_github_revision() {
    let mut fake = Fake::default();
    fake.github("o", "x", REV_A, &[("flake.nix", LEAF)]);
    let prefetched =
        prefetch_flake(&format!("github:o/x/{REV_A}"), |request| fake.send(request)).unwrap();
    let hash = sri(&flat_nar(&[("flake.nix", LEAF)]));
    assert_eq!(prefetched.nar_hash, hash);
    assert_eq!(
        prefetched.json(),
        format!(
            r#"{{"hash":"{hash}","locked":{{"lastModified":{TIME},"owner":"o","repo":"x","rev":"{REV_A}","type":"github"}},"original":{{"owner":"o","repo":"x","rev":"{REV_A}","type":"github"}},"storePath":"{}"}}"#,
            prefetched.store_path
        )
    );
    assert_eq!(
        prefetched.message(),
        format!(
            "Downloaded 'github:o/x/{REV_A}' to '{}' (hash '{hash}').",
            prefetched.store_path
        )
    );
}

#[test]
fn a_prefetch_message_escapes_the_reference() {
    let prefetched = Prefetched {
        locked: serde_json::json!({"type": "tarball", "url": "https://h/a\u{1b}[2J\nb\u{202e}.tar"}),
        original: serde_json::json!({}),
        nar_hash: "sha256-x".into(),
        store_path: "/nix/store/x-source".into(),
    };
    let message = prefetched.message();
    let start = r"Downloaded 'https://h/a\u{1b}[2J\u{a}b\u{202e}.tar' to ";
    assert!(message.starts_with(start), "{message:?}");
    assert!(prefetched.json().contains(r"/a\u001b[2J\nb"));
}

#[test]
fn fetches_a_github_flake_with_self_metadata() {
    use jdix_nix_eval::verified::{Attribute, AttributeRequest};

    let flake_nix: &[u8] = br#"{
        outputs = { self }: {
            info = {
                inherit (self) rev shortRev lastModified lastModifiedDate narHash;
                path = self.outPath;
            };
        };
    }"#;
    let mut fake = Fake::default();
    fake.github("o", "x", REV_A, &[("flake.nix", flake_nix)]);
    let fetched = fetch_flake(&format!("github:o/x/{REV_A}"), |req| fake.send(req)).unwrap();
    let hash = sri(&flat_nar(&[("flake.nix", flake_nix)]));
    assert_eq!(fetched.nar_hash, hash);
    assert_eq!(fetched.flake.nar_hash(), hash);
    assert_eq!(fetched.locked["narHash"], hash);
    assert_eq!(fetched.locked["rev"], REV_A);
    for value in [&fetched.locked, &fetched.original] {
        let mut sorted = value.clone();
        sorted.sort_all_objects();
        assert_eq!(value.to_string(), sorted.to_string());
    }

    let inputs = fetched
        .flake
        .fetch::<io::Empty>(|_| unreachable!())
        .unwrap();
    let mut req = AttributeRequest::new(Attribute::Fragment("info"));
    req.output = jdix_nix_eval::Output::Json;
    let evaluated = fetched
        .flake
        .evaluate_attribute(&inputs, "x86_64-linux", req, None)
        .unwrap();
    let info: serde_json::Value =
        serde_json::from_str(&evaluated.value.to_json().unwrap()).unwrap();
    assert_eq!(
        info,
        serde_json::json!({
            "rev": REV_A,
            "shortRev": &REV_A[..7],
            "lastModified": TIME,
            "lastModifiedDate": "20261203090535",
            "narHash": hash,
            "path": fetched.store_path,
        })
    );
}

#[test]
fn fetches_a_tarball_flake_with_last_modified() {
    use jdix_nix_eval::verified::{Attribute, AttributeRequest};

    let flake_nix: &[u8] = br#"{
        outputs = { self }: {
            info = {
                inherit (self) lastModified lastModifiedDate narHash;
                path = self.outPath;
            };
        };
    }"#;
    let url = "https://example.com/pkg-1.0.tar.gz";
    let mut fake = Fake::default();
    fake.bodies.insert(
        url.into(),
        github_tarball(REV_A, &[("flake.nix", flake_nix)], TIME),
    );
    let fetched = fetch_flake(url, |req| fake.send(req)).unwrap();
    let hash = sri(&flat_nar(&[("flake.nix", flake_nix)]));
    let inputs = fetched
        .flake
        .fetch::<io::Empty>(|_| unreachable!())
        .unwrap();
    let mut req = AttributeRequest::new(Attribute::Fragment("info"));
    req.output = jdix_nix_eval::Output::Json;
    let evaluated = fetched
        .flake
        .evaluate_attribute(&inputs, "x86_64-linux", req, None)
        .unwrap();
    let info: serde_json::Value =
        serde_json::from_str(&evaluated.value.to_json().unwrap()).unwrap();
    assert_eq!(info["lastModified"], TIME);
    assert_eq!(info["lastModifiedDate"], "20261203090535");
    assert_eq!(info["narHash"], hash);
    assert_eq!(info["path"], fetched.store_path);
}

#[test]
fn fetches_a_github_flake_in_a_subdirectory() {
    use jdix_nix_eval::verified::{Attribute, AttributeRequest};

    let flake_nix: &[u8] = br#"{ outputs = { self }: { rev = self.shortRev; }; }"#;
    let mut fake = Fake::default();
    fake.github("o", "x", REV_A, &[("sub/flake.nix", flake_nix)]);
    let fetched =
        fetch_flake(&format!("github:o/x/{REV_A}?dir=sub"), |req| fake.send(req)).unwrap();
    let inputs = fetched
        .flake
        .fetch::<io::Empty>(|_| unreachable!())
        .unwrap();
    let evaluated = fetched
        .flake
        .evaluate_attribute(
            &inputs,
            "x86_64-linux",
            AttributeRequest::new(Attribute::Fragment("rev")),
            None,
        )
        .unwrap();
    assert_eq!(
        evaluated.value.to_json().unwrap(),
        format!("\"{}\"", &REV_A[..7])
    );
}

#[test]
fn locks_a_git_https_input() {
    use super::super::git::tests::{Server, expected_nar, fixture};
    let fixture = fixture();
    let rev = hex::encode(fixture.rev);
    let server = Server::new(fixture.repo);
    let url = "https://git.example.com/team/lib.git";
    let mut refs = Fake::default();
    refs.refs.insert(
        url.to_owned(),
        vec![
            ("HEAD".into(), rev.clone(), Some("refs/heads/main".into())),
            ("refs/heads/main".into(), rev.clone(), None),
        ],
    );
    let send = |request: &Request<'_>| {
        let ls_refs = request
            .body
            .is_some_and(|body| body.windows(15).any(|w| w == b"command=ls-refs"));
        if ls_refs {
            refs.send(request)
        } else {
            server.respond(request)
        }
    };
    let flake = format!(
        r#"{{ inputs.lib = {{ url = "git+{url}"; flake = false; }}; outputs = _: {{ }}; }}"#
    );
    let outcome = FlakeLocker::new(&flake, None).resolve(send).unwrap();
    let lock: Value = serde_json::from_str(outcome.lock()).unwrap();
    let hash = sri(&expected_nar());
    assert_eq!(
        lock["nodes"]["lib"]["locked"],
        serde_json::json!({
            "lastModified": fixture.time,
            "narHash": hash,
            "ref": "refs/heads/main",
            "rev": rev,
            "revCount": 4,
            "type": "git",
            "url": url,
        })
    );
    // Shallow inputs record no revCount.
    let flake = flake.replace(".git\"", ".git?shallow=1\"");
    let outcome = FlakeLocker::new(&flake, None).resolve(send).unwrap();
    let lock: Value = serde_json::from_str(outcome.lock()).unwrap();
    assert_eq!(lock["nodes"]["lib"]["locked"]["shallow"], true);
    assert_eq!(lock["nodes"]["lib"]["locked"].get("revCount"), None);
}

struct GitRepo {
    dir: tempfile::TempDir,
}

impl GitRepo {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        gix::init(dir.path()).unwrap();
        Self { dir }
    }

    fn path(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap()
    }

    // Commit `files` on top of HEAD and check them out with a matching index.
    fn commit(&self, files: &[(&str, &[u8])], time: u64) -> String {
        let repo = gix::open_opts(self.dir.path(), gix::open::Options::isolated()).unwrap();
        let mut entries = Vec::new();
        for (name, contents) in files {
            let path = self.dir.path().join(name);
            let mut names = name.rsplit('/');
            let mut entry = gix::objs::tree::Entry {
                mode: gix::objs::tree::EntryKind::Blob.into(),
                filename: names.next().unwrap().into(),
                oid: repo.write_blob(contents).unwrap().detach(),
            };
            // Each named directory holds a single entry.
            for directory in names {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                let tree = gix::objs::Tree {
                    entries: vec![entry],
                };
                entry = gix::objs::tree::Entry {
                    mode: gix::objs::tree::EntryKind::Tree.into(),
                    filename: directory.into(),
                    oid: repo.write_object(tree).unwrap().detach(),
                };
            }
            entries.push(entry);
            std::fs::write(path, contents).unwrap();
        }
        entries.sort();
        let tree = repo
            .write_object(gix::objs::Tree { entries })
            .unwrap()
            .detach();
        let signature = gix::actor::SignatureRef {
            name: "T".into(),
            email: "t@example.com".into(),
            time: &format!("{time} +0000"),
        };
        let parents: Vec<gix::ObjectId> = repo
            .head_id()
            .ok()
            .map(|id| id.detach())
            .into_iter()
            .collect();
        let id = repo
            .commit_as(signature, signature, "HEAD", "commit", tree, parents)
            .unwrap();
        repo.index_from_tree(&tree)
            .unwrap()
            .write(Default::default(), Default::default())
            .unwrap();
        id.to_string()
    }

    fn head_ref(&self) -> String {
        let repo = gix::open_opts(self.dir.path(), gix::open::Options::isolated()).unwrap();
        repo.head_name().unwrap().unwrap().as_bstr().to_string()
    }
}

#[test]
fn locks_a_local_git_input_as_recorded() {
    let repo = GitRepo::new();
    let time = 1_797_707_685;
    let rev = repo.commit(&[("flake.nix", DEP_FLAKE)], time);
    let path = repo.path();
    let url = format!("file://{}", path.display());
    let flake = format!(r#"{{ inputs.dep.url = "git+{url}"; outputs = _: {{ }}; }}"#);
    let outcome = FlakeLocker::new(&flake, None).resolve(offline).unwrap();
    let head = repo.head_ref();
    let recorded = RECORDED_GIT_LOCK
        .replace("file:///work/dep", &url)
        .replace("26a6c301df7e4765e0bc4fbf2124c8b63fe7addf", &rev)
        .replace("refs/heads/main", &head);
    assert_eq!(outcome.lock(), recorded);
    assert_eq!(
        outcome.message(Path::new("/work/fx/flake.lock")).unwrap(),
        format!(
            "warning: creating lock file \"/work/fx/flake.lock\": \n\
             • Added input 'dep':\n    \
             'git+{url}?ref={head}&rev={rev}' (2026-12-19)\n"
        )
    );

    // The recorded prefetch: same hash and store path as upstream.
    let prefetched = prefetch_flake(&format!("git+{url}"), offline).unwrap();
    assert_eq!(
        prefetched.nar_hash,
        "sha256-8nlXeX5WBkeew456O4lP0fADc3HMg1rKCe7dK3UFwe0="
    );
    assert_eq!(
        prefetched.store_path,
        "/nix/store/qz7qjlkq4qg6l3d3p1q3gmlrr4yrlvy4-source"
    );
    assert_eq!(
        prefetched.locked,
        serde_json::json!({
            "lastModified": time,
            "ref": head,
            "rev": rev,
            "revCount": 1,
            "type": "git",
            "url": url,
        })
    );

    // A dirty worktree cannot be locked.
    std::fs::write(path.join("flake.nix"), b"{ outputs = _: { }; }\n").unwrap();
    let err = FlakeLocker::new(&flake, None).resolve(offline).unwrap_err();
    assert!(err.to_string().contains("dirty"), "{err}");

    // A new commit: `flake update dep` reports the change.
    let next = repo.commit(&[("flake.nix", b"{ outputs = _: { }; }\n")], time + 47);
    let updated = FlakeLocker::new(&flake, Some(outcome.lock()))
        .update_inputs(["dep"])
        .resolve(offline)
        .unwrap();
    assert_eq!(
        updated.message(Path::new("/work/fx/flake.lock")).unwrap(),
        format!(
            "warning: updating lock file \"/work/fx/flake.lock\":\n\
             • Updated input 'dep':\n    \
             'git+{url}?ref={head}&rev={rev}' (2026-12-19)\n  \
             → 'git+{url}?ref={head}&rev={next}' (2026-12-19)\n"
        )
    );
    let lock: Value = serde_json::from_str(updated.lock()).unwrap();
    assert_eq!(lock["nodes"]["dep"]["locked"]["revCount"], 2);
}

// Nix locks such an input with its submodule contents, which this locker does
// not fetch. It must not lock the plain tree instead.
#[test]
fn a_git_input_that_requests_submodules_is_not_locked_without_them() {
    let lock = |options: &str| {
        let repo = GitRepo::new();
        let dep = format!("{{ inputs.self = {{ {options} }}; outputs = _: {{ }}; }}\n");
        repo.commit(&[("flake.nix", dep.as_bytes())], 1_797_707_685);
        let url = format!("git+file://{}", repo.path().display());
        let flake = format!(r#"{{ inputs.dep.url = "{url}"; outputs = _: {{ }}; }}"#);
        let outcome = FlakeLocker::new(&flake, None).resolve(offline);
        // An input that is no flake has no options.
        let source = flake.replace("dep.url", "dep.flake = false; inputs.dep.url");
        FlakeLocker::new(&source, None).resolve(offline).unwrap();
        outcome.map(|_| ()).map_err(|err| err.to_string())
    };
    for option in ["submodules", "lfs"] {
        let err = lock(&format!("{option} = true;")).unwrap_err();
        let expected = format!("input 'dep': its flake sets inputs.self.{option} = true");
        assert!(err.contains(&expected), "{err}");
    }
    lock("").unwrap();
    lock("submodules = false; lfs = false;").unwrap();
}

#[test]
fn a_github_flake_ignores_its_self_options() {
    use jdix_nix_eval::verified::{Attribute, AttributeRequest};

    let flake_nix: &[u8] = br#"{
        inputs.self.submodules = true;
        outputs = { self }: { info = self ? submodules; };
    }"#;
    let mut fake = Fake::default();
    fake.github("o", "x", REV_A, &[("flake.nix", flake_nix)]);
    let fetched = fetch_flake(&format!("github:o/x/{REV_A}"), |req| fake.send(req)).unwrap();
    let inputs = fetched
        .flake
        .fetch::<io::Empty>(|_| unreachable!())
        .unwrap();
    let mut req = AttributeRequest::new(Attribute::Fragment("info"));
    req.output = jdix_nix_eval::Output::Json;
    let evaluated = fetched
        .flake
        .evaluate_attribute(&inputs, "x86_64-linux", req, None)
        .unwrap();
    assert_eq!(evaluated.value.to_json().unwrap(), "false");
}

#[test]
fn fetches_local_git_input_and_rejects_mismatches() {
    use crate::sources::fetch::{FetchedSources, cache::Disabled};
    use sha2::{Digest, Sha256};
    let digest = |text: &str| -> [u8; 32] { Sha256::digest(text.as_bytes()).into() };
    let repo = GitRepo::new();
    let time = 1_797_707_685;
    let _rev = repo.commit(&[("flake.nix", DEP_FLAKE)], time);
    let url = format!("file://{}", repo.path().display());
    let flake = format!(r#"{{ inputs.dep.url = "git+{url}"; outputs = _: {{ }}; }}"#);
    let outcome = FlakeLocker::new(&flake, None).resolve(offline).unwrap();
    let lock_text = outcome.lock();
    let sources =
        FetchedSources::fetch_with(lock_text, digest(lock_text), &Disabled, offline).unwrap();
    assert!(sources.archives().unwrap().contains_key("dep"));

    let mut bad_hash: Value = serde_json::from_str(lock_text).unwrap();
    bad_hash["nodes"]["dep"]["locked"]["narHash"] =
        serde_json::json!("sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=");
    let bad_hash = bad_hash.to_string();
    let err = FetchedSources::fetch_with(&bad_hash, digest(&bad_hash), &Disabled, offline)
        .err()
        .unwrap();
    assert!(err.to_string().contains("NAR hash mismatch"), "{err}");

    let mut bad_time: Value = serde_json::from_str(lock_text).unwrap();
    bad_time["nodes"]["dep"]["locked"]["lastModified"] = serde_json::json!(time + 1);
    let bad_time = bad_time.to_string();
    let err = FetchedSources::fetch_with(&bad_time, digest(&bad_time), &Disabled, offline)
        .err()
        .unwrap();
    assert!(err.to_string().contains("lastModified mismatch"), "{err}");

    let mut bad_count: Value = serde_json::from_str(lock_text).unwrap();
    bad_count["nodes"]["dep"]["locked"]["revCount"] = serde_json::json!(99);
    let bad_count = bad_count.to_string();
    let err = FetchedSources::fetch_with(&bad_count, digest(&bad_count), &Disabled, offline)
        .err()
        .unwrap();
    assert!(err.to_string().contains("revCount mismatch"), "{err}");
}

#[test]
fn a_local_commit_over_a_limit_is_not_a_corrupt_repository() {
    use crate::sources::fetch::git::local::{Selector, read};
    use jdix_store::source::TarballLimits;
    let repo = GitRepo::new();
    let files: [(&str, &[u8]); 3] = [("a", b"a"), ("b", b"b"), ("c", b"c")];
    let small = repo.commit(&files, 1_797_707_685);
    let large = repo.commit(&[("a", &vec![0; 17 << 20])], 1_797_707_686);
    let fetch = |rev: &str, nar_bytes, entries| {
        let limits = TarballLimits { nar_bytes, entries };
        read(&repo.path(), Selector::Rev(rev), false, limits, "dep")
    };
    assert!(fetch(&small, 4096, 4).is_ok());
    // Objects are counted and their bytes added up while they are read, and
    // again when the archive is written.
    for (rev, nar_bytes, entries) in [
        (&small, 4096, 1),
        (&small, 4096, 3),
        (&small, 64, 4),
        (&large, 4096, 4),
    ] {
        let err = fetch(rev, nar_bytes, entries).err().unwrap();
        assert!(err.is_limit(), "{err:?}");
    }
    let absent = BuildError::from(fetch(&"0".repeat(40), 4096, 4).err().unwrap());
    assert!(matches!(absent, BuildError::Invalid(_)), "{absent}");
}

#[test]
fn locks_a_path_input() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("flake.nix"), LEAF).unwrap();
    let path = dir.path().canonicalize().unwrap();
    let flake = format!(
        r#"{{ inputs.p.url = "path:{}"; outputs = _: {{ }}; }}"#,
        path.display()
    );
    let outcome = FlakeLocker::new(&flake, None).resolve(offline).unwrap();
    let lock: Value = serde_json::from_str(outcome.lock()).unwrap();
    let locked = &lock["nodes"]["p"]["locked"];
    assert_eq!(locked["narHash"], sri(&flat_nar(&[("flake.nix", LEAF)])));
    assert_eq!(locked["path"], path.display().to_string());
    assert_eq!(locked["type"], "path");
    assert!(locked["lastModified"].as_u64().unwrap() > 0);
    assert_eq!(
        lock["nodes"]["p"]["original"],
        serde_json::json!({"path": path.display().to_string(), "type": "path"})
    );
}

#[test]
fn a_linked_directory_makes_the_worktree_dirty() {
    let repo = GitRepo::new();
    let files: [(&str, &[u8]); 2] = [("flake.nix", DEP_FLAKE), ("sub/file", b"marker\n")];
    repo.commit(&files, 1_797_707_685);
    let path = repo.path();
    let flake = format!(
        r#"{{ inputs.dep.url = "git+file://{}"; outputs = _: {{ }}; }}"#,
        path.display()
    );
    FlakeLocker::new(&flake, None).resolve(offline).unwrap();

    // The same file, but outside the worktree. It must not even be read.
    let outside = tempfile::tempdir().unwrap();
    std::fs::rename(path.join("sub"), outside.path().join("sub")).unwrap();
    std::os::unix::fs::symlink(outside.path().join("sub"), path.join("sub")).unwrap();
    let err = FlakeLocker::new(&flake, None).resolve(offline).unwrap_err();
    assert!(err.to_string().contains("dirty"), "{err}");
}

#[test]
fn a_later_override_wins_before_an_earlier_one_is_parsed() {
    let mut fake = Fake::default();
    fake.github("o", "x", REV_A, &[("flake.nix", LEAF)]);
    fake.github("o", "x", REV_B, &[("flake.nix", LEAF)]);
    let flake = format!(r#"{{ inputs.x.url = "github:o/x/{REV_A}"; outputs = _: {{ }}; }}"#);
    let outcome = FlakeLocker::new(&flake, None)
        .override_input("x", "git+ftp://unsupported")
        .override_input("x", &format!("github:o/x/{REV_B}"))
        .resolve(|request| fake.send(request))
        .unwrap();
    let lock: Value = serde_json::from_str(outcome.lock()).unwrap();
    assert_eq!(lock["nodes"]["x"]["locked"]["rev"], REV_B);
    let err = FlakeLocker::new(&flake, None)
        .override_input("x", "git+ftp://unsupported")
        .resolve(|request| fake.send(request))
        .unwrap_err();
    assert!(matches!(err, BuildError::Unsupported(_)), "{err}");
}

#[test]
fn follows_must_lead_to_an_input() {
    let mut fake = Fake::default();
    fake.github("o", "x", REV_A, &[("flake.nix", LEAF)]);
    let x = format!(r#"inputs.x.url = "github:o/x/{REV_A}";"#);
    // A forward reference, a chain and the root itself are fine.
    let flake = format!(
        r#"{{ inputs.a.follows = "b"; inputs.b.follows = "x"; {x} inputs.self_.follows = ""; outputs = _: {{ }}; }}"#
    );
    let outcome = FlakeLocker::new(&flake, None)
        .resolve(|request| fake.send(request))
        .unwrap();
    let lock: Value = serde_json::from_str(outcome.lock()).unwrap();
    assert_eq!(lock["nodes"]["root"]["inputs"]["a"], json(r#"["b"]"#));
    assert_eq!(lock["nodes"]["root"]["inputs"]["self_"], json("[]"));
    for flake in [
        format!(r#"{{ inputs.alias.follows = "missing"; {x} outputs = _: {{ }}; }}"#),
        format!(r#"{{ inputs.alias.follows = "x/missing"; {x} outputs = _: {{ }}; }}"#),
        r#"{ inputs.a.follows = "b"; inputs.b.follows = "a"; outputs = _: { }; }"#.to_owned(),
    ] {
        let err = FlakeLocker::new(&flake, None)
            .resolve(|request| fake.send(request))
            .unwrap_err();
        assert!(err.to_string().contains("which is not an input"), "{err}");
    }
}

#[test]
fn never_returns_a_lock_too_large_to_read_again() {
    let mut fake = Fake::default();
    let url = format!("https://example.com/{}.json", "x".repeat(4000));
    fake.bodies.insert(url.clone(), b"{}\n".to_vec());
    // Letters in the names of the inputs fill up the lock.
    let limit = jdix_nix_eval::locked_inputs::MAX_LOCK_BYTES;
    let lock = |fake: &mut Fake, letters: usize| {
        let mut flake = format!("let u = \"{url}\"; in {{ inputs = {{\n");
        for i in 0..31 {
            let more = "a".repeat((letters + i) / 31);
            flake += &format!("i{i}{more} = {{ url = u; flake = false; }};\n");
        }
        flake += "}; outputs = _: { }; }\n";
        let outcome = FlakeLocker::new(&flake, None).resolve(|request| fake.send(request));
        // The source was downloaded once and reused for every input.
        assert_eq!(fake.take_log(), std::slice::from_ref(&url));
        outcome.map(|outcome| outcome.lock().to_owned())
    };
    // A name is in the lock three times.
    let (small, next) = (lock(&mut fake, 0).unwrap(), lock(&mut fake, 1).unwrap());
    let step = next.len() - small.len();
    let most = (limit - small.len()) / step;
    let largest = lock(&mut fake, most).unwrap();
    assert!(largest.len() > limit - step && largest.len() <= limit);
    // Evaluation has the same limit.
    use jdix_nix_eval::locked_inputs::{Error, resolve};
    assert_ne!(resolve(&largest).err(), Some(Error::Limit));
    assert_eq!(resolve(&" ".repeat(limit + 1)).err(), Some(Error::Limit));
    let err = lock(&mut fake, most + 1).unwrap_err().to_string();
    let bytes = format!("has {} bytes", largest.len() + step);
    assert!(
        err.contains(&bytes) && err.contains("256 KiB (262144 bytes)"),
        "{err}"
    );
}

#[test]
fn updates_a_nested_input_through_only_the_named_path_of_a_shared_node() {
    let mut fake = Fake::default();
    fake.head("o", "c", REV_D);
    fake.github("o", "c", REV_D, &[("flake.nix", LEAF)]);
    let old = format!(
        r#"{{"nodes": {{
            "c": {{"locked": {{"lastModified": 1, "narHash": "sha256-c", "owner": "o", "repo": "c", "rev": "{REV_C}", "type": "github"}},
                  "original": {{"owner": "o", "repo": "c", "type": "github"}}}},
            "root": {{"inputs": {{"a": "s", "b": "s"}}}},
            "s": {{"inputs": {{"child": "c"}},
                  "locked": {{"lastModified": 1, "narHash": "sha256-s", "owner": "o", "repo": "s", "rev": "{REV_A}", "type": "github"}},
                  "original": {{"owner": "o", "repo": "s", "rev": "{REV_A}", "type": "github"}}}}
        }}, "root": "root", "version": 7}}"#
    );
    let flake = format!(
        r#"{{ inputs.a.url = "github:o/s/{REV_A}"; inputs.b.url = "github:o/s/{REV_A}"; outputs = _: {{ }}; }}"#
    );
    // Without updates, the node stays shared.
    let kept = FlakeLocker::new(&flake, Some(&old))
        .resolve(offline)
        .unwrap();
    let lock: Value = serde_json::from_str(kept.lock()).unwrap();
    assert_eq!(
        lock["nodes"]["root"]["inputs"],
        json(r#"{"a": "a", "b": "a"}"#)
    );
    // Updating b/child leaves a/child alone, in either visiting order.
    for (named, other) in [("b", "a"), ("a", "b")] {
        let updated = FlakeLocker::new(&flake, Some(&old))
            .update_inputs([format!("{named}/child")])
            .resolve(|request| fake.send(request))
            .unwrap();
        assert!(updated.warnings().is_empty(), "{:?}", updated.warnings());
        let lock: Value = serde_json::from_str(updated.lock()).unwrap();
        let nodes = &lock["nodes"];
        let child = |input: &str| {
            let parent = nodes["root"]["inputs"][input].as_str().unwrap();
            let child = nodes[parent]["inputs"]["child"].as_str().unwrap();
            nodes[child]["locked"]["rev"].clone()
        };
        assert_eq!(child(named), REV_D, "{}", updated.lock());
        assert_eq!(child(other), REV_C, "{}", updated.lock());
    }
}

#[test]
fn a_nar_hash_pin_must_be_a_string() {
    for flake in [
        format!(
            r#"{{ inputs.x = {{ url = "github:o/x/{REV_A}"; narHash = true; }}; outputs = _: {{ }}; }}"#
        ),
        format!(
            r#"{{ inputs.x = {{ type = "github"; owner = "o"; repo = "x"; rev = "{REV_A}"; narHash = 1; }}; outputs = _: {{ }}; }}"#
        ),
    ] {
        let err = FlakeLocker::new(&flake, None).resolve(offline).unwrap_err();
        assert!(
            err.to_string().contains("'narHash' must be a string"),
            "{err}"
        );
    }
}

#[test]
fn the_list_of_changes_shows_no_credential() {
    let shown = |url: &str| {
        let url = url.to_owned();
        LockTarget::Locked {
            url,
            last_modified: None,
        }
        .to_string()
    };
    for at in ["@", "%40", "%2540"] {
        let url = format!("github:o/r/{REV_A}?dir=user:SECRET{at}h");
        assert_eq!(shown(&url), "'github:***'");
    }
    let url = format!("github:o/r/{REV_A}?dir=sub&narHash=sha256-a%2Bb%3D");
    assert_eq!(shown(&url), format!("'{url}'"));
}

// Beside a type, the URL is requested as it is written, so a server can answer `&` and
// `%26` differently. Without one, both are requested as `%26`.
#[test]
fn a_typed_url_with_another_path_is_locked_again() {
    let base = "https://example.org";
    let flake = |kind: &str, url: &str| {
        format!(
            r#"{{ inputs.n = {{ {kind}url = "{base}/{url}"; flake = false; }};
                outputs = _: {{ }}; }}"#
        )
    };
    let send = |_: &Request<'_>| Ok::<_, io::Error>(io::Cursor::new(b"data".to_vec()));
    let relock = |kind: &str, old: &str, new: &str| {
        let first = FlakeLocker::new(&flake(kind, old), None).resolve(send);
        let first = first.unwrap().lock().to_owned();
        let declared = flake(kind, new);
        let second = FlakeLocker::new(&declared, Some(&first))
            .resolve(send)
            .unwrap();
        let kept = second.lock() == first;
        // Evaluation reads no recorded URL with one of these as it is.
        if !json(&first)["nodes"]["n"]["locked"]["url"]
            .as_str()
            .unwrap()
            .contains(['&', '+'])
        {
            let accepted = jdix_nix_eval::locked_inputs::reconcile(&declared, &first).is_ok();
            assert_eq!(accepted, kept, "{kind}{old} {new}");
        }
        (
            kept,
            json(second.lock())["nodes"]["n"]["locked"]["url"].clone(),
        )
    };
    let file = r#"type = "file"; "#;
    for (old, new) in [("a%26b", "a&b"), ("a&b", "a%26b"), ("a&b?x=1", "a%26b?x=1")] {
        assert_eq!(
            relock(file, old, new),
            (false, format!("{base}/{new}").into())
        );
        assert!(relock("", old, new).0, "{old} {new}");
    }
    // Nix and older releases keep these, so their locks still work.
    for (old, new) in [("a~b", "a%7Eb"), ("a+b", "a%2Bb"), ("a&b?x=1", "a&b?x=1")] {
        assert_eq!(
            relock(file, old, new),
            (true, format!("{base}/{old}").into())
        );
    }
    // An older jdix recorded a URL without a type as it was written.
    let written = FlakeLocker::new(&flake(file, "a&b"), None).resolve(send);
    let written = written.unwrap().lock().to_owned();
    let kept = FlakeLocker::new(&flake("", "a&b"), Some(&written)).resolve(send);
    assert_eq!(kept.unwrap().lock(), written);
}

#[test]
fn locks_the_null_device_without_opening_it() {
    // The hash Nix 2.36.0 locks for an empty file.
    let hash = "sha256-d6xi4mKdjkX2JFicDIv5niSzpyI0m/Hnm8GGAIU04kY=";
    for url in ["file:///dev/null", "file:/dev/null"] {
        for declared in [
            format!(r#"url = "file+{url}";"#),
            format!(r#"url = "{url}";"#),
            format!(r#"type = "file"; url = "{url}";"#),
        ] {
            let flake =
                format!(r#"{{ inputs.n = {{ {declared} flake = false; }}; outputs = _: {{ }}; }}"#);
            let outcome = FlakeLocker::new(&flake, None).resolve(offline).unwrap();
            let lock = json(outcome.lock());
            assert_eq!(
                lock["nodes"]["n"],
                serde_json::json!({
                    "flake": false,
                    "locked": {"narHash": hash, "type": "file", "url": url},
                    "original": {"type": "file", "url": url},
                }),
                "{declared}"
            );
            // The evaluator accepts what was locked.
            jdix_nix_eval::locked_inputs::reconcile(&flake, outcome.lock()).unwrap();
        }
        let encoded = hash.replace('+', "%2B").replace('=', "%3D");
        for declared in [
            format!(r#"url = "{url}?narHash={encoded}";"#),
            format!(r#"type = "file"; url = "{url}"; narHash = "{hash}";"#),
        ] {
            let flake =
                format!(r#"{{ inputs.n = {{ {declared} flake = false; }}; outputs = _: {{ }}; }}"#);
            let outcome = FlakeLocker::new(&flake, None).resolve(offline).unwrap();
            let lock = json(outcome.lock());
            assert_eq!(lock["nodes"]["n"]["original"]["narHash"], hash);
            jdix_nix_eval::locked_inputs::reconcile(&flake, outcome.lock()).unwrap();
        }
        // The evaluator reads a pin and a query as this does.
        let bare = hash.trim_end_matches('=');
        for (declared, pin) in [
            (format!(r#"url = "{url}?";"#), None),
            (format!(r#"url = "{url}?&narHash={encoded}&";"#), Some(hash)),
            (format!(r#"url = "{url}?n%61rHash={encoded}";"#), Some(hash)),
            (
                format!(r#"type = "file"; url = "{url}"; narHash = "{bare}";"#),
                Some(bare),
            ),
        ] {
            let flake =
                format!(r#"{{ inputs.n = {{ {declared} flake = false; }}; outputs = _: {{ }}; }}"#);
            let outcome = FlakeLocker::new(&flake, None).resolve(offline).unwrap();
            let mut lock = json(outcome.lock());
            assert_eq!(lock["nodes"]["n"]["locked"]["narHash"], hash);
            assert_eq!(
                lock["nodes"]["n"]["original"]
                    .get("narHash")
                    .and_then(Value::as_str),
                pin
            );
            jdix_nix_eval::locked_inputs::reconcile(&flake, outcome.lock()).unwrap();
            jdix_nix_eval::locked_inputs::resolve(outcome.lock()).unwrap();
            // Another digest is refused.
            lock["nodes"]["n"]["original"]["narHash"] = sri(b"other").into();
            assert!(jdix_nix_eval::locked_inputs::resolve(&lock.to_string()).is_err());
        }
        for kind in ["git", "tarball"] {
            let flake = format!(
                r#"{{ inputs.n = {{ type = "{kind}"; url = "{url}"; flake = false; }}; outputs = _: {{ }}; }}"#
            );
            let err = FlakeLocker::new(&flake, None).resolve(offline).unwrap_err();
            assert!(
                err.to_string().contains("the null device as input"),
                "{err}"
            );
        }
    }
    // Nix 2.36.0 refuses each of these, or keeps the parameter in the URL.
    let encoded = hash.replace('+', "%2B").replace('=', "%3D");
    for declared in [
        r#"type = "file"; url = "file+file:///dev/null";"#.to_owned(),
        r#"type = "file"; url = "file+file:/dev/null";"#.to_owned(),
        format!(r#"type = "file"; url = "file:///dev/null?narHash={encoded}";"#),
        format!(r#"url = "file:///dev/null"; narHash = "{hash}";"#),
        format!(r#"url = "file:///dev/null?narHash=x"; narHash = "{hash}";"#),
        format!(r#"url = "file:///dev/null?narHash=x&x=1"; narHash = "{hash}";"#),
        r#"url = "file:///dev/null"; dir = "x";"#.to_owned(),
    ] {
        let flake =
            format!(r#"{{ inputs.n = {{ {declared} flake = false; }}; outputs = _: {{ }}; }}"#);
        assert!(
            FlakeLocker::new(&flake, None).resolve(offline).is_err(),
            "{declared}"
        );
    }
    let pinned = r#"{ inputs.n = { type = "file"; url = "file:///dev/null"; narHash = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="; flake = false; }; outputs = _: { }; }"#;
    let err = FlakeLocker::new(pinned, None).resolve(offline).unwrap_err();
    assert!(err.to_string().contains("NAR hash mismatch"), "{err}");
}

#[test]
fn a_url_nar_hash_pins_a_tarball() {
    let mut fake = Fake::default();
    fake.bodies.insert(
        "https://example.com/a.tar.gz".into(),
        github_tarball(REV_A, &[("data", b"x\n")], TIME),
    );
    let hash = sri(&flat_nar(&[("data", b"x\n")]));
    let pinned = |hash: &str| {
        let encoded = hash.replace('+', "%2B").replace('=', "%3D");
        format!(
            r#"{{ inputs.t = {{ url = "https://example.com/a.tar.gz?narHash={encoded}"; flake = false; }}; outputs = _: {{ }}; }}"#
        )
    };
    let outcome = FlakeLocker::new(&pinned(&hash), None)
        .resolve(|request| fake.send(request))
        .unwrap();
    let lock: Value = serde_json::from_str(outcome.lock()).unwrap();
    assert_eq!(lock["nodes"]["t"]["locked"]["narHash"], hash);
    assert_eq!(lock["nodes"]["t"]["original"]["narHash"], hash);
    assert_eq!(
        lock["nodes"]["t"]["original"]["url"],
        "https://example.com/a.tar.gz"
    );
    let other = sri(b"other");
    let err = FlakeLocker::new(&pinned(&other), None)
        .resolve(|request| fake.send(request))
        .unwrap_err();
    assert!(matches!(err, BuildError::Invalid(_)), "{err}");
}

// `jdix lock` records what Nix 2.36.0 does, and evaluation reads that lock.
#[test]
fn the_parameters_of_a_download_are_recorded_and_evaluated() {
    use crate::FlakeSources;
    use crate::sources::fetch::{FetchedSources, cache::Disabled};
    let archive = github_tarball(REV_A, &[("data", b"x\n"), ("sub/data", b"y\n")], TIME);
    let tar = "https://example.com/a.tar.gz";
    let data = "https://example.com/data";
    let mut fake = Fake::default();
    fake.bodies.insert(data.into(), b"x\n".to_vec());
    fake.bodies.insert(tar.into(), archive.clone());
    // The hashes of the same inputs without a pin.
    let hash = |fake: &Fake, url: &str| {
        let flake =
            format!("{{ inputs.t = {{ url = \"{url}\"; flake = false; }}; outputs = _: {{ }}; }}");
        let lock = FlakeLocker::new(&flake, None)
            .resolve(|request| fake.send(request))
            .unwrap();
        json(lock.lock())["nodes"]["t"]["locked"]["narHash"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let (tree_hash, file_hash) = (hash(&fake, tar), hash(&fake, data));
    for (base, kind, hash) in [(tar, "tarball", tree_hash), (data, "file", file_hash)] {
        let encoded = hash.replace('+', "%2B").replace('=', "%3D");
        let bare = hash.trim_end_matches('=');
        let mut cases = vec![
            // The input, the URL in the lock and the other declared attributes.
            (
                format!("url = \"{base}?narHash={encoded}\";"),
                base.to_owned(),
                serde_json::json!({"narHash": hash}),
            ),
            (
                format!("url = \"{base}?narHash={bare}\";"),
                base.into(),
                serde_json::json!({"narHash": bare}),
            ),
            (
                format!("url = \"{kind}+{base}?%6EarHash={encoded}&\";"),
                base.into(),
                serde_json::json!({"narHash": hash}),
            ),
            (
                format!("url = \"{base}?rev={REV_A}&revCount=05&x=1\";"),
                format!("{base}?x=1"),
                serde_json::json!({"rev": REV_A, "revCount": 5}),
            ),
            (
                format!("url = \"{base}?lastModified=0\";"),
                base.into(),
                serde_json::json!({"lastModified": 0}),
            ),
            (
                format!("url = \"{base}?name=a&unpack=0&url=b&revCount=-1&lastModified=\";"),
                base.into(),
                serde_json::json!({}),
            ),
            (
                format!("url = \"{base}\"; narHash = \"{hash}\"; rev = \"{REV_A}\";"),
                base.into(),
                serde_json::json!({"narHash": hash, "rev": REV_A}),
            ),
            (
                format!(
                    "type = \"{kind}\"; url = \"{base}\"; narHash = \"{hash}\"; rev = \"{REV_A}\"; revCount = 3; lastModified = 9;"
                ),
                base.into(),
                serde_json::json!({"narHash": hash, "rev": REV_A, "revCount": 3, "lastModified": 9}),
            ),
            // Nix reads nothing in the URL beside a type.
            (
                format!("type = \"{kind}\"; url = \"{base}?narHash={encoded}\";"),
                format!("{base}?narHash={encoded}"),
                serde_json::json!({}),
            ),
            (
                format!(
                    "type = \"{kind}\"; url = \"{base}?narHash={encoded}\"; narHash = \"{bare}\";"
                ),
                format!("{base}?narHash={encoded}"),
                serde_json::json!({"narHash": bare}),
            ),
        ];
        if kind == "tarball" {
            cases.extend([
                (
                    format!("url = \"{base}?dir=sub\";"),
                    base.into(),
                    serde_json::json!({"dir": "sub"}),
                ),
                (
                    format!("url = \"{base}?x=1&dir=/sub\";"),
                    format!("{base}?x=1"),
                    serde_json::json!({"dir": "/sub"}),
                ),
                (
                    format!("type = \"tarball\"; url = \"{base}\"; dir = \"sub\";"),
                    base.into(),
                    serde_json::json!({"dir": "sub"}),
                ),
            ]);
        }
        for (input, url, attrs) in cases {
            let bytes = if kind == "tarball" {
                archive.clone()
            } else {
                b"x\n".to_vec()
            };
            let mut fake = Fake::default();
            fake.bodies.insert(url.clone(), bytes);
            let flake = format!(
                "{{ inputs.t = {{ {input} flake = false; }}; outputs = {{ self, t }}: {{ }}; }}"
            );
            let outcome = FlakeLocker::new(&flake, None)
                .resolve(|request| fake.send(request))
                .unwrap_or_else(|err| panic!("{input}: {err}"));
            let ignored = "input 't': like Nix, jdix ignores 'lastModified', 'name', \
                'revCount', 'unpack', 'url' in its URL";
            let warnings: &[&str] = match input.contains("name=a") {
                true => &[ignored],
                false => &[],
            };
            assert_eq!(outcome.warnings(), warnings, "{input}");
            let entry = &json(outcome.lock())["nodes"]["t"];
            let mut original = serde_json::json!({"type": kind, "url": url});
            for (key, value) in attrs.as_object().unwrap() {
                original[key] = value.clone();
            }
            assert_eq!(entry["original"], original, "{input}");
            let mut locked = original.clone();
            if kind == "tarball" && locked.get("lastModified").is_none() {
                locked["lastModified"] = TIME.into();
            }
            locked["narHash"] = hash.clone().into();
            assert_eq!(entry["locked"], locked, "{input}");
            // The entry is kept without a download.
            let kept = FlakeLocker::new(&flake, Some(outcome.lock()))
                .resolve(|request| Fake::default().send(request))
                .unwrap();
            assert_eq!(kept.lock(), outcome.lock());
            assert!(kept.warnings().is_empty());

            let digest: [u8; 32] = Sha256::digest(outcome.lock()).into();
            let fetched =
                FetchedSources::fetch_with(outcome.lock(), digest, &Disabled, |request| {
                    fake.send(request)
                })
                .unwrap_or_else(|err| panic!("{input}: {err}"));
            assert!(fetched.unavailable().is_empty(), "{input}");
            let archives = fetched.archives().unwrap();
            let archives = archives.iter().map(|(k, v)| (k.clone(), &**v)).collect();
            let root = [("flake.nix".to_owned(), flake.clone())].into();
            let root_digest = crate::LockedFlakeBundle::digest(&root).unwrap();
            FlakeSources::verify(outcome.lock(), digest, &archives)
                .unwrap()
                .check_declarations(&root, root_digest)
                .unwrap_or_else(|err| panic!("{input}: {err}"));
        }
        // Every pin is checked, whatever else the input has.
        let wrong = sri(b"other");
        let wrong_url = wrong.replace('+', "%2B").replace('=', "%3D");
        let pinned = format!("{base}?narHash={wrong_url}");
        for input in [
            format!("url = \"{pinned}\";"),
            format!("url = \"{pinned}&rev={REV_A}&name=x\";"),
            format!("type = \"{kind}\"; url = \"{pinned}\";"),
            format!("type = \"{kind}\"; url = \"{base}?%6earHash={wrong_url}\";"),
            format!("type = \"{kind}\"; url = \"{pinned}\"; narHash = \"{hash}\";"),
            format!(
                "type = \"{kind}\"; url = \"{base}?narHash={encoded}\"; narHash = \"{wrong}\";"
            ),
        ] {
            let bytes = if kind == "tarball" {
                archive.clone()
            } else {
                b"x\n".to_vec()
            };
            let flake =
                format!("{{ inputs.t = {{ {input} flake = false; }}; outputs = _: {{ }}; }}");
            let mut fake = Fake::default();
            for url in [
                base.to_owned(),
                pinned.clone(),
                format!("{base}?%6earHash={wrong_url}"),
                format!("{base}?narHash={encoded}"),
            ] {
                fake.bodies.insert(url, bytes.clone());
            }
            // Also if the lock has an entry for it.
            let original = declare::inputs(&flake, "", &PathBudget::new()).unwrap()["t"]
                .reference
                .clone()
                .unwrap();
            let old = serde_json::json!({"version": 7, "root": "root", "nodes": {
                "root": {"inputs": {"t": "t"}},
                "t": {"flake": false, "original": original,
                    "locked": {"type": kind, "url": original["url"], "narHash": hash}}}})
            .to_string();
            for old in [None, Some(&*old)] {
                let err = FlakeLocker::new(&flake, old)
                    .resolve(|request| fake.send(request))
                    .unwrap_err()
                    .to_string();
                assert!(err.contains("mismatch"), "{input}: {err}");
            }
        }
        let flake = format!(
            "{{ inputs.t = {{ url = \"{base}?rev={REV_A}\"; rev = \"{REV_B}\"; flake = false; }}; outputs = _: {{ }}; }}"
        );
        let err = FlakeLocker::new(&flake, None)
            .resolve(|request| Fake::default().send(request))
            .unwrap_err()
            .to_string();
        assert!(err.contains("'rev' differs"), "{err}");
    }
}

// The lock with one input, and whether evaluation reads it for the flake: an error
// if it refuses the flake, false if only this input is unavailable.
fn evaluates(fake: &Fake, flake: &str, lock: &str) -> Result<bool, String> {
    use crate::FlakeSources;
    use crate::sources::fetch::{FetchedSources, cache::Disabled};
    let digest: [u8; 32] = Sha256::digest(lock).into();
    let fetched =
        FetchedSources::fetch_available(lock, digest, &Disabled, |request| fake.send(request))
            .map_err(|err| err.to_string())?;
    if !fetched.unavailable().is_empty() {
        return Ok(false);
    }
    let archives = fetched.archives().unwrap();
    let archives = archives.iter().map(|(k, v)| (k.clone(), &**v)).collect();
    let root = [("flake.nix".to_owned(), flake.to_owned())].into();
    let root_digest = crate::LockedFlakeBundle::digest(&root).unwrap();
    FlakeSources::verify(lock, digest, &archives)
        .map_err(|err| err.to_string())?
        .check_declarations(&root, root_digest)
        .map_err(|err| err.to_string())?;
    Ok(true)
}

// Nix sorts a query and writes it in its own encoding. Evaluation reads its lock,
// and jdix writes the same one.
#[test]
fn a_query_is_locked_and_compared_as_nix_writes_it() {
    let archive = github_tarball(REV_A, &[("data", b"x\n")], TIME);
    for (kind, base, bytes) in [
        ("tarball", "https://example.com/a.tar.gz", archive.clone()),
        ("tarball", "tarball+https://example.com/a", archive),
        ("file", "https://example.com/data", b"x\n".to_vec()),
    ] {
        let address = base.trim_start_matches("tarball+");
        let one = |query: &str, attrs: &str| {
            format!(
                "{{ inputs.t = {{ {attrs} url = \"{base}{query}\"; flake = false; }}; outputs = {{ self, t }}: {{ }}; }}"
            )
        };
        for (query, sent, evaluated) in [
            ("?ref_type=heads&path=x", "?path=x&ref_type=heads", true),
            ("?sha=refs%2Fheads%2Fmain", "?sha=refs/heads/main", true),
            ("?a=1&a=2", "?a=1", true),
            ("?%61=1", "?a=1", true),
            ("?a=%2fx", "?a=/x", true),
            ("?b=1&a=1+2", "?a=1%2B2&b=1", true),
            // The evaluator reads no `%` in a value.
            ("?b=1&a=%25", "?a=%25&b=1", false),
        ] {
            let url = format!("{address}{sent}");
            let mut fake = Fake::default();
            fake.bodies.insert(url.clone(), bytes.clone());
            let flake = one(query, "");
            let new = FlakeLocker::new(&flake, None)
                .resolve(|request| fake.send(request))
                .unwrap_or_else(|err| panic!("{flake}: {err}"));
            let lock = json(new.lock());
            let entry = &lock["nodes"]["t"];
            assert_eq!(
                entry["original"],
                serde_json::json!({"type": kind, "url": url})
            );
            assert_eq!(entry["locked"]["url"], *url);
            assert_eq!(
                evaluates(&fake, &flake, new.lock()),
                Ok(evaluated),
                "{flake}"
            );
            let warnings = new.warnings().join("\n");
            assert_eq!(
                warnings,
                match query {
                    "?a=1&a=2" => "input 't': like Nix, jdix ignores a repeated 'a' in its URL",
                    _ => "",
                }
            );
            // Beside a type, Nix locks the URL as it is written. Evaluation reads it if
            // the values are plain, and a sorted one too.
            if !base.starts_with("tarball+") {
                let typed = one(query, &format!("type = \"{kind}\";"));
                let written = format!("{address}{query}");
                fake.bodies.insert(written.clone(), bytes.clone());
                let new = FlakeLocker::new(&typed, None)
                    .resolve(|request| fake.send(request))
                    .unwrap();
                let mut lock = json(new.lock());
                assert_eq!(lock["nodes"]["t"]["original"]["url"], written);
                assert_eq!(lock["nodes"]["t"]["locked"]["url"], written);
                let plain = kind == "tarball" && query.starts_with("?ref_type");
                assert_eq!(evaluates(&fake, &typed, new.lock()), Ok(plain), "{typed}");
                lock["nodes"]["t"]["locked"]["url"] = url.clone().into();
                let sorted = evaluates(&fake, &typed, &lock.to_string());
                assert_eq!(sorted, Ok(evaluated), "{typed}");
            }
            // A lock with the URL as it was declared is kept, not resolved again.
            let mut old = lock.clone();
            for part in ["original", "locked"] {
                old["nodes"]["t"][part]["url"] = format!("{address}{query}").into();
            }
            let old = FlakeLocker::new(&flake, Some(&old.to_string()))
                .resolve(|request| Fake::default().send(request))
                .unwrap();
            assert_eq!(
                json(old.lock())["nodes"]["t"]["locked"]["url"],
                format!("{address}{query}")
            );
            // Another value is another input.
            for other in ["?a=3", "", "?path=x", "?sha=refs%252Fheads%252Fmain"] {
                let changed = one(other, "");
                let kept = FlakeLocker::new(&changed, Some(new.lock()))
                    .resolve(|request| Fake::default().send(request));
                assert!(kept.is_err(), "{query} {other}");
                if evaluated {
                    assert!(
                        evaluates(&fake, &changed, new.lock()).is_err(),
                        "{query} {other}"
                    );
                }
            }
        }
        // Two pins of one name are never one.
        for (first, second) in [
            (
                format!("narHash={}", sri(b"a")),
                format!("narHash={}", sri(b"b")),
            ),
            (format!("rev={REV_A}"), format!("rev={REV_B}")),
        ] {
            let twice = one(&format!("?{first}&{second}"), "");
            let once = one(&format!("?{first}"), "");
            let original = declare::inputs(&once, "", &PathBudget::new()).unwrap()["t"]
                .reference
                .clone()
                .unwrap();
            let mut locked = original.clone();
            let mut fake = Fake::default();
            fake.bodies.insert(address.into(), bytes.clone());
            let hash = FlakeLocker::new(&one("", ""), None)
                .resolve(|request| fake.send(request))
                .unwrap();
            let hash = json(hash.lock())["nodes"]["t"]["locked"]["narHash"].clone();
            locked.insert("narHash".into(), hash);
            let lock = serde_json::json!({"version": 7, "root": "root", "nodes": {
                "root": {"inputs": {"t": "t"}},
                "t": {"flake": false, "original": original, "locked": locked}}})
            .to_string();
            assert!(evaluates(&fake, &twice, &lock).is_err(), "{twice}");
            assert!(
                FlakeLocker::new(&twice, None)
                    .resolve(|request| fake.send(request))
                    .is_err()
            );
        }
    }
}

// Locking and evaluation have to read a declaration in the same way. A lock that jdix
// writes never stops the evaluation of the flake that it was written for.
#[test]
fn evaluation_accepts_the_lock_of_any_parameters() {
    use crate::LocalFlake;
    use crate::sources::fetch::cache::Disabled;
    use jdix_nix_eval::verified::{Attribute, AttributeRequest};

    let file = b"x\n".to_vec();
    let files: [(&str, &[u8]); 2] = [("flake.nix", LEAF), ("sub/flake.nix", LEAF)];
    let archive = github_tarball(REV_A, &files, TIME);
    // The hashes of both, so that a pin can be right.
    let hash = |url: &str, bytes: &[u8]| {
        let mut fake = Fake::default();
        fake.bodies.insert(url.into(), bytes.to_vec());
        let flake =
            format!("{{ inputs.t = {{ url = \"{url}\"; flake = false; }}; outputs = _: {{ }}; }}");
        let new = FlakeLocker::new(&flake, None)
            .resolve(|request| fake.send(request))
            .unwrap();
        let lock = json(new.lock());
        let hash = lock["nodes"]["t"]["locked"]["narHash"].as_str();
        hash.unwrap().to_owned()
    };
    let sources = [
        ("tarball", "https://example.com/a.tar.gz", archive),
        ("file", "https://example.com/data", file),
    ]
    .map(|(kind, url, bytes)| (kind, url, hash(url, &bytes), bytes));
    let names = [
        "narHash",
        "rev",
        "revCount",
        "lastModified",
        "dir",
        "name",
        "unpack",
        "url",
        "a",
        "%72ev",
        "nar%48ash",
        "revC%6funt",
    ];
    let mut state = 0x2545_f491_4f6c_dd1d_u64;
    let mut below = |end: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        usize::try_from(state % end as u64).unwrap()
    };
    let (mut locked, mut repeated, mut refused) = (0, 0, 0);
    for _ in 0..3_000 {
        let (kind, base, hash, bytes) = &sources[below(2)];
        let encoded = hash
            .replace('+', "%2B")
            .replace('/', "%2f")
            .replace('=', "%3D");
        let values = [
            hash.as_str(),
            &encoded,
            hash,
            &encoded,
            "sha256-x",
            REV_A,
            REV_A,
            REV_B,
            "main",
            "",
            "0",
            "7",
            "7",
            "007",
            "+7",
            "-7",
            "9223372036854775807",
            "9223372036854775808",
            "99999999999999999999",
            "x",
            "%37",
            "%",
            "%+7",
            "%zz",
            "%ff",
            "a|b",
            "a b",
            "a+b",
            "sub",
            "a%26b",
            "a=b",
            "%00",
            "0000000000000000000000000000000000000000",
        ];
        let base = match below(3) {
            0 => {
                let paths = [
                    "a.tar%2Egz",
                    "a%2etar.gz",
                    "a%2Fb.tar.gz",
                    "a+b",
                    "a%7eb.tar.gz",
                    "a%25b",
                    "%2E%2E/a",
                    "a b",
                    "a%zz",
                    "a%2",
                    "a|b.tar.gz",
                    "x/%2e/a.tar.gz",
                    "a%5Cb",
                ];
                format!("https://example.com/{}", paths[below(paths.len())])
            }
            _ => (*base).to_owned(),
        };
        // Few names, so that most are repeated.
        let used = [names[below(names.len())], names[below(names.len())]];
        let query: Vec<_> = (0..1 + below(4))
            .map(|_| {
                let name = used[below(2)];
                // Mostly values that fit the name.
                let value = match (name, below(3)) {
                    ("narHash" | "nar%48ash", 1..) => values[below(4)],
                    ("rev" | "%72ev", 1..) => values[5 + below(4)],
                    ("revCount" | "revC%6funt" | "lastModified", 1..) => values[9 + below(12)],
                    _ => values[below(values.len())],
                };
                format!("{name}={value}")
            })
            .collect();
        let query = query.join("&");
        let attrs = match below(6) {
            0 => format!("type = \"{kind}\"; "),
            1 => format!("rev = \"{REV_A}\"; "),
            2 => "revCount = 7; ".to_owned(),
            _ => String::new(),
        };
        let is_flake = if below(4) == 0 { "" } else { "flake = false; " };
        let flake = format!(
            "{{ inputs.t = {{ {attrs}url = \"{base}?{query}\"; {is_flake}}}; \
             outputs = _: {{ v = 7; }}; }}"
        );
        // The server ignores the parameters.
        let send = |_: &Request<'_>| Ok::<_, io::Error>(io::Cursor::new(bytes.clone()));
        let Ok(new) = FlakeLocker::new(&flake, None).resolve(send) else {
            refused += 1;
            continue;
        };
        locked += 1;
        repeated += usize::from(new.warnings().join("").contains("a repeated"));
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("flake.nix"), &flake).unwrap();
        std::fs::write(dir.path().join("flake.lock"), new.lock()).unwrap();
        let root = LocalFlake::snapshot(dir.path(), |_| true).unwrap();
        let inputs = root
            .fetch_available(&Disabled, send)
            .unwrap_or_else(|err| panic!("{flake}: {err}\n{}", new.lock()));
        root.evaluate_attribute(
            &inputs,
            "x86_64-linux",
            AttributeRequest::new(Attribute::Fragment("v")),
            None,
        )
        .unwrap_or_else(|err| panic!("{flake}: {err}\n{}", new.lock()));
        // Nor is the lock written again.
        let again = FlakeLocker::new(&flake, Some(new.lock()))
            .resolve(offline)
            .unwrap_or_else(|err| panic!("{flake}: {err}\n{}", new.lock()));
        assert_eq!(again.lock(), new.lock(), "{flake}");
    }
    // The generator reaches each outcome often.
    assert!(
        locked > 500 && repeated > 200 && refused > 200,
        "{locked} {repeated} {refused}"
    );
}

// Nix 2.36.0 locks a tarball at the decoded URL. An older jdix locked a file at the
// escaped one. That input is unavailable, but the flake still evaluates.
#[test]
fn an_escaped_archive_name_is_locked_as_nix_does() {
    use crate::LocalFlake;
    use crate::sources::fetch::cache::Disabled;
    use jdix_nix_eval::verified::{Attribute, AttributeRequest};

    let url = "https://example.com/data.tar.gz";
    let mut fake = Fake::default();
    let archive = github_tarball(REV_A, &[("flake.nix", LEAF)], TIME);
    let other = "https://example.com/data%2Ftar.gz";
    for url in [url, other] {
        fake.bodies.insert(url.into(), archive.clone());
    }
    // The hash of the archive as a file.
    let flake =
        format!("{{ inputs.t = {{ url = \"file+{url}\"; flake = false; }}; outputs = _: {{ }}; }}");
    let file = FlakeLocker::new(&flake, None)
        .resolve(|request| fake.send(request))
        .unwrap();
    let file = json(file.lock())["nodes"]["t"]["locked"]["narHash"].clone();
    for escaped in ["data.tar%2Egz", "d%61ta%2etar.g%7a"] {
        for flag in ["", "flake = false;"] {
            let flake = format!(
                "{{ inputs.t = {{ url = \"https://example.com/{escaped}\"; {flag} }}; \
                 outputs = {{ self, t }}: {{ v = 7; }}; }}"
            );
            let new = FlakeLocker::new(&flake, None)
                .resolve(|request| fake.send(request))
                .unwrap();
            let lock = json(new.lock());
            assert_eq!(
                lock["nodes"]["t"]["original"],
                serde_json::json!({"type": "tarball", "url": url})
            );
            assert_eq!(evaluates(&fake, &flake, new.lock()), Ok(true), "{flake}");
            // Another type or another file is another input.
            let changed = |kind: &str, url: &str| {
                let mut lock = lock.clone();
                for part in ["original", "locked"] {
                    lock["nodes"]["t"][part]["type"] = kind.into();
                    lock["nodes"]["t"][part]["url"] = url.into();
                }
                if kind == "file" {
                    lock["nodes"]["t"]["locked"]["narHash"] = file.clone();
                    lock["nodes"]["t"]["locked"]
                        .as_object_mut()
                        .unwrap()
                        .remove("lastModified");
                }
                lock.to_string()
            };
            assert!(evaluates(&fake, &flake, &changed("tarball", other)).is_err());
            if !flag.is_empty() {
                assert!(evaluates(&fake, &flake, &changed("file", url)).is_err());
                let old = changed("file", &format!("https://example.com/{escaped}"));
                let dir = tempfile::tempdir().unwrap();
                std::fs::write(dir.path().join("flake.nix"), &flake).unwrap();
                std::fs::write(dir.path().join("flake.lock"), &old).unwrap();
                let root = LocalFlake::snapshot(dir.path(), |_| true).unwrap();
                let inputs = root
                    .fetch_available(&Disabled, |request| fake.send(request))
                    .unwrap();
                assert!(inputs.unavailable().contains_key("t"));
                let request = AttributeRequest::new(Attribute::Fragment("v"));
                root.evaluate_attribute(&inputs, "x86_64-linux", request, None)
                    .unwrap();
                let new = FlakeLocker::new(&flake, Some(&old))
                    .resolve(|request| fake.send(request))
                    .unwrap();
                assert_eq!(json(new.lock()), lock);
            }
        }
    }
    // Beside a type, Nix locks the URL as it is written.
    let typed = "https://example.com/data.tar%2Egz";
    fake.bodies.insert(typed.into(), archive);
    let flake = format!(
        "{{ inputs.t = {{ type = \"tarball\"; url = \"{typed}\"; }}; outputs = _: {{ }}; }}"
    );
    let new = FlakeLocker::new(&flake, None)
        .resolve(|request| fake.send(request))
        .unwrap();
    let lock = json(new.lock());
    assert_eq!(lock["nodes"]["t"]["original"]["url"], typed);
}

// The first of a repeated parameter counts, also if it is then ignored.
#[test]
fn the_first_of_a_repeated_parameter_counts() {
    let url = "https://example.com/a.tar.gz";
    let archive = github_tarball(REV_A, &[("data", b"x\n")], TIME);
    let lock = |query: &str| {
        let flake = format!(
            "{{ inputs.t = {{ url = \"{url}?{query}\"; flake = false; }}; outputs = _: {{ }}; }}"
        );
        FlakeLocker::new(&flake, None).resolve(|_| Ok(io::Cursor::new(archive.clone())))
    };
    for (query, name, value, warned) in [
        (
            "revCount=7&revCount=8",
            "revCount",
            Some(7),
            "a repeated 'revCount'",
        ),
        (
            "revCount=x&revCount=8",
            "revCount",
            None,
            "'revCount', a repeated 'revCount'",
        ),
        (
            "revCount=7&revCount=x",
            "revCount",
            Some(7),
            "a repeated 'revCount'",
        ),
        (
            "lastModified=&last%4dodified=8",
            "lastModified",
            None,
            "'lastModified', a repeated 'lastModified'",
        ),
    ] {
        let new = lock(query).unwrap();
        let original = &json(new.lock())["nodes"]["t"]["original"];
        assert_eq!(original.get(name).and_then(Value::as_i64), value, "{query}");
        let warnings = new.warnings().join("\n");
        assert!(
            warnings.contains(&format!("ignores {warned} in its URL")),
            "{warnings}"
        );
    }
    // A pin is never dropped for another one.
    for query in [
        format!("rev=main&rev={REV_A}"),
        format!("rev={REV_A}&rev=main"),
        format!("rev={REV_A}&%72ev={REV_B}"),
        format!("narHash=x&narHash={}", sri(b"a")),
    ] {
        let err = lock(&query).unwrap_err().to_string();
        assert!(
            err.contains("is repeated with another value"),
            "{query}: {err}"
        );
    }
}

// A server can name an immutable link with the commit of an archive. As in Nix, that
// has to be the declared commit, if there is one.
#[test]
fn a_declared_commit_must_be_the_one_of_the_server() {
    let url = "https://example.com/a.tar.gz";
    let mut fake = Fake::default();
    let archive = github_tarball(REV_A, &[("data", b"x\n")], TIME);
    fake.bodies.insert(url.into(), archive);
    let link = |query: &str| format!("<https://example.com/b.tar.gz{query}>; rel=\"immutable\"");
    let other = link(&format!("?rev={REV_B}"));
    let refused = [
        other.clone(),
        link(&format!("?revCount=1&%72ev={REV_B}")),
        link("?rev=main"),
        link("?rev=\u{1b}"),
        link("?revCount=1"),
        link(""),
        link("").replace("immutable", "Immutable"),
        // The last one counts.
        format!(
            "{}\n{}",
            link(&format!("?rev={REV_A}")),
            link(&format!("?rev={REV_B}"))
        ),
        format!("<x>; rel=\"next\"\n{}", link("")),
        // Nix does not read these, but the commit differs all the same.
        format!("<x>; rel=\"next\", {}", other),
        format!("{other}, <x>; rel=\"next\""),
        format!("<x>; title=\"a, <b>; c\"; rel=next ,{other}"),
        format!("{}, {other}", link(&format!("?rev={REV_A}"))),
        other.replace("; ", ";"),
        other.replace('"', ""),
        other.replace("; rel", "; type=\"x;y\"; rel"),
        other.replace("; rel", "; title=\"a\\\"b\"; rel"),
        other.replace("immutable", "next immutable"),
    ];
    let fine = [
        link(&format!("?rev={REV_A}&revCount=9&lastModified=9")),
        format!(
            "{}\n{}",
            link(&format!("?rev={REV_B}")),
            link(&format!("?rev={REV_A}"))
        ),
        format!("<x>; rel=\"next\", {}", link(&format!("?rev={REV_A}"))),
        format!("{other}, {}", link(&format!("?rev={REV_A}"))),
        format!("<x?rev={REV_B}>; rel=\"next\", {}", link("")),
        format!("<x?rev={REV_B}>; title=\"; rel=immutable\""),
        format!("<x?rev={REV_B}>; title=\"\\\"; rel=immutable\""),
        // Nix reads no link here, and jdix no other commit.
        link("").replace("immutable", "canonical"),
        link("").replace("; ", ";"),
        link("").replace('"', ""),
        "https://example.com/b.tar.gz; rel=\"immutable\"".to_owned(),
        String::new(),
    ];
    let cases = refused.iter().map(|link| (link, false));
    for (links, accepted) in cases.chain(fine.iter().map(|link| (link, true))) {
        fake.links = Some(links.clone());
        for input in [
            format!("url = \"{url}?rev={REV_A}\";"),
            format!("type = \"tarball\"; url = \"{url}\"; rev = \"{REV_A}\";"),
        ] {
            let flake =
                format!("{{ inputs.t = {{ {input} flake = false; }}; outputs = _: {{ }}; }}");
            let outcome = FlakeLocker::new(&flake, None).resolve(|request| fake.send(request));
            match outcome {
                Ok(_) => assert!(accepted, "{links}"),
                Err(err) => {
                    let err = err.to_string();
                    assert!(!accepted, "{links}: {err}");
                    assert!(err.contains("immutable link names"), "{err}");
                    assert!(err.contains(REV_A) && !err.contains('\u{1b}'), "{err}");
                }
            }
        }
        // Without a declared commit, there is nothing to compare. Nor does Nix
        // compare the count and the time.
        for query in ["", "?revCount=5", "?lastModified=5"] {
            let flake = format!(
                "{{ inputs.t = {{ url = \"{url}{query}\"; flake = false; }}; outputs = _: {{ }}; }}"
            );
            FlakeLocker::new(&flake, None)
                .resolve(|request| fake.send(request))
                .unwrap_or_else(|err| panic!("{links}: {err}"));
        }
    }
}

// Nix refuses every attribute beside such a URL. jdix accepts one that does not
// contradict the URL, when it locks and when it evaluates.
#[test]
fn an_attribute_must_agree_with_the_url_beside_it() {
    let base = "https://example.com/a.tar.gz";
    let mut fake = Fake::default();
    let digest = format!("sha256-{}", "A".repeat(42));
    let odd = ["A", "B"].map(|last| format!("{digest}{last}/flake.nix"));
    let files = [
        ("flake.nix", LEAF),
        ("sub/flake.nix", LEAF),
        ("other/flake.nix", LEAF),
        (&*odd[0], LEAF),
        (&*odd[1], LEAF),
    ];
    fake.bodies
        .insert(base.into(), github_tarball(REV_A, &files, TIME));
    let flake = |query: &str, attrs: &str| {
        format!(
            "{{ inputs.t = {{ url = \"{base}{query}\"; {attrs} }}; outputs = {{ self, t }}: {{ }}; }}"
        )
    };
    for (query, attrs, fine) in [
        ("?dir=sub", "dir = \"sub\";", true),
        ("?dir=sub", "dir = \"\";", false),
        ("?dir=", "dir = \"sub\";", false),
        ("?dir=", "dir = \"\";", true),
        ("?dir=sub", "dir = \"other\";", false),
        ("", "dir = \"sub\";", true),
        ("", "dir = \"\";", true),
        ("?revCount=5", "revCount = 5;", true),
        ("?revCount=5", "revCount = 6;", false),
        ("?lastModified=5", "lastModified = 6;", false),
        // Only a hash has several spellings.
        (
            &*format!("?dir={digest}A"),
            &*format!("dir = \"{digest}B\";"),
            false,
        ),
    ] {
        let declared = flake(query, attrs);
        let result = FlakeLocker::new(&declared, None).resolve(|request| fake.send(request));
        assert_eq!(result.is_ok(), fine, "{declared}");
        if let Err(err) = &result {
            assert!(
                err.to_string().contains("differs from the one in 'url'"),
                "{err}"
            );
        }
        // Also with a lock for either of the two.
        let [url, beside] = [flake(query, ""), flake("", attrs)].map(|flake| {
            let outcome = FlakeLocker::new(&flake, None).resolve(|request| fake.send(request));
            let outcome = outcome.map(|outcome| outcome.lock().to_owned());
            outcome.unwrap_or_else(|err| panic!("{flake}: {err}"))
        });
        assert_eq!(
            evaluates(&fake, &declared, &beside).is_ok(),
            fine,
            "{declared}"
        );
        if !fine {
            assert!(evaluates(&fake, &declared, &url).is_err(), "{declared}");
        }
    }
}

// Evaluation reads at most 512 nodes and 4096 inputs, so no larger lock is written.
#[test]
fn a_lock_with_too_many_nodes_or_inputs_is_not_written() {
    use jdix_nix_eval::locked_inputs::resolve;
    let mut fake = Fake::default();
    fake.bodies
        .insert("https://example.com/data".into(), b"x\n".to_vec());
    let lock = |inputs: usize, follows: usize, old: Option<&str>| {
        let inputs: String = (0..inputs)
            .map(|i| format!("i{i} = {{ url = \"https://example.com/data\"; flake = false; }};\n"))
            .chain((0..follows).map(|i| format!("f{i}.follows = \"i0\";\n")))
            .collect();
        let flake = format!("{{ inputs = {{ {inputs} }}; outputs = _: {{ }}; }}");
        FlakeLocker::new(&flake, old).resolve(|request| fake.send(request))
    };
    // The flake itself is a node too.
    for (fine, over, expected) in [
        (
            (511, 0),
            (512, 0),
            "has 513 nodes, but jdix evaluates at most 512",
        ),
        (
            (1, 4095),
            (1, 4096),
            "has 4097 inputs, but jdix evaluates at most 4096",
        ),
    ] {
        let fine = lock(fine.0, fine.1, None).unwrap();
        resolve(fine.lock()).unwrap();
        // Also if evaluation refuses the lock for another reason before it counts.
        let mut unknown = json(fine.lock());
        unknown["nodes"]["i0"]["future"] = true.into();
        let unknown = unknown.to_string();
        assert!(resolve(&unknown).is_err());
        for old in [None, Some(fine.lock()), Some(&*unknown)] {
            let err = lock(over.0, over.1, old).unwrap_err().to_string();
            assert!(err.contains(expected), "{err}");
        }
    }
}

// The warning is about the URL of the input that it names.
#[test]
fn a_warning_names_the_ignored_parameters_of_its_input() {
    let mut fake = Fake::default();
    let url = "https://example.com/data";
    fake.bodies.insert(url.into(), b"x\n".to_vec());
    fake.github(
        "o",
        "dep",
        REV_A,
        &[(
            "flake.nix",
            b"{ inputs.n = { url = \"https://example.com/data?name=x\"; flake = false; }; outputs = _: { }; }",
        )],
    );
    let flake = format!(
        "{{ inputs = {{
            a = {{ url = \"{url}\"; flake = false; }};
            b = {{ url = \"{url}?name=x\"; flake = false; }};
            c = {{ url = \"{url}?unpack=1\"; flake = false; }};
            dep.url = \"github:o/dep/{REV_A}\";
            dep.inputs.n.url = \"{url}?revCount=x\";
            dep2.url = \"github:o/dep/{REV_A}\";
            dep2.inputs.n.url = \"{url}\";
            dep3.url = \"github:o/dep/{REV_A}\";
        }}; outputs = _: {{ }}; }}"
    );
    let outcome = FlakeLocker::new(&flake, None)
        .resolve(|request| fake.send(request))
        .unwrap();
    assert_eq!(
        outcome.warnings(),
        [
            ("b", "name"),
            ("c", "unpack"),
            ("dep/n", "revCount"),
            ("dep3/n", "name")
        ]
        .map(|(input, name)| format!(
            "input '{input}': like Nix, jdix ignores '{name}' in its URL"
        ))
    );
}

// An input that a flake may never use must not stop its lock.
#[test]
fn a_download_with_unread_parameters_is_locked_with_a_warning() {
    let archive = github_tarball(REV_A, &[("data", b"x\n")], TIME);
    let lock = |fake: &mut Fake, input: &str, old: Option<&str>| {
        let flake = format!("{{ inputs.t = {{ {input} flake = false; }}; outputs = _: {{ }}; }}");
        FlakeLocker::new(&flake, old).resolve(|request| fake.send(request))
    };
    // Nix refuses these, except for a revision in capitals and one of zeros.
    let (capitals, zero) = (REV_A.to_uppercase(), "0".repeat(40));
    for (name, value) in [
        ("rev", "1"),
        ("rev", ""),
        ("rev", "main"),
        ("rev", &capitals),
        ("rev", &zero),
        ("revCount", "99999999999999999999"),
        ("lastModified", "9223372036854775808"),
    ] {
        for file in ["a.tar.gz", "data.json"] {
            let url = format!("https://example.com/{file}?b=2&{name}={value}");
            let mut fake = Fake::default();
            fake.bodies.insert(url.clone(), archive.clone());
            let input = format!("url = \"{url}\";");
            let outcome = lock(&mut fake, &input, None).unwrap();
            let entry: Value = serde_json::from_str(outcome.lock()).unwrap();
            assert_eq!(entry["nodes"]["t"]["locked"]["url"], url);
            assert_eq!(entry["nodes"]["t"]["original"]["url"], url);
            let [warning] = outcome.warnings() else {
                panic!("{:?}", outcome.warnings());
            };
            assert!(warning.starts_with(&format!("input 't': jdix sends '{name}'")));
            // A kept entry needs no download and no second warning.
            let again = lock(&mut Fake::default(), &input, Some(outcome.lock())).unwrap();
            assert!(!again.should_write() && again.warnings().is_empty());
            // A pin is checked all the same.
            let pinned = format!("url = \"{url}&narHash={}\";", sri(b"other"));
            let err = lock(&mut fake, &pinned, None).unwrap_err().to_string();
            assert!(err.contains("mismatch"), "{err}");
            // The user can correct a reference on the command line.
            assert!(fetch_flake(&url, |request| fake.send(request)).is_err());
        }
    }
}

// As in Nix, `dir` belongs to jdix in a reference, and to the server beside a
// `type`.
#[test]
fn the_directory_of_a_download_depends_on_the_type() {
    let archive = github_tarball(REV_A, &[("data", b"x\n")], TIME);
    for (kind, file) in [("tarball", "a.tar.gz"), ("file", "data.json")] {
        let base = format!("https://example.com/{file}");
        let url = format!("{base}?dir=sub");
        for (input, sent, dir) in [
            (format!("url = \"{url}\";"), &base, Some("sub")),
            (format!("type = \"{kind}\"; url = \"{url}\";"), &url, None),
        ] {
            let mut fake = Fake::default();
            fake.bodies.insert(sent.clone(), archive.clone());
            let flake =
                format!("{{ inputs.t = {{ {input} flake = false; }}; outputs = _: {{ }}; }}");
            let outcome = FlakeLocker::new(&flake, None)
                .resolve(|request| fake.send(request))
                .unwrap();
            let lock: Value = serde_json::from_str(outcome.lock()).unwrap();
            for entry in ["locked", "original"] {
                let entry = &lock["nodes"]["t"][entry];
                assert_eq!(entry["url"], *sent);
                assert_eq!(entry["type"], kind);
                assert_eq!(entry.get("dir").and_then(Value::as_str), dir);
            }
            assert!(outcome.warnings().is_empty());
        }
    }
}

// An edited entry does not keep a source that its own pin excludes.
#[test]
fn an_entry_that_differs_from_its_pin_is_resolved_again() {
    let url = "https://example.com/a.tar.gz";
    let mut fake = Fake::default();
    let archive = github_tarball(REV_A, &[("data", b"x\n")], TIME);
    fake.bodies.insert(url.into(), archive);
    let hash = sri(&flat_nar(&[("data", b"x\n")]));
    let flake = format!(
        "{{ inputs.t = {{ type = \"tarball\"; url = \"{url}\"; narHash = \"{hash}\"; flake = false; }}; outputs = _: {{ }}; }}"
    );
    let first = FlakeLocker::new(&flake, None)
        .resolve(|request| fake.send(request))
        .unwrap();
    let mut edited: Value = serde_json::from_str(first.lock()).unwrap();
    edited["nodes"]["t"]["locked"]["narHash"] = sri(b"other").into();
    let edited = edited.to_string();
    let second = FlakeLocker::new(&flake, Some(&edited))
        .resolve(|request| fake.send(request))
        .unwrap();
    assert_eq!(second.lock(), first.lock());
}

// Nix records a pin as it is written, and the hash in its own form.
#[test]
fn a_pin_is_compared_by_its_digest() {
    let url = "https://example.com/a.tar.gz";
    let mut fake = Fake::default();
    let archive = github_tarball(REV_A, &[("data", b"x\n")], TIME);
    fake.bodies.insert(url.into(), archive);
    let hash = sri(&flat_nar(&[("data", b"x\n")]));
    let bare = hash.trim_end_matches('=');
    let input = |query: &str, attrs: &str| {
        format!(
            "{{ inputs.t = {{ url = \"{url}{query}\"; {attrs} flake = false; }}; outputs = _: {{ }}; }}"
        )
    };
    let pinned = |pin: &str| input("", &format!("type = \"tarball\"; narHash = \"{pin}\";"));
    for pin in [bare.to_owned(), format!("{hash}=")] {
        let new = FlakeLocker::new(&pinned(&pin), None)
            .resolve(|request| fake.send(request))
            .unwrap();
        let lock: Value = serde_json::from_str(new.lock()).unwrap();
        assert_eq!(lock["nodes"]["t"]["original"]["narHash"], pin);
        assert_eq!(lock["nodes"]["t"]["locked"]["narHash"], hash);
        // The entry is kept, so nothing is downloaded.
        let kept = FlakeLocker::new(&pinned(&pin), Some(new.lock()))
            .resolve(|request| Fake::default().send(request))
            .unwrap();
        assert_eq!(kept.lock(), new.lock());
    }
    let first = FlakeLocker::new(&pinned(bare), None)
        .resolve(|request| fake.send(request))
        .unwrap();
    let wrong = sri(b"other");
    for pin in [wrong.trim_end_matches('='), "sha256-xx", "", &hash[7..]] {
        // Also if an old entry has this pin.
        let mut old: Value = serde_json::from_str(first.lock()).unwrap();
        old["nodes"]["t"]["original"]["narHash"] = pin.into();
        for locked in [&hash, pin] {
            old["nodes"]["t"]["locked"]["narHash"] = locked.into();
            // A wrong but valid entry that agrees with its pin is kept, and
            // evaluation checks it.
            if locked == pin && pin == wrong.trim_end_matches('=') {
                continue;
            }
            for old in [None, Some(old.to_string())] {
                let err = FlakeLocker::new(&pinned(pin), old.as_deref())
                    .resolve(|request| fake.send(request))
                    .unwrap_err();
                assert!(err.to_string().contains("mismatch"), "{pin}: {err}");
            }
        }
    }
    // Two pins of one input have to agree in the same way.
    let query = format!("?narHash={}", hash.replace('+', "%2B"));
    for (pin, fine) in [(bare, true), (&wrong, false), ("sha256-xx", false)] {
        let flake = input(&query, &format!("narHash = \"{pin}\";"));
        let outcome = FlakeLocker::new(&flake, None).resolve(|request| fake.send(request));
        assert_eq!(outcome.is_ok(), fine, "{pin}");
    }
}

// Nix leaves an empty directory out of the lock.
#[test]
fn an_empty_directory_is_not_recorded() {
    use crate::FlakeSources;
    use crate::sources::fetch::{FetchedSources, cache::Disabled};
    let archive = github_tarball(REV_A, &[("data", b"x\n")], TIME);
    let mut fake = Fake::default();
    fake.bodies
        .insert("https://example.com/a.tar.gz".into(), archive);
    fake.bodies
        .insert("https://example.com/data".into(), b"x\n".to_vec());
    fake.bodies
        .insert("https://example.com/data?x=1".into(), b"x\n".to_vec());
    for input in [
        "url = \"https://example.com/a.tar.gz?dir=\";",
        "url = \"https://example.com/data?dir=\";",
        "url = \"https://example.com/data?x=1&dir=\";",
        "url = \"https://example.com/data?dir=&x=1\";",
        "url = \"https://example.com/data?x=1&%64ir=&\";",
        "url = \"https://example.com/data?&\";",
        "url = \"file+https://example.com/data?dir=\";",
        "url = \"file+https://example.com/data?dir=&x=1\";",
        "url = \"https://example.com/a.tar.gz?&dir=\";",
        "type = \"tarball\"; url = \"https://example.com/a.tar.gz\"; dir = \"\";",
    ] {
        let flake = format!(
            "{{ inputs.t = {{ {input} flake = false; }}; outputs = {{ self, t }}: {{ }}; }}"
        );
        let outcome = FlakeLocker::new(&flake, None)
            .resolve(|request| fake.send(request))
            .unwrap();
        assert!(!outcome.lock().contains("\"dir\""), "{}", outcome.lock());
        assert!(!outcome.lock().contains("?dir"), "{}", outcome.lock());
        // The lock is read again, and nothing is downloaded.
        let kept = FlakeLocker::new(&flake, Some(outcome.lock()))
            .resolve(|request| Fake::default().send(request))
            .unwrap();
        assert_eq!(kept.lock(), outcome.lock());
        // The evaluator reads such a declaration only without a type.
        if input.starts_with("type") {
            continue;
        }
        let digest: [u8; 32] = Sha256::digest(outcome.lock()).into();
        let fetched = FetchedSources::fetch_with(outcome.lock(), digest, &Disabled, |request| {
            fake.send(request)
        })
        .unwrap();
        let archives = fetched.archives().unwrap();
        let archives = archives.iter().map(|(k, v)| (k.clone(), &**v)).collect();
        let check = |flake: &str| {
            let root = [("flake.nix".to_owned(), flake.to_owned())].into();
            let root_digest = crate::LockedFlakeBundle::digest(&root).unwrap();
            FlakeSources::verify(outcome.lock(), digest, &archives)
                .unwrap()
                .check_declarations(&root, root_digest)
        };
        check(&flake).unwrap();
        // Anything else in the query is another input.
        for other in ["?dir=sub&", "?y=&", "?x=2&"] {
            let changed = flake.replacen('?', other, 1);
            assert!(check(&changed).is_err(), "{changed}");
        }
        // Nix reads only the first one of two.
        if flake.contains("dir=") || flake.contains("%64ir=") {
            for other in ["?dir=&", "?%64ir=&", "?dir&"] {
                let changed = flake.replacen('?', other, 1);
                check(&changed).unwrap_or_else(|err| panic!("{changed}: {err}"));
            }
        }
    }
}

// Beside a type, the URL is recorded as it is.
#[test]
fn a_typed_input_keeps_its_url() {
    let mut fake = Fake::default();
    for query in ["?", "?x=1&", "?dir=", "?a=1&&dir=sub"] {
        let url = format!("https://example.com/data{query}");
        fake.bodies.insert(url.clone(), b"x\n".to_vec());
        let flake = format!(
            r#"{{ inputs.t = {{ type = "file"; url = "{url}"; flake = false; }}; outputs = _: {{ }}; }}"#
        );
        let lock = FlakeLocker::new(&flake, None).resolve(|request| fake.send(request));
        let lock = json(lock.unwrap().lock());
        for part in ["original", "locked"] {
            assert_eq!(lock["nodes"]["t"][part]["url"], url);
            assert!(lock["nodes"]["t"][part].get("dir").is_none());
        }
    }
}

// The lock keeps the time that a declaration gives, so it has to be one.
#[test]
fn the_time_of_a_directory_is_an_integer() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("flake.nix"), "{ outputs = _: { }; }").unwrap();
    let path = dir.path().canonicalize().unwrap();
    let path = path.display();
    for (time, fine) in [
        ("5", true),
        ("\"5\"", false),
        ("true", false),
        ("(-5)", false),
    ] {
        for input in [
            format!("type = \"path\"; path = \"{path}\"; lastModified = {time};"),
            format!("url = \"path:{path}\"; lastModified = {time};"),
        ] {
            let flake = format!("{{ inputs.t = {{ {input} }}; outputs = _: {{ }}; }}");
            let result = FlakeLocker::new(&flake, None)
                .resolve(|_| -> io::Result<io::Empty> { unreachable!() });
            match result {
                Ok(outcome) => {
                    assert!(fine, "{input}");
                    let time = &json(outcome.lock())["nodes"]["t"]["locked"]["lastModified"];
                    assert_eq!(time, 5, "{input}");
                }
                Err(err) => {
                    assert!(!fine, "{input}: {err}");
                    assert!(err.to_string().contains("'lastModified' must be"), "{err}");
                }
            }
        }
    }
}

// Every spelling of a directory that can be locked can also be opened.
#[test]
fn a_flake_is_opened_in_every_spelling_of_its_directory() {
    let files = [("flake.nix", LEAF), ("sub/flake.nix", LEAF)];
    let archive = github_tarball(REV_A, &files, TIME);
    let mut fake = Fake::default();
    let url = "https://example.com/a.tar.gz";
    fake.bodies.insert(url.into(), archive);
    for (dir, found) in [
        ("sub", "sub"),
        ("./sub", "sub"),
        ("/sub/./", "sub"),
        (".", ""),
    ] {
        let reference = format!("{url}?dir={dir}");
        let fetched = fetch_flake(&reference, |request| fake.send(request)).unwrap();
        assert_eq!(fetched.flake.flake_dir(), found, "{dir}");
        assert_eq!(fetched.locked["dir"], dir);
    }
    for dir in ["../sub", "sub/../sub", "missing"] {
        let reference = format!("{url}?dir={dir}");
        assert!(fetch_flake(&reference, |request| fake.send(request)).is_err());
    }
}

#[test]
fn messages_show_control_characters_as_escapes() {
    for reference in [
        "github:o/r?%1b%5b31mX=1",
        "https://example.com/a\u{1b}?name=1",
        "path:/p?\u{202e}=1",
    ] {
        let err = fetch_flake(reference, |_| -> io::Result<io::Empty> { unreachable!() })
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("\\u{"), "{err}");
        assert!(!err.contains(['\u{1b}', '\u{202e}']), "{err:?}");
    }
}

#[test]
fn a_local_git_input_compares_staged_gitlinks_and_counts_history_only_when_needed() {
    use gix::objs::tree::{Entry, EntryKind};
    let repo = GitRepo::new();
    let path = repo.path();
    let git = gix::open_opts(&path, gix::open::Options::isolated()).unwrap();
    let blob = git.write_blob(LEAF).unwrap().detach();
    std::fs::write(path.join("flake.nix"), LEAF).unwrap();
    std::fs::create_dir(path.join("sub")).unwrap();
    let tree_with = |link: &str| {
        let mut entries = vec![
            Entry {
                mode: EntryKind::Blob.into(),
                filename: "flake.nix".into(),
                oid: blob,
            },
            Entry {
                mode: EntryKind::Commit.into(),
                filename: "sub".into(),
                oid: gix::ObjectId::from_hex(link.as_bytes()).unwrap(),
            },
        ];
        entries.sort();
        git.write_object(gix::objs::Tree { entries })
            .unwrap()
            .detach()
    };
    let stage = |tree: &gix::ObjectId| {
        git.index_from_tree(tree)
            .unwrap()
            .write(Default::default(), Default::default())
            .unwrap();
    };
    let tree = tree_with(REV_A);
    let signature = gix::actor::SignatureRef {
        name: "T".into(),
        email: "t@example.com".into(),
        time: "1797707685 +0000",
    };
    // The parent is not in the repository, as after a partial copy.
    let commit = gix::objs::Commit {
        tree,
        parents: [gix::ObjectId::from_hex(REV_B.as_bytes()).unwrap()]
            .into_iter()
            .collect(),
        author: signature.to_owned().unwrap(),
        committer: signature.to_owned().unwrap(),
        encoding: None,
        message: "commit".into(),
        extra_headers: Vec::new(),
    };
    let id = git.write_object(&commit).unwrap().detach();
    std::fs::write(path.join(".git").join(repo.head_ref()), format!("{id}\n")).unwrap();
    stage(&tree);
    let url = format!("git+file://{}", path.display());
    let flake = |query: &str| {
        format!(
            r#"{{ inputs.dep = {{ url = "{url}{query}"; flake = false; }}; outputs = _: {{ }}; }}"#
        )
    };

    // revCount needs the whole history; a shallow input does not.
    let err = FlakeLocker::new(&flake(""), None)
        .resolve(offline)
        .unwrap_err();
    assert!(
        err.to_string().contains("reading the Git repository"),
        "{err}"
    );
    let shallow = flake("?shallow=1");
    let outcome = FlakeLocker::new(&shallow, None).resolve(offline).unwrap();
    let lock: Value = serde_json::from_str(outcome.lock()).unwrap();
    assert_eq!(lock["nodes"]["dep"]["locked"].get("revCount"), None);
    assert_eq!(lock["nodes"]["dep"]["locked"]["shallow"], true);

    // A staged submodule commit makes the tree dirty.
    stage(&tree_with(REV_C));
    let err = FlakeLocker::new(&shallow, None)
        .resolve(offline)
        .unwrap_err();
    assert!(err.to_string().contains("dirty"), "{err}");
    stage(&tree);

    // So do a changed file of the same size and a file that grew.
    let mut changed = LEAF.to_vec();
    changed[0] = b'#';
    for contents in [changed, [LEAF, b"# more\n"].concat()] {
        std::fs::write(path.join("flake.nix"), contents).unwrap();
        let err = FlakeLocker::new(&shallow, None)
            .resolve(offline)
            .unwrap_err();
        assert!(err.to_string().contains("dirty"), "{err}");
    }
    std::fs::write(path.join("flake.nix"), LEAF).unwrap();
    FlakeLocker::new(&shallow, None).resolve(offline).unwrap();
}

// Recorded from Nix 2.36.1 with synthetic path flakes: after the root drops
// `inputs.dep.inputs.child.url`, a plain `nix flake lock` keeps `dep/child`
// at the override's pin. Only an update of `dep` reads its declaration again.
#[test]
fn removing_a_nested_override_keeps_its_pin_until_update() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let flake_dir = |name: &str, text: String| {
        let path = base.join(name);
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("flake.nix"), text).unwrap();
        path.display().to_string()
    };
    let child = flake_dir("child", r#"{ outputs = _: { value = "child"; }; }"#.into());
    let child2 = flake_dir(
        "child2",
        r#"{ outputs = _: { value = "child2"; }; }"#.into(),
    );
    let dep = flake_dir(
        "dep",
        format!(r#"{{ inputs.child.url = "path:{child}"; outputs = _: {{ }}; }}"#),
    );
    let plain = format!(r#"{{ inputs.dep.url = "path:{dep}"; outputs = _: {{ }}; }}"#);
    let overridden = format!(
        r#"{{ inputs.dep.url = "path:{dep}"; inputs.dep.inputs.child.url = "path:{child2}"; outputs = _: {{ }}; }}"#
    );
    let child_path = |lock: &str| {
        let lock: Value = serde_json::from_str(lock).unwrap();
        let nodes = &lock["nodes"];
        let dep = nodes["root"]["inputs"]["dep"].as_str().unwrap();
        let child = nodes[dep]["inputs"]["child"].as_str().unwrap();
        assert_eq!(
            nodes[child]["original"]["path"],
            nodes[child]["locked"]["path"]
        );
        nodes[child]["original"]["path"]
            .as_str()
            .unwrap()
            .to_owned()
    };

    let with = FlakeLocker::new(&overridden, None)
        .resolve(offline)
        .unwrap();
    assert_eq!(child_path(with.lock()), child2);
    // The override is gone, but the reused dep keeps the overridden child.
    let without = FlakeLocker::new(&plain, Some(with.lock()))
        .resolve(offline)
        .unwrap();
    assert!(!without.should_write());
    assert_eq!(child_path(without.lock()), child2);
    // Updating dep reads its declaration again.
    let updated = FlakeLocker::new(&plain, Some(without.lock()))
        .update_inputs(["dep"])
        .resolve(offline)
        .unwrap();
    assert_eq!(child_path(updated.lock()), child);
}

// Recorded from Nix 2.36.0 with a Git repository that moved on after it was
// locked. An entry that repeats the directory in its URL keeps its revision and
// its spelling on `nix flake lock`, also when another input is overridden.
#[test]
fn keeps_a_git_pin_whose_url_repeats_the_directory() {
    let repo = GitRepo::new();
    let old = repo.commit(&[("sub/flake.nix", b"{ outputs = _: { }; }")], 1);
    let other = tempfile::tempdir().unwrap();
    let other_path = other.path().canonicalize().unwrap();
    std::fs::write(other_path.join("flake.nix"), "{ outputs = _: { }; }").unwrap();
    let url = format!("file://{}", repo.path().display());
    let flake = |dir: &str| {
        format!(
            r#"{{ inputs.d.url = "git+{url}?dir={dir}"; inputs.o.url = "path:{}"; outputs = _: {{ }}; }}"#,
            other_path.display()
        )
    };
    let locked = FlakeLocker::new(&flake("sub"), None)
        .resolve(offline)
        .unwrap();
    let new = repo.commit(
        &[
            ("sub/flake.nix", b"{ outputs = _: { v = 1; }; }"),
            ("top/flake.nix", b"{ outputs = _: { }; }"),
        ],
        2,
    );
    let legacy = |records: &[&str], named: &str| {
        let mut lock: Value = serde_json::from_str(locked.lock()).unwrap();
        for record in records {
            lock["nodes"]["d"][*record]["url"] = format!("{url}?dir={named}").into();
        }
        lock
    };
    let rev = |lock: &str| json(lock)["nodes"]["d"]["locked"]["rev"].clone();
    let again = tempfile::tempdir().unwrap();
    let again = again.path().canonicalize().unwrap();
    std::fs::write(again.join("flake.nix"), "{ outputs = _: { }; }").unwrap();

    for records in [&["original", "locked"][..], &["original"], &["locked"]] {
        let lock = legacy(records, "sub");
        let text = lock.to_string();
        let kept = FlakeLocker::new(&flake("sub"), Some(&text))
            .resolve(offline)
            .unwrap();
        assert_eq!(json(kept.lock()), lock, "{records:?}");

        let changed = FlakeLocker::new(&flake("sub"), Some(&text))
            .override_input("o", &format!("path:{}", again.display()))
            .resolve(offline)
            .unwrap();
        assert_eq!(json(changed.lock())["nodes"]["d"], lock["nodes"]["d"]);
        assert_ne!(json(changed.lock())["nodes"]["o"], lock["nodes"]["o"]);

        let updated = FlakeLocker::new(&flake("sub"), Some(&text))
            .update_inputs(["d"])
            .resolve(offline)
            .unwrap();
        assert_eq!(rev(updated.lock()), *new, "{records:?}");
        assert!(!updated.lock().contains("?dir="));
    }

    // A changed declaration, or a URL that names another directory, is not
    // the recorded declaration, so the input is resolved again.
    let text = legacy(&["original"], "sub").to_string();
    let moved = FlakeLocker::new(&flake("top"), Some(&text))
        .resolve(offline)
        .unwrap();
    assert_eq!(rev(moved.lock()), *new);
    let text = legacy(&["original"], "top").to_string();
    let other = FlakeLocker::new(&flake("sub"), Some(&text))
        .resolve(offline)
        .unwrap();
    assert_eq!(rev(other.lock()), *new);
    assert_ne!(old, new);
}

// Either record, both or neither can repeat the directory. Each entry that the
// locker keeps must also pass the declaration check and evaluate.
#[test]
fn evaluates_every_kept_spelling_of_a_git_directory() {
    use crate::sources::fetch::{FetchedSources, cache::Disabled};
    use crate::{FlakeSources, LocalFlake, LockedFlakeBundle};
    use jdix_nix_eval::verified::{Attribute, AttributeRequest};
    let repo = GitRepo::new();
    let rev = repo.commit(
        &[("sub/flake.nix", b"{ outputs = { self }: { v = 7; }; }")],
        1,
    );
    let url = format!("file://{}", repo.path().display());
    for options in ["dir=sub".to_owned(), format!("rev={rev}&dir=sub")] {
        let flake = format!(
            r#"{{ inputs.d.url = "git+{url}?{options}"; outputs = {{ self, d }}: {{ v = d.v; }}; }}"#
        );
        let locked = FlakeLocker::new(&flake, None).resolve(offline).unwrap();
        for records in [&[][..], &["original"], &["locked"], &["original", "locked"]] {
            let mut lock = json(locked.lock());
            for record in records {
                lock["nodes"]["d"][*record]["url"] = format!("{url}?dir=sub").into();
            }
            let kept = FlakeLocker::new(&flake, Some(&lock.to_string()))
                .resolve(offline)
                .unwrap();
            assert_eq!(json(kept.lock()), lock, "{records:?}");

            let text = kept.lock();
            let digest: [u8; 32] = Sha256::digest(text).into();
            let fetched = FetchedSources::fetch_with(text, digest, &Disabled, offline).unwrap();
            let archives = fetched.archives().unwrap();
            let archives = archives.iter().map(|(k, v)| (k.clone(), &**v)).collect();
            let root = [("flake.nix".to_owned(), flake.clone())].into();
            FlakeSources::verify(text, digest, &archives)
                .unwrap()
                .check_declarations(&root, LockedFlakeBundle::digest(&root).unwrap())
                .unwrap_or_else(|err| panic!("{options} {records:?}: {err}"));

            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("flake.nix"), &flake).unwrap();
            std::fs::write(dir.path().join("flake.lock"), text).unwrap();
            let value = LocalFlake::snapshot(dir.path(), |_| true)
                .unwrap()
                .evaluate_attribute(
                    &fetched,
                    "x86_64-linux",
                    AttributeRequest::new(Attribute::Fragment("v")),
                    None,
                )
                .unwrap_or_else(|err| panic!("{options} {records:?}: {err}"))
                .value;
            assert_eq!(value.to_json().unwrap(), "7");
        }
    }
}

// The evaluator compares a declaration with its lock entry as written, so an
// input that locks must also be one that it reads.
#[test]
fn locks_only_git_options_that_the_evaluator_reads() {
    use crate::FlakeSources;
    use crate::sources::fetch::{FetchedSources, cache::Disabled};
    let repo = GitRepo::new();
    let rev = repo.commit(
        &[
            ("sub/flake.nix", LEAF),
            ("top/deep/flake.nix", LEAF),
            ("flake.nix", LEAF),
        ],
        1,
    );
    let head = repo.head_ref();
    let encoded = head.replace('/', "%2F");
    let url = format!("git+file://{}", repo.path().display());
    let flake = |query: &str| {
        format!(r#"{{ inputs.d.url = "{url}?{query}"; outputs = {{ self, d }}: {{ }}; }}"#)
    };
    let lock = |query: &str| FlakeLocker::new(&flake(query), None).resolve(offline);
    let evaluate = |flake: &str, text: &str| {
        let digest: [u8; 32] = Sha256::digest(text).into();
        let fetched = FetchedSources::fetch_with(text, digest, &Disabled, offline)?;
        let archives = fetched.archives()?;
        let archives = archives.iter().map(|(k, v)| (k.clone(), &**v)).collect();
        let root = [("flake.nix".to_owned(), flake.to_owned())].into();
        let root_digest = crate::LockedFlakeBundle::digest(&root)?;
        FlakeSources::verify(text, digest, &archives)?.check_declarations(&root, root_digest)
    };
    let check = |query: &str| evaluate(&flake(query), lock(query)?.lock());
    for query in [
        "dir=sub",
        "dir=top/deep",
        &format!("ref={head}&dir=sub"),
        &format!("dir=top/deep&rev={rev}"),
        "shallow=1&dir=sub",
        // Nix 2.36 locks these as written.
        "dir=./sub",
        "dir=/sub",
        "dir=sub/",
        "dir=//top//deep/.",
    ] {
        check(query).unwrap_or_else(|err| panic!("{query}: {err}"));
    }
    // An old entry, even one with the same meaning or one that repeats the
    // directory in its URL, does not make such a declaration readable.
    let bare = FlakeLocker::new(&flake("").replace('?', ""), None);
    let mut olds = vec![bare.resolve(offline).unwrap().lock().to_owned()];
    for query in [
        "dir=sub",
        "dir=top/deep",
        "shallow=1&dir=sub",
        &format!("ref={head}"),
        &format!("ref={head}&dir=sub"),
    ] {
        olds.push(lock(query).unwrap().lock().to_owned());
    }
    let mut legacy = json(&olds[1]);
    for record in ["original", "locked"] {
        let plain = url.strip_prefix("git+").unwrap();
        legacy["nodes"]["d"][record]["url"] = format!("{plain}?dir=sub").into();
    }
    olds.push(legacy.to_string());
    let refused = |declaration: &str, old: &str| {
        let locked = FlakeLocker::new(declaration, Some(old)).resolve(offline);
        assert!(
            matches!(locked, Err(BuildError::Invalid(_))),
            "{declaration} locks with {old}"
        );
        assert!(
            evaluate(declaration, old).is_err(),
            "{declaration} evaluates with {old}"
        );
    };
    for query in [
        "dir=../sub",
        "dir=/../sub",
        "dir=top/../sub",
        "dir=a b",
        // Decoded, these name directories that exist.
        "dir=top%2Fdeep",
        "dir=s%75b",
        "d%69r=sub",
        &format!("dir=sub&ref={encoded}"),
        &format!("ref={encoded}"),
        "dir=sub&",
        "dir=sub&&shallow=1",
        "dir=sub&shallow=true",
        "dir=sub&shallow=0",
        "",
        "dir=sub&narHash=sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
    ] {
        match lock(query) {
            Err(BuildError::Invalid(_)) => {}
            Err(err) => panic!("{query}: {err}"),
            Ok(_) => panic!("{query} locks, then: {:?}", check(query)),
        }
        for old in &olds {
            refused(&flake(query), old);
        }
    }
    // Nor does an old entry with the same malformed directory.
    for dir in ["../sub", "top/../sub", ""] {
        let mut old = json(&olds[1]);
        for record in ["original", "locked"] {
            old["nodes"]["d"][record]["dir"] = dir.into();
        }
        refused(
            &format!(
                r#"{{ inputs.d = {{ url = "{url}"; dir = "{dir}"; }}; outputs = {{ self, d }}: {{ }}; }}"#
            ),
            &old.to_string(),
        );
    }
    // The lock keeps each spelling, and another one is another declaration.
    let rooted = lock("dir=/sub").unwrap();
    for record in ["original", "locked"] {
        assert_eq!(json(rooted.lock())["nodes"]["d"][record]["dir"], "/sub");
    }
    let again = FlakeLocker::new(&flake("dir=/sub"), Some(&olds[1]));
    assert_eq!(
        json(again.resolve(offline).unwrap().lock()),
        json(rooted.lock())
    );
    assert!(evaluate(&flake("dir=/sub"), &olds[1]).is_err());
    assert!(evaluate(&flake("dir=sub"), rooted.lock()).is_err());
    // Evaluation does not compare a declaration that an override replaces, nor
    // the override itself.
    let encoded = flake("dir=top%2Fdeep");
    let overridden = FlakeLocker::new(&encoded, None)
        .override_input("d", &format!("{url}?dir=s%75b"))
        .resolve(offline)
        .unwrap();
    let lock: Value = serde_json::from_str(overridden.lock()).unwrap();
    assert_eq!(lock["nodes"]["d"]["locked"]["dir"], "sub");
}

#[test]
fn fetches_a_locked_git_url_without_the_repeated_directory() {
    let repo = GitRepo::new();
    let rev = repo.commit(&[("sub/flake.nix", b"{ outputs = _: { }; }")], 1);
    let url = format!("file://{}", repo.path().display());
    let flake = format!(r#"{{ inputs.d.url = "git+{url}?dir=sub"; outputs = _: {{ }}; }}"#);
    let lock = FlakeLocker::new(&flake, None).resolve(offline).unwrap();
    let mut locked = json(lock.lock())["nodes"]["d"]["locked"]
        .as_object()
        .unwrap()
        .clone();
    assert_eq!(locked["rev"], *rev);
    let limits = TarballLimits {
        nar_bytes: 1 << 20,
        entries: 100,
    };
    let mut fetch = |named: &str| {
        locked.insert("url".into(), format!("{url}?dir={named}").into());
        fetch_locked_source(&mut offline, &locked, limits, None, "d").map(|source| source.nar_hash)
    };
    assert_eq!(
        fetch("sub").unwrap(),
        json(lock.lock())["nodes"]["d"]["locked"]["narHash"]
    );
    let err = fetch("top").unwrap_err().to_string();
    assert!(
        err.contains("input 'd': ") && err.contains("differs from the locked dir"),
        "{err}"
    );
}

// A server that no longer sends a link: an update replaces the locked one with
// the declared URL. The evaluator must read that lock too.
#[test]
fn updating_without_a_link_writes_a_lock_that_evaluates() {
    use crate::LocalFlake;
    use crate::sources::fetch::{FetchedSources, cache::Disabled};
    use jdix_nix_eval::verified::{Attribute, AttributeRequest};
    const DECLARED: &str = "https://forge.example.org/demo/lib/archive/main.tar.gz";
    let link = format!("https://forge.example.org/api/demo/lib/archive/{REV_A}.tar.gz");
    let mut fake = Fake::default();
    fake.bodies.insert(
        link.clone(),
        github_tarball(REV_A, &[("value", b"old")], TIME),
    );
    fake.bodies.insert(
        DECLARED.into(),
        github_tarball(REV_B, &[("value", b"new")], TIME + 1),
    );
    let flake = format!(
        r#"{{ inputs.lib = {{ url = "{DECLARED}"; flake = false; }};
          outputs = {{ self, lib }}: {{ v = builtins.readFile "${{lib}}/value"; }}; }}"#
    );
    let evaluate = |text: &str| {
        let digest: [u8; 32] = Sha256::digest(text).into();
        let fetched =
            FetchedSources::fetch_with(text, digest, &Disabled, |request| fake.send(request))?;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("flake.nix"), &flake).unwrap();
        std::fs::write(dir.path().join("flake.lock"), text).unwrap();
        LocalFlake::snapshot(dir.path(), |_| true)?
            .evaluate_attribute(
                &fetched,
                "x86_64-linux",
                AttributeRequest::new(Attribute::Fragment("v")),
                None,
            )
            .map(|result| result.value.to_json().unwrap())
    };
    let old = serde_json::json!({"version":7,"root":"root","nodes":{
        "root":{"inputs":{"lib":"lib"}},
        "lib":{"flake":false,
            "original":{"type":"tarball","url":DECLARED},
            "locked":{"type":"tarball","url":link,"rev":REV_A,"lastModified":TIME,
                "narHash":sri(&flat_nar(&[("value", b"old")]))}}}})
    .to_string();
    assert_eq!(evaluate(&old).unwrap(), r#""old""#);

    let updated = FlakeLocker::new(&flake, Some(&old))
        .update_inputs(["lib"])
        .resolve(|request| fake.send(request))
        .unwrap();
    let mut lock = json(updated.lock());
    let hash = sri(&flat_nar(&[("value", b"new")]));
    assert_eq!(
        lock["nodes"]["lib"]["locked"],
        serde_json::json!({"type":"tarball","url":DECLARED,"narHash":hash,"lastModified":TIME + 1})
    );
    assert_eq!(evaluate(updated.lock()).unwrap(), r#""new""#);

    // The hash stays mandatory, and other contents stop the evaluation.
    lock["nodes"]["lib"]["locked"]["narHash"] = sri(&flat_nar(&[("value", b"old")])).into();
    let error = evaluate(&lock.to_string()).unwrap_err().to_string();
    assert!(error.contains("mismatch"), "{error}");
    let locked = lock["nodes"]["lib"]["locked"].as_object_mut().unwrap();
    locked.remove("narHash");
    evaluate(&lock.to_string()).unwrap_err();
}

// An archive in a file with one wrong byte in each file that is over `max`, so that
// reading one of those fails.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn unreadable_over(max: usize, files: &[(&str, usize)]) -> PinnedArchive {
    use std::os::unix::fs::FileExt;
    let bodies: Vec<_> = files.iter().map(|(_, len)| vec![b'#'; *len]).collect();
    let entries = files.iter().zip(&bodies);
    let nar = jdix_store::source::nar_from_files(
        entries.map(|((path, _), body)| (*path, body.as_slice(), false)),
    )
    .unwrap();
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(&nar).unwrap();
    let archive = TarballLimits::default()
        .read_large_nar_file(
            file.try_clone().unwrap(),
            &jdix_store::source::nar_hash(&nar),
        )
        .unwrap();
    for body in bodies.iter().filter(|body| body.len() > max) {
        let at = nar.windows(body.len()).position(|part| part == body);
        file.write_all_at(b"!", at.unwrap() as u64).unwrap();
    }
    archive
}

#[test]
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn a_flake_file_over_its_limit_is_not_read() {
    for (nix, lock, large) in [
        (MAX_FLAKE_NIX + 1, 1, "flake.nix"),
        (1, MAX_FLAKE_LOCK + 1, "flake.lock"),
    ] {
        let archive = unreadable_over(MAX_FLAKE_NIX, &[("flake.lock", lock), ("flake.nix", nix)]);
        let tree = archive.index().unwrap();
        let read = tree.file(large).unwrap_err();
        assert!(read.to_string().contains("changed"), "{read}");
        let err = read_flake_in(&tree, "", "dep").err().unwrap().to_string();
        assert_eq!(err, format!("input 'dep': '{large}' is too large"));
    }
}

#[cfg(target_pointer_width = "64")]
#[test]
fn only_sources_in_files_have_more_than_may_be_in_memory() {
    let attrs = |kind: &str| {
        serde_json::json!({ "type": kind })
            .as_object()
            .unwrap()
            .clone()
    };
    let bytes = |left: &Remaining, kind| left.limits(&attrs(kind)).one.nar_bytes;
    assert_eq!(Remaining::new(false).limits.nar_bytes, 4 << 30);
    let mut left = Remaining::new(true);
    assert_eq!(left.limits.nar_bytes, 6 << 30);
    let nar = jdix_store::source::nar_from_files([]).unwrap();
    let hash = jdix_store::source::nar_hash(&nar);
    let archive = left.limits.verify_nar(nar, &hash).unwrap();
    let size = archive.nar_size();
    left.in_memory.set(size);
    for kind in ["git", "path", "file"] {
        assert_eq!(bytes(&left, kind), size);
    }
    for kind in ["github", "tarball"] {
        assert_eq!(bytes(&left, kind), LargeSource::MAX_FILE_NAR);
    }
    let held = left.charge(&archive, "a").unwrap();
    assert_eq!(
        (bytes(&left, "git"), left.limits.nar_bytes),
        (0, (6 << 30) - size)
    );
    let err = left.charge(&archive, "a").err().unwrap().to_string();
    assert!(err.contains("input 'a': too much"), "{err}");
    assert!(
        err.contains("4 GiB and 2,000,000 entries for all inputs"),
        "{err}"
    );
    // Its room is free again with the source, but it still counts for all inputs.
    drop(held);
    assert_eq!(
        (bytes(&left, "git"), left.limits.nar_bytes),
        (size, (6 << 30) - 2 * size)
    );
}

#[cfg(target_pointer_width = "64")]
#[test]
fn a_git_input_names_the_limit_that_it_reached() {
    let repo = GitRepo::new();
    repo.commit(&[("flake.nix", DEP_FLAKE)], TIME);
    let original = serde_json::json!({
        "type": "git", "url": format!("file://{}", repo.path().display())
    });
    let original = original.as_object().unwrap();
    let reason = |all, memory| {
        let mut left = Remaining::new(true);
        left.limits.nar_bytes = all;
        left.in_memory.set(memory);
        let limits = left.limits(original);
        let source = resolve_source(&mut offline, original, limits, None, "g");
        source.err().unwrap().to_string()
    };
    for (all, memory, named) in [(100, 200, "6 GiB"), (200, 100, "4 GiB")] {
        let reason = reason(all, memory);
        let named = format!("for a Git input, {named} and 2,000,000 entries for all inputs");
        assert!(reason.contains(&named), "{reason}");
    }
}

#[test]
fn a_source_only_takes_memory_while_it_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let lock = |first: &str| {
        let mut urls = String::new();
        for (name, flake) in [("a", first), ("b", "{ outputs = _: { }; }"), ("c", first)] {
            let path = dir.path().join(name);
            std::fs::create_dir_all(path.join("sub")).unwrap();
            std::fs::write(path.join("flake.nix"), flake).unwrap();
            std::fs::write(path.join("sub/flake.nix"), "{ outputs = _: { }; }").unwrap();
            std::fs::write(path.join("data"), vec![b'x'; 1 << 20]).unwrap();
            urls += &format!("inputs.{name}.url = \"path:{}\"; ", path.display());
        }
        let flake = format!("{{ {urls} outputs = _: {{ }}; }}");
        MOST_IN_MEMORY.set(Some(3 << 19));
        let outcome = FlakeLocker::new(&flake, None).resolve(offline);
        MOST_IN_MEMORY.set(None);
        outcome.map(drop)
    };
    // Each fits, but not two at once.
    lock("{ outputs = _: { }; }").unwrap();
    // The inputs of this one need its source until the end.
    let err = lock(r#"{ inputs.sub.url = "path:./sub"; outputs = _: { }; }"#).unwrap_err();
    assert!(err.to_string().contains("input 'b'"), "{err}");
}
