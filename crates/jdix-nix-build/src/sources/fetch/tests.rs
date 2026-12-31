use super::*;
use crate::FlakeSources;
use flate2::{Compression, write::GzEncoder};
use jdix_store::source::{Entry, VerifiedSource};
use serde_json::json;
use std::cell::RefCell;
use std::io::Write;

// What `descriptor_headroom` says instead of the real number.
#[cfg(any(target_os = "linux", target_os = "macos"))]
thread_local! {
    pub(super) static HEADROOM: Cell<Option<Option<usize>>> = const { Cell::new(None) };
}

const REV: &str = "0123456789abcdef0123456789abcdef01234567";
const FLAKE: &[u8] = b"{ outputs = { self }: { }; }\n";
const RUN: &[u8] = b"#!/bin/sh\necho hi\n";

fn entry(
    tar: &mut tar::Builder<Vec<u8>>,
    path: &str,
    kind: tar::EntryType,
    mode: u32,
    data: &[u8],
    link: &str,
) {
    let mut header = tar::Header::new_gnu();
    let gnu = header.as_gnu_mut().unwrap();
    gnu.name[..path.len()].copy_from_slice(path.as_bytes());
    gnu.linkname[..link.len()].copy_from_slice(link.as_bytes());
    header.set_entry_type(kind);
    header.set_mode(mode);
    header.set_size(data.len() as u64);
    header.set_cksum();
    tar.append(&header, data).unwrap();
}

// Shaped like a GitHub archive: a PAX global header with the commit, then
// everything under a single "<repo>-<rev>/" directory.
fn github_tarball(flake: &[u8]) -> Vec<u8> {
    use tar::EntryType::*;
    let top = format!("lib-{REV}");
    let mut tar = tar::Builder::new(Vec::new());
    let comment = format!("52 comment={REV}\n");
    entry(
        &mut tar,
        "pax_global_header",
        XGlobalHeader,
        0o666,
        comment.as_bytes(),
        "",
    );
    entry(&mut tar, &format!("{top}/"), Directory, 0o775, b"", "");
    entry(&mut tar, &format!("{top}/bin/"), Directory, 0o775, b"", "");
    entry(&mut tar, &format!("{top}/bin/run"), Regular, 0o775, RUN, "");
    entry(
        &mut tar,
        &format!("{top}/flake.nix"),
        Regular,
        0o664,
        flake,
        "",
    );
    entry(
        &mut tar,
        &format!("{top}/run"),
        Symlink,
        0o777,
        b"",
        "bin/run",
    );
    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
    gz.write_all(&tar.into_inner().unwrap()).unwrap();
    gz.finish().unwrap()
}

// The expected NAR, written token by token from the published format.
fn expected_nar() -> Vec<u8> {
    let tokens: [&[u8]; _] = [
        b"nix-archive-1",
        b"(",
        b"type",
        b"directory",
        b"entry",
        b"(",
        b"name",
        b"bin",
        b"node",
        b"(",
        b"type",
        b"directory",
        b"entry",
        b"(",
        b"name",
        b"run",
        b"node",
        b"(",
        b"type",
        b"regular",
        b"executable",
        b"",
        b"contents",
        RUN,
        b")",
        b")",
        b")",
        b")",
        b"entry",
        b"(",
        b"name",
        b"flake.nix",
        b"node",
        b"(",
        b"type",
        b"regular",
        b"contents",
        FLAKE,
        b")",
        b")",
        b"entry",
        b"(",
        b"name",
        b"run",
        b"node",
        b"(",
        b"type",
        b"symlink",
        b"target",
        b"bin/run",
        b")",
        b")",
        b")",
    ];
    let mut out = Vec::new();
    for token in tokens {
        out.extend_from_slice(&(token.len() as u64).to_le_bytes());
        out.extend_from_slice(token);
        out.resize(out.len().next_multiple_of(8), 0);
    }
    out
}

fn sri(bytes: &[u8]) -> String {
    use base64::prelude::*;
    format!("sha256-{}", BASE64_STANDARD.encode(Sha256::digest(bytes)))
}

fn github(nar_hash: &str, inputs: serde_json::Value) -> serde_json::Value {
    json!({
        "inputs": inputs,
        "locked": {"type": "github", "owner": "demo", "repo": "lib", "rev": REV, "narHash": nar_hash},
        "original": {"type": "github", "owner": "demo", "repo": "lib"},
    })
}

// "lib" and "lib_2" are separate labels with identical pins. "alias"
// follows "lib" and shares its label.
fn lock(nar_hash: &str) -> String {
    json!({"version": 7, "root": "root", "nodes": {
        "root": {"inputs": {"lib": "lib", "alias": ["lib"], "other": "other"}},
        "lib": github(nar_hash, json!({})),
        "other": github(nar_hash, json!({"lib": "lib_2"})),
        "lib_2": github(nar_hash, json!({})),
    }})
    .to_string()
}

fn digest(text: &str) -> [u8; 32] {
    Sha256::digest(text).into()
}

const URL: &str =
    "https://github.com/demo/lib/archive/0123456789abcdef0123456789abcdef01234567.tar.gz";

#[test]
fn fetches_github_archive_once_per_pin() {
    let nar_hash = sri(&expected_nar());
    let lock = lock(&nar_hash);
    let requests = RefCell::new(Vec::new());
    let archive = github_tarball(FLAKE);
    let fetched = FetchedSources::fetch(&lock, digest(&lock), |url| {
        requests.borrow_mut().push(url.to_owned());
        Ok(archive.as_slice())
    })
    .unwrap();
    assert_eq!(requests.into_inner(), [URL]);
    assert_eq!(fetched.downloads(), 1);
    let archives = fetched.archives().unwrap();
    assert_eq!(
        archives.keys().collect::<Vec<_>>(),
        ["lib", "lib_2", "other"]
    );
    assert!(archives.values().all(|nar| *nar == expected_nar()));

    let lib = fetched.nar("lib").unwrap().unwrap();
    let tree = VerifiedSource::verify(&lib, &nar_hash).unwrap();
    let entries: BTreeMap<_, _> = tree.entries().collect();
    assert_eq!(
        entries[b"bin/run".as_slice()],
        Entry::Regular {
            contents: RUN.into(),
            executable: true
        }
    );
    assert!(
        matches!(entries[b"run".as_slice()], Entry::Symlink { target } if target == b"bin/run")
    );

    let sources = FlakeSources::verify(&lock, digest(&lock), &borrowed(&archives)).unwrap();
    assert_eq!(
        sources.source("lib_2").unwrap().flake_nix(),
        Some(std::str::from_utf8(FLAKE).unwrap())
    );
}

#[test]
fn tampered_archive_fails_on_nar_hash() {
    let lock = lock(&sri(&expected_nar()));
    let tampered = github_tarball(b"{ outputs = { self }: { x = 1; }; }\n");
    let err = FetchedSources::fetch(&lock, digest(&lock), |_| Ok(tampered.as_slice()))
        .err()
        .unwrap();
    assert!(
        matches!(&err, BuildError::Invalid(message) if message.contains("SHA-256 mismatch")),
        "{err}"
    );
}

#[test]
fn fetches_tarball_and_forge_urls() {
    let nar_hash = sri(&expected_nar());
    let lock = json!({"version": 7, "root": "root", "nodes": {
        "root": {"inputs": {"a": "a", "b": "b", "c": "c", "d": "d", "e": "e"}},
        "a": {"flake": false, "locked": {"type": "tarball", "url": "https://example.com/a.tar.gz", "narHash": nar_hash}},
        "b": {"flake": false, "locked": {
            "type": "github", "host": "git.example.com", "owner": "o", "repo": "r", "rev": REV, "narHash": nar_hash,
        }},
        "c": {"flake": false, "locked": {
            "type": "gitlab", "owner": "g%2Fs", "repo": "r", "rev": REV, "narHash": nar_hash,
        }},
        "d": {"flake": false, "locked": {
            "type": "sourcehut", "owner": "~alice", "repo": "r", "rev": REV, "narHash": nar_hash,
        }},
        "e": {"flake": false, "locked": {
            "type": "sourcehut", "host": "git.example.org", "owner": "~bob", "repo": "r", "rev": REV, "narHash": nar_hash,
        }},
    }})
    .to_string();
    let requests = RefCell::new(Vec::new());
    let archive = github_tarball(FLAKE);
    let fetched = FetchedSources::fetch(&lock, digest(&lock), |url| {
        requests.borrow_mut().push(url.to_owned());
        Ok(archive.as_slice())
    })
    .unwrap();
    let mut requests = requests.into_inner();
    requests.sort();
    assert_eq!(
        requests,
        [
            "https://example.com/a.tar.gz".to_string(),
            format!("https://git.example.com/api/v3/repos/o/r/tarball/{REV}"),
            format!("https://git.example.org/~bob/r/archive/{REV}.tar.gz"),
            format!("https://git.sr.ht/~alice/r/archive/{REV}.tar.gz"),
            format!(
                "https://gitlab.com/api/v4/projects/g%2Fs%2Fr/repository/archive.tar.gz?sha={REV}"
            ),
        ]
    );
    assert_eq!(fetched.archives().unwrap().len(), 5);
}

#[test]
fn fails_closed_before_or_during_transfer() {
    let nar_hash = sri(&expected_nar());
    let lock = lock(&nar_hash);
    let never = |_: &str| -> io::Result<&[u8]> { panic!("unexpected request") };

    let err = FetchedSources::fetch(&lock, [0; 32], never).err().unwrap();
    assert!(err.to_string().contains("digest mismatch"), "{err}");

    let git = json!({"version": 7, "root": "root", "nodes": {
        "root": {"inputs": {"src": "src"}},
        "src": {"locked": {"type": "git", "url": "https://example.com/r.git", "rev": REV, "narHash": nar_hash}},
    }})
    .to_string();
    let err = FetchedSources::fetch(&git, digest(&git), never)
        .err()
        .unwrap();
    assert!(
        matches!(&err, BuildError::Unsupported(message) if message.contains("git inputs need FetchedSources::fetch_with")),
        "{err}"
    );

    let err = FetchedSources::fetch(&lock, digest(&lock), |_| -> io::Result<&[u8]> {
        Err(io::Error::new(io::ErrorKind::TimedOut, "offline"))
    })
    .err()
    .unwrap();
    assert!(
        matches!(&err, BuildError::Fetch { url, .. } if url == URL),
        "{err}"
    );

    let err = FetchedSources::fetch(&lock, digest(&lock), |_| Ok(b"PK\x03\x04".as_slice()))
        .err()
        .unwrap();
    assert!(matches!(err, BuildError::Unsupported(_)), "{err}");

    // An endless response stops at the remaining budget.
    let err = FetchedSources::fetch(&lock, digest(&lock), |_| Ok(io::repeat(0)))
        .err()
        .unwrap();
    assert!(err.to_string().contains("budget"), "{err}");
}

fn flake_tarball(flake: &[u8]) -> Vec<u8> {
    use tar::EntryType::*;
    let top = format!("lib-{REV}");
    let mut tar = tar::Builder::new(Vec::new());
    entry(&mut tar, &format!("{top}/"), Directory, 0o775, b"", "");
    entry(
        &mut tar,
        &format!("{top}/flake.nix"),
        Regular,
        0o664,
        flake,
        "",
    );
    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
    gz.write_all(&tar.into_inner().unwrap()).unwrap();
    gz.finish().unwrap()
}

#[test]
fn evaluates_the_closure_of_a_package_from_fetched_inputs() {
    use jdix_store::source::{nar_from_files, nar_hash};
    let library: &[u8] = br#"{
      outputs = { self }: {
        lib.mk = name: derivation {
          inherit name;
          system = "x86_64-linux";
          builder = "/bin/sh";
          args = [ "-c" "echo ${self.shortRev} > $out" ];
        };
      };
    }"#;
    let nar = nar_from_files([("flake.nix", library, false)]).unwrap();
    let lock = json!({"version": 7, "root": "root", "nodes": {
        "root": {"inputs": {"lib": "lib"}},
        "lib": github(&nar_hash(&nar), json!({})),
    }})
    .to_string();
    let archive = flake_tarball(library);
    let fetched = FetchedSources::fetch(&lock, digest(&lock), |_| Ok(archive.as_slice())).unwrap();
    assert_eq!(fetched.lock(), lock);

    let flake = br#"{
      inputs.lib.url = "github:demo/lib";
      outputs = { self, lib }: {
        packages.x86_64-linux.default = lib.lib.mk "demo";
      };
    }"#;
    let root = nar_from_files([
        ("flake.lock", lock.as_bytes(), false),
        ("flake.nix", flake.as_slice(), false),
    ])
    .unwrap();
    let closure = fetched
        .closure(&root, &nar_hash(&root), "x86_64-linux", "default")
        .unwrap();
    assert_eq!(closure.attribute, "packages.x86_64-linux.default");
    assert_eq!(closure.derivations.len(), 1);
    let drv = &closure.derivations[&closure.drv_path].json;
    assert_eq!(drv["args"], json!(["-c", "echo 0123456 > $out"]));
    let name = closure.drv_path.strip_prefix("/nix/store/").unwrap();
    assert_eq!(closure.to_json()["derivations"][name], *drv);

    let wrong = sri(b"other");
    let err = fetched
        .closure(&root, &wrong, "x86_64-linux", "default")
        .unwrap_err();
    assert!(err.to_string().contains("root source"), "{err}");
    let err = fetched
        .closure(&root, &nar_hash(&root), "x86_64-linux", "missing")
        .unwrap_err();
    assert!(err.to_string().contains("legacyPackages"), "{err}");
}

#[test]
fn follows_override_uses_only_the_fetched_pins() {
    use jdix_store::source::{nar_from_files, nar_hash};
    let consumer = br#"{
      inputs.dep.url = "https://channels.nixos.org/nixpkgs-unstable/nixexprs.tar.zst";
      outputs = { self, dep }: {
        package = derivation {
          name = "sample";
          system = "x86_64-linux";
          builder = "/bin/sh";
          args = [ dep.rev ];
        };
      };
    }"#;
    let consumer_nar = nar_from_files([("flake.nix", consumer.as_slice(), false)]).unwrap();
    let lib_nar = nar_from_files([("flake.nix", FLAKE, false)]).unwrap();
    let mut child = github(&nar_hash(&consumer_nar), json!({"dep": ["lib"]}));
    child["original"]["repo"] = json!("consumer");
    child["locked"]["repo"] = json!("consumer");
    let lock = json!({"version": 7, "root": "root", "nodes": {
        "root": {"inputs": {"lib": "lib", "consumer": "consumer"}},
        "consumer": child,
        "lib": github(&nar_hash(&lib_nar), json!({})),
    }})
    .to_string();
    let lib_archive = flake_tarball(FLAKE);
    let consumer_archive = flake_tarball(consumer);
    let consumer_url = format!("https://github.com/demo/consumer/archive/{REV}.tar.gz");
    let fetched = FetchedSources::fetch(&lock, digest(&lock), |url| match url {
        URL => Ok(lib_archive.as_slice()),
        url if url == consumer_url => Ok(consumer_archive.as_slice()),
        _ => panic!("unexpected request for {url}"),
    })
    .unwrap();
    assert_eq!(fetched.downloads(), 2);

    let flake = r#"{
      inputs.lib.url = "github:demo/lib";
      inputs.consumer.url = "github:demo/consumer";
      inputs.consumer.inputs.dep.follows = "lib";
      outputs = { self, lib, consumer }: {
        packages.x86_64-linux.default = consumer.package;
      };
    }"#;
    let evaluate = |flake: &str| {
        let root = nar_from_files([
            ("flake.lock", lock.as_bytes(), false),
            ("flake.nix", flake.as_bytes(), false),
        ])
        .unwrap();
        fetched.closure(&root, &nar_hash(&root), "x86_64-linux", "default")
    };
    let closure = evaluate(flake).unwrap();
    assert_eq!(
        closure.derivations[&closure.drv_path].json["args"],
        json!([REV])
    );

    let without_override = flake.replace(r#"inputs.consumer.inputs.dep.follows = "lib";"#, "");
    let error = evaluate(&without_override).unwrap_err();
    assert!(
        matches!(&error, BuildError::Eval(err) if err.to_string().contains("/dep\" does not match")),
        "{error}"
    );
}

#[derive(Default)]
struct MemoryCache(RefCell<BTreeMap<String, Vec<u8>>>);

impl super::SourceCache for MemoryCache {
    fn open(&self, hash: &str) -> io::Result<Option<Box<dyn io::Read + '_>>> {
        Ok(self
            .0
            .borrow()
            .get(hash)
            .map(|nar| Box::new(io::Cursor::new(nar.clone())) as _))
    }

    fn store(&self, hash: &str, nar: &[u8]) -> io::Result<()> {
        assert_eq!(sri(nar), hash);
        assert!(
            self.0
                .borrow_mut()
                .insert(hash.into(), nar.into())
                .is_none()
        );
        Ok(())
    }
}

#[test]
fn verified_nars_replay_offline_across_projects_by_hash() {
    let cache = MemoryCache::default();
    let hash = sri(&expected_nar());
    let first = lock(&hash);
    let fetched = FetchedSources::fetch_cached(&first, digest(&first), &cache, |url| {
        assert_eq!(url, URL);
        Ok(io::Cursor::new(github_tarball(FLAKE)))
    })
    .unwrap();
    assert_eq!(fetched.downloads(), 1);
    assert_eq!(cache.0.borrow().len(), 1);

    let second = first.replace("demo", "mirror");
    let offline = || {
        FetchedSources::fetch_cached::<&[u8]>(&second, digest(&second), &cache, |_| {
            Err(io::Error::other("offline"))
        })
    };
    let cached = offline().unwrap();
    assert_eq!(cached.downloads(), 0);
    assert_eq!(cached.archives().unwrap(), fetched.archives().unwrap());
    for inputs in [&fetched, &cached] {
        for label in ["lib", "lib_2", "other"] {
            let source = inputs.source(label).unwrap();
            assert_eq!(source.nar_hash(), hash);
            let file = source.file("flake.nix").unwrap();
            assert_eq!(file, FLAKE);
            assert!(
                inputs
                    .nar(label)
                    .unwrap()
                    .unwrap()
                    .as_ptr_range()
                    .contains(&file.as_ptr())
            );
        }
        assert!(inputs.source("root").is_err());
        assert!(inputs.source("missing").is_err());
    }

    cache.0.borrow_mut().get_mut(&hash).unwrap()[0] ^= 1;
    let err = offline().err().unwrap().to_string();
    assert!(err.contains("the cached copy is damaged"), "{err}");
}

#[test]
fn large_cache_hits_recheck_late_file_bytes() {
    let cache = MemoryCache::default();
    let payload = vec![0x55; 2 << 20];
    let nar = jdix_store::source::nar_from_files([
        ("flake.nix", FLAKE, false),
        ("payload", payload.as_slice(), false),
    ])
    .unwrap();
    let hash = sri(&nar);
    let lock = lock(&hash);
    cache.0.borrow_mut().insert(hash.clone(), nar);
    let offline = || {
        FetchedSources::fetch_cached::<&[u8]>(&lock, digest(&lock), &cache, |_| {
            Err(io::Error::other("offline"))
        })
    };
    let inputs = offline().unwrap();
    assert_eq!(inputs.downloads(), 0);
    assert_eq!(
        inputs.source("lib").unwrap().file("payload").unwrap(),
        payload
    );
    // Change only file data, leaving a structurally valid NAR under the old key.
    cache.0.borrow_mut().get_mut(&hash).unwrap()[2 << 20] ^= 1;
    let err = offline().err().unwrap().to_string();
    assert!(err.contains("the cached copy is damaged"), "{err}");
}

#[test]
fn failed_verification_never_populates_the_cache() {
    let cache = MemoryCache::default();
    let lock = lock(&sri(&expected_nar()));
    let result = FetchedSources::fetch_cached(&lock, digest(&lock), &cache, |_| {
        Ok(io::Cursor::new(github_tarball(b"wrong")))
    });
    assert!(matches!(result, Err(BuildError::Invalid(_))));
    assert!(cache.0.borrow().is_empty());
}

#[test]
fn cached_inputs_obey_both_remaining_budgets() {
    let nar = expected_nar();
    let hash = sri(&nar);
    let check = |nar_bytes, entries| {
        super::cache::verify(
            super::cache::Cached::Reader(Box::new(nar.as_slice())),
            &hash,
            super::TarballLimits { nar_bytes, entries },
            "lib",
            false,
        )
    };
    let nodes = check(nar.len(), 5).unwrap().1;
    assert_eq!(nodes, 5);
    for err in [check(nar.len() - 1, nodes), check(nar.len(), nodes - 1)] {
        assert!(err.is_err_and(|err| err.is_limit()));
    }
}

#[test]
fn replay_uses_the_same_link_budget_as_tarball_downloads() {
    // A valid tarball can exceed LargeSource's evaluator-only 8 MiB
    // aggregate link budget. Fetch and replay must still agree.
    fn token(buf: &mut Vec<u8>, data: &[u8]) {
        buf.extend_from_slice(&(data.len() as u64).to_le_bytes());
        buf.extend_from_slice(data);
        buf.resize(buf.len().next_multiple_of(8), 0);
    }
    let target = "a".repeat(4000);
    let mut tar = tar::Builder::new(Vec::new());
    let mut nar = Vec::new();
    for t in ["nix-archive-1", "(", "type", "directory"] {
        token(&mut nar, t.as_bytes());
    }
    for i in 0..2100 {
        let name = format!("link-{i:04}");
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_mode(0o777);
        header.set_size(0);
        tar.append_link(&mut header, &name, &target).unwrap();
        for t in [
            "entry", "(", "name", &name, "node", "(", "type", "symlink", "target", &target, ")",
            ")",
        ] {
            token(&mut nar, t.as_bytes());
        }
    }
    token(&mut nar, b")");
    let archive = tar.into_inner().unwrap();
    let cache = MemoryCache::default();
    let lock = lock(&sri(&nar));
    for expected in [1, 0] {
        let inputs = FetchedSources::fetch_cached(&lock, digest(&lock), &cache, |_| {
            assert_eq!(expected, 1);
            Ok(archive.as_slice())
        })
        .unwrap();
        assert_eq!(inputs.downloads(), expected);
        // Fetch and replay admit the archive, while evaluation still
        // charges every link, including ones outside the selected dir.
        let err = inputs.nars[0].index().err().unwrap();
        assert!(err.to_string().contains("link targets exceed limit"));
        assert_eq!(inputs.nar("lib").unwrap().unwrap(), nar);
    }
}

#[test]
fn github_archive_refs_and_implicit_systems_fetch_only_full_commits() {
    use jdix_store::source::{nar_from_files, nar_hash};
    let child: &[u8] = br#"{ outputs = {self}: { name = "verified-" + self.shortRev; }; }"#;
    let hash = nar_hash(&nar_from_files([("flake.nix", child, false)]).unwrap());
    let archive = flake_tarball(child);
    for reference in [
        Some("pull/41/merge"),
        Some("pull/41/head"),
        Some(&REV[..7]),
        Some(&REV[..39]),
        None,
    ] {
        let mut node = github(&hash, json!({}));
        let (declaration, url) = if let Some(name) = reference {
            node["original"]["ref"] = json!(name);
            let separator = if name.ends_with("/head") {
                "?ref="
            } else {
                "/"
            };
            (
                format!(r#"inputs.systems.url = "github:demo/lib{separator}{name}";"#),
                URL.to_owned(),
            )
        } else {
            node["original"] = json!({"type":"indirect","id":"systems"});
            node["locked"]["owner"] = json!("nix-systems");
            node["locked"]["repo"] = json!("default");
            (
                String::new(),
                format!("https://github.com/nix-systems/default/archive/{REV}.tar.gz"),
            )
        };
        let lock = json!({"version": 7, "root": "root", "nodes": {
            "root": {"inputs": {"systems": "child"}},
            "child": node,
        }})
        .to_string();
        let changed = flake_tarball(FLAKE);
        assert!(FetchedSources::fetch(&lock, digest(&lock), |_| Ok(changed.as_slice())).is_err());
        let mut requests = 0;
        let fetched = FetchedSources::fetch(&lock, digest(&lock), |request| {
            assert_eq!(request, url);
            requests += 1;
            Ok(archive.as_slice())
        })
        .unwrap();
        assert_eq!(requests, 1);
        let flake = format!(
            r#"{{
           {declaration}
           outputs = {{ self, systems }}: {{
               packages.x86_64-linux.default = derivation {{
                   name = systems.name;
                   system = "x86_64-linux";
                   builder = "/bin/sh";
               }};
           }};
        }}"#
        );
        let root = nar_from_files([
            ("flake.lock", lock.as_bytes(), false),
            ("flake.nix", flake.as_bytes(), false),
        ])
        .unwrap();
        let closure = fetched
            .closure(&root, &nar_hash(&root), "x86_64-linux", "default")
            .unwrap();
        // Stock Nix 2.36.0 for the derivation using the shortRev from the locked revision.
        assert_eq!(
            closure.drv_path,
            "/nix/store/hw0l0kdpqp7nrivh9qnmj4wncbhj8421-verified-0123456.drv"
        );
    }
}

mod files;
mod pinned;
mod substitute;
mod unavailable;

// FlakeSources::verify borrows each archive.
pub(super) fn borrowed<'a>(
    archives: &'a BTreeMap<String, std::borrow::Cow<'_, [u8]>>,
) -> BTreeMap<String, &'a [u8]> {
    archives
        .iter()
        .map(|(label, nar)| (label.clone(), nar.as_ref()))
        .collect()
}

// Entries as files, reopened for on-demand reads.
#[cfg(any(target_os = "linux", target_os = "macos"))]
struct FileCache(tempfile::TempDir);

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl FileCache {
    fn path(&self, hash: &str) -> std::path::PathBuf {
        self.0.path().join(hex::encode(Sha256::digest(hash)))
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl super::SourceCache for FileCache {
    fn open(&self, hash: &str) -> io::Result<Option<Box<dyn io::Read + '_>>> {
        Ok(self.open_file(hash)?.map(|file| Box::new(file) as _))
    }

    fn store(&self, hash: &str, nar: &[u8]) -> io::Result<()> {
        std::fs::write(self.path(hash), nar)
    }

    fn open_file(&self, hash: &str) -> io::Result<Option<std::fs::File>> {
        match std::fs::File::open(self.path(hash)) {
            Ok(file) => Ok(Some(file)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn reopenable_caches_keep_directory_inputs_out_of_memory() {
    let cache = FileCache(tempfile::tempdir().unwrap());
    let nar = expected_nar();
    let hash = sri(&nar);
    let lock = lock(&hash);
    let downloaded = FetchedSources::fetch_cached(&lock, digest(&lock), &cache, |url| {
        assert_eq!(url, URL);
        Ok(io::Cursor::new(github_tarball(FLAKE)))
    })
    .unwrap();
    let cached = FetchedSources::fetch_cached::<&[u8]>(&lock, digest(&lock), &cache, |_| {
        panic!("unexpected network")
    })
    .unwrap();
    assert_eq!((downloaded.downloads(), cached.downloads()), (1, 0));
    for inputs in [&downloaded, &cached] {
        assert!(inputs.nars.iter().all(|archive| !archive.is_resident()));
        assert_eq!(inputs.nar("lib").unwrap().unwrap(), nar);
        let source = inputs.source("lib").unwrap();
        assert_eq!(source.nar_hash(), hash);
        assert_eq!(source.file("flake.nix").unwrap(), FLAKE);
    }
    // Rewriting the entry after verification fails reads of bodies not
    // yet loaded instead of returning other bytes.
    let source = cached.source("other").unwrap();
    let mut tampered = nar.clone();
    let at = tampered.windows(RUN.len()).position(|w| w == RUN).unwrap();
    tampered[at] ^= 1;
    std::fs::write(cache.path(&hash), &tampered).unwrap();
    let err = source.file("bin/run").unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert!(cached.archives().is_err());
}

// Past the open-file allowance, a cache file is read into memory and closed.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn reopenable_caches_keep_a_bounded_number_of_files_open() {
    let cache = FileCache(tempfile::tempdir().unwrap());
    let other = github_tarball(b"{ outputs = _: { answer = 42; }; }\n");
    let other = jdix_store::source::nar_from_unpinned_tarball(&other, Default::default())
        .unwrap()
        .0
        .archive
        .nar()
        .unwrap()
        .into_owned();
    let nars = [expected_nar(), other];
    for nar in &nars {
        super::SourceCache::store(&cache, &sri(nar), nar).unwrap();
    }
    let lock = json!({"version": 7, "root": "root", "nodes": {
        "root": {"inputs": {"lib": "lib", "other": "other"}},
        "lib": github(&sri(&nars[0]), json!({})),
        "other": github(&sri(&nars[1]), json!({})),
    }})
    .to_string();
    // Without descriptors for open_file, a stream that needs none serves
    // the hit.
    let fetched = FetchedSources::fetch_inner::<&[u8]>(
        &lock,
        digest(&lock),
        &Exhausted(&cache),
        Accept::ARCHIVES,
        2,
        |_| panic!("unexpected network"),
    )
    .unwrap();
    assert!(fetched.nars.iter().all(PinnedArchive::is_resident));
    assert_eq!(fetched.nar("other").unwrap().unwrap(), nars[1]);
    // A file handed over with its cursor at the end reads the same.
    let at_end = AtEnd(&cache);
    for cache in [&cache as &dyn super::SourceCache, &at_end] {
        for (files, kept) in [(0, 0), (1, 1), (2, 2)] {
            let fetched = FetchedSources::fetch_inner::<&[u8]>(
                &lock,
                digest(&lock),
                cache,
                Accept::ARCHIVES,
                files,
                |_| panic!("unexpected network"),
            )
            .unwrap();
            let open = fetched.nars.iter().filter(|nar| !nar.is_resident());
            assert_eq!(open.count(), kept);
            assert_eq!(fetched.nar("lib").unwrap().unwrap(), nars[0]);
            assert_eq!(fetched.nar("other").unwrap().unwrap(), nars[1]);
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct Exhausted<'a>(&'a FileCache);

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl super::SourceCache for Exhausted<'_> {
    fn open(&self, hash: &str) -> io::Result<Option<Box<dyn io::Read + '_>>> {
        let nar = std::fs::read(self.0.path(hash))?;
        Ok(Some(Box::new(io::Cursor::new(nar))))
    }

    fn store(&self, hash: &str, nar: &[u8]) -> io::Result<()> {
        self.0.store(hash, nar)
    }

    fn open_file(&self, _: &str) -> io::Result<Option<std::fs::File>> {
        Err(io::Error::from_raw_os_error(
            rustix::io::Errno::MFILE.raw_os_error(),
        ))
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct AtEnd<'a>(&'a FileCache);

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl super::SourceCache for AtEnd<'_> {
    fn open(&self, hash: &str) -> io::Result<Option<Box<dyn io::Read + '_>>> {
        self.0.open(hash)
    }

    fn store(&self, hash: &str, nar: &[u8]) -> io::Result<()> {
        self.0.store(hash, nar)
    }

    fn open_file(&self, hash: &str) -> io::Result<Option<std::fs::File>> {
        let mut file = self.0.open_file(hash)?;
        if let Some(file) = &mut file {
            io::Seek::seek(file, io::SeekFrom::End(0))?;
        }
        Ok(file)
    }
}

// Under a descriptor limit lower than the open-file allowance, a cache open
// that fails for lack of descriptors reads a retained archive into memory,
// closes its file and retries. The limit applies to this test alone, in a
// child process.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_low_descriptor_limit_degrades_to_resident_inputs() {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
    const CHILD: &str = "MISE_PKG_TEST_LOW_NOFILE_CHILD";
    const NAME: &str = "sources::fetch::tests::a_low_descriptor_limit_degrades_to_resident_inputs";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--test-threads=1"])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let cache = FileCache(tempfile::tempdir().unwrap());
    let nars: Vec<Vec<u8>> = (0..12)
        .map(|i| {
            let flake = format!("{{ outputs = _: {{ n = {i}; }}; }}\n");
            let tarball = github_tarball(flake.as_bytes());
            jdix_store::source::nar_from_unpinned_tarball(&tarball, Default::default())
                .unwrap()
                .0
                .archive
                .nar()
                .unwrap()
                .into_owned()
        })
        .collect();
    let mut nodes = serde_json::Map::new();
    let mut inputs = serde_json::Map::new();
    for (i, nar) in nars.iter().enumerate() {
        super::SourceCache::store(&cache, &sri(nar), nar).unwrap();
        nodes.insert(format!("n{i}"), github(&sri(nar), json!({})));
        inputs.insert(format!("n{i}"), json!(format!("n{i}")));
    }
    nodes.insert("root".into(), json!({"inputs": inputs}));
    let lock = json!({"version": 7, "root": "root", "nodes": nodes}).to_string();
    // Room for four more descriptors than are open now.
    let open = std::fs::read_dir("/dev/fd").unwrap().count() as u64;
    let maximum = getrlimit(Resource::Nofile).maximum;
    let current = Some(open + 4);
    setrlimit(Resource::Nofile, Rlimit { current, maximum }).unwrap();
    let quarter = usize::try_from((open + 4) / 4).unwrap();
    assert_eq!(super::max_files(), quarter, "a quarter of the soft limit");
    let fetched = FetchedSources::fetch_inner::<&[u8]>(
        &lock,
        digest(&lock),
        &cache,
        Accept::ARCHIVES,
        64,
        |_| panic!("unexpected network"),
    )
    .unwrap();
    let retained = fetched.nars.iter().filter(|nar| !nar.is_resident()).count();
    assert!(retained < nars.len(), "{retained} files retained");
    for (i, nar) in nars.iter().enumerate() {
        assert_eq!(fetched.nar(&format!("n{i}")).unwrap().unwrap(), *nar);
    }
}

// Before starting a download under a low descriptor limit, retained cache
// hits are released into memory so the transport has free descriptors.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn download_releases_retained_cache_files_when_headroom_is_low() {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
    const CHILD: &str = "MISE_PKG_TEST_DOWNLOAD_NOFILE_CHILD";
    const NAME: &str =
        "sources::fetch::tests::download_releases_retained_cache_files_when_headroom_is_low";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--test-threads=1"])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let cache = FileCache(tempfile::tempdir().unwrap());
    let mut nodes = serde_json::Map::new();
    let mut inputs = serde_json::Map::new();
    let mut cached_nars = Vec::new();
    for i in 0..4 {
        let flake = format!("{{ outputs = _: {{ n = {i}; }}; }}\n");
        let tarball = github_tarball(flake.as_bytes());
        let nar = jdix_store::source::nar_from_unpinned_tarball(&tarball, Default::default())
            .unwrap()
            .0
            .archive
            .nar()
            .unwrap()
            .into_owned();
        super::SourceCache::store(&cache, &sri(&nar), &nar).unwrap();
        nodes.insert(format!("c{i}"), github(&sri(&nar), json!({})));
        inputs.insert(format!("c{i}"), json!(format!("c{i}")));
        cached_nars.push(nar);
    }
    let miss_tarball = github_tarball(b"{ outputs = _: { miss = true; }; }\n");
    let miss_nar = jdix_store::source::nar_from_unpinned_tarball(&miss_tarball, Default::default())
        .unwrap()
        .0
        .archive
        .nar()
        .unwrap()
        .into_owned();
    let miss_url = "https://zzz.example.com/miss.tar.gz";
    nodes.insert(
        "miss".into(),
        json!({"flake": false, "locked": {"type": "tarball", "url": miss_url, "narHash": sri(&miss_nar)}}),
    );
    inputs.insert("miss".into(), json!("miss"));
    nodes.insert("root".into(), json!({"inputs": inputs}));
    let lock = json!({"version": 7, "root": "root", "nodes": nodes}).to_string();
    // Room for the 4 retained cache files plus a single descriptor margin,
    // well below TRANSPORT_HEADROOM.
    let open = std::fs::read_dir("/dev/fd").unwrap().count() as u64;
    let maximum = getrlimit(Resource::Nofile).maximum;
    setrlimit(
        Resource::Nofile,
        Rlimit {
            current: Some(open + 5),
            maximum,
        },
    )
    .unwrap();
    let mut called = false;
    let fetched =
        FetchedSources::fetch_inner(&lock, digest(&lock), &cache, Accept::ARCHIVES, 64, |req| {
            assert_eq!(req.url, miss_url);
            called = true;
            // Verify the transport can open descriptors (all 4 retained files
            // were released to make room).
            let _fds: Vec<_> = (0..4)
                .map(|_| std::fs::File::open("/dev/null").unwrap())
                .collect();
            Ok(io::Cursor::new(miss_tarball.clone()))
        })
        .unwrap();
    assert!(called);
    assert_eq!(fetched.downloads(), 1);
    assert!(fetched.nars.iter().all(PinnedArchive::is_resident));
    for (i, nar) in cached_nars.iter().enumerate() {
        assert_eq!(fetched.nar(&format!("c{i}")).unwrap().unwrap(), *nar);
    }
    assert_eq!(fetched.nar("miss").unwrap().unwrap(), miss_nar);
}

#[test]
fn accepts_multiple_large_inputs_exceeding_400k_aggregate_entries() {
    use jdix_store::source::nar_from_files;

    const OLD_MAX_ENTRIES: usize = 400_000;
    const { assert!(MAX_ENTRIES > OLD_MAX_ENTRIES) };

    // Each input has 3,500 * 60 + 1 = 210,001 entries (under the
    // per-archive limit, but two distinct inputs + a shared alias exceed the
    // old 400k aggregate budget and old copies-divided budget).
    let suffix = "d/".repeat(58);
    let build_large = |tag: char| {
        let paths: Vec<_> = (0..3_500).map(|i| format!("{tag}{i}/{suffix}f")).collect();
        nar_from_files(
            paths
                .iter()
                .map(|path| (path.as_str(), b"".as_slice(), false)),
        )
        .unwrap()
    };
    let nar_a = build_large('a');
    let nar_b = build_large('b');
    let hash_a = sri(&nar_a);
    let hash_b = sri(&nar_b);

    let cache = MemoryCache::default();
    SourceCache::store(&cache, &hash_a, &nar_a).unwrap();
    SourceCache::store(&cache, &hash_b, &nar_b).unwrap();

    let lock = json!({
        "version": 7,
        "root": "root",
        "nodes": {
            "root": {
                "inputs": {
                    "nixpkgs": "nixpkgs",
                    "nixpkgs_2": "nixpkgs_2",
                    "nixpkgs_shared": "nixpkgs_shared"
                }
            },
            "nixpkgs": {
                "flake": false,
                "locked": {
                    "type": "tarball",
                    "url": "https://example.invalid/nixpkgs-a.tar.gz",
                    "narHash": hash_a
                }
            },
            "nixpkgs_shared": {
                "flake": false,
                "locked": {
                    "type": "tarball",
                    "url": "https://example.invalid/nixpkgs-a.tar.gz",
                    "narHash": hash_a
                }
            },
            "nixpkgs_2": {
                "flake": false,
                "locked": {
                    "type": "tarball",
                    "url": "https://example.invalid/nixpkgs-b.tar.gz",
                    "narHash": hash_b
                }
            }
        }
    })
    .to_string();

    let fetched = FetchedSources::fetch_with(&lock, digest(&lock), &cache, |_| {
        Err::<io::Empty, _>(io::Error::other("unexpected network fetch"))
    })
    .unwrap();
    assert_eq!(fetched.downloads(), 0);
    assert_eq!(fetched.nar("nixpkgs").unwrap().unwrap(), nar_a);
    assert_eq!(fetched.nar("nixpkgs_shared").unwrap().unwrap(), nar_a);
    assert_eq!(fetched.nar("nixpkgs_2").unwrap().unwrap(), nar_b);
}

#[test]
fn input_limits_cap_each_archive_while_allowing_aggregate_budget() {
    let per_archive = TarballLimits {
        nar_bytes: LargeSource::MAX_NAR,
        entries: 1_000_000,
    };
    const { assert!(MAX_ENTRIES == 2_000_000) };

    // First input from the full aggregate budget is still clamped to the
    // per-archive cap (so git pack parsing and tree serialization cannot
    // exceed 1,000,000 entries for a single input).
    assert_eq!(
        Budget::new(MAX_NAR_BYTES, MAX_ENTRIES).limits(1),
        per_archive
    );
    // Two labels sharing a pin still fit under the per-archive cap when the
    // aggregate budget has room.
    assert_eq!(
        Budget::new(MAX_NAR_BYTES, MAX_ENTRIES).limits(2),
        per_archive
    );
    // Enough shared copies divide the aggregate budget below the per-archive
    // cap.
    assert_eq!(
        Budget::new(MAX_NAR_BYTES, MAX_ENTRIES).limits(6).entries,
        MAX_ENTRIES / 6
    );

    // Remaining aggregate budget after earlier inputs still bounds later ones.
    let remaining_nar = 200 << 20;
    let remaining_entries = 250_000;
    assert_eq!(
        Budget::new(remaining_nar, remaining_entries).limits(1),
        TarballLimits {
            nar_bytes: remaining_nar,
            entries: remaining_entries,
        }
    );
    assert_eq!(
        Budget::new(remaining_nar, remaining_entries).limits(2),
        TarballLimits {
            nar_bytes: remaining_nar / 2,
            entries: remaining_entries / 2,
        }
    );
}

#[test]
fn no_error_shows_the_secret_in_the_url_of_an_input() {
    for url in [
        "https://h.example/a.tar.gz?token=SECRET",
        "https://user:SECRET@h.example/a.tar.gz",
        "https://user:pa/SECRET@h.example/a.tar.gz",
        "http://h.example/a.tar.gz?token=SECRET",
    ] {
        for kind in ["tarball", "file", "git"] {
            let lock = json!({"version": 7, "root": "root", "nodes": {
                "root": {"inputs": {"src": "src"}},
                "src": {"locked": {"type": kind, "url": url, "rev": REV, "narHash": sri(b"x")}},
            }})
            .to_string();
            let error = FetchedSources::fetch(&lock, digest(&lock), |url| -> io::Result<&[u8]> {
                Err(io::Error::other(format!("cannot GET {url}")))
            })
            .err()
            .unwrap();
            let shown = format!("{error} {error:?}");
            assert!(!shown.contains("SECRET"), "{shown}");
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod damaged;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod spool;
