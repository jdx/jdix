//! Fetches a local flake's code locks itself, through LockedFetches with an
//! in-memory cache and a synthetic transport.
#![cfg(any(target_os = "linux", target_os = "macos"))]
use flate2::{Compression, write::GzEncoder};
use jdix_nix_build::{
    FlakeClosure, Installable, LocalFlake, LockedFetch, LockedFetchPolicy, LockedFetches, Request,
    SourceCache,
};
use jdix_store::source::{LargeSource, TarballLimits, nar_from_unpinned_tarball};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Cursor, Read, Write};
use std::sync::Mutex;

const REV: &str = "0123456789abcdef0123456789abcdef01234567";
const TARBALL: &str = "https://example.com/data.tar.gz";
const MODIFIED: u64 = 1_700_000_000;

#[derive(Default)]
struct Cache {
    nars: Mutex<BTreeMap<String, Vec<u8>>>,
    records: Mutex<BTreeMap<String, String>>,
}

impl SourceCache for Cache {
    fn open(&self, nar_hash: &str) -> io::Result<Option<Box<dyn Read + '_>>> {
        let nar = self.nars.lock().unwrap().get(nar_hash).cloned();
        Ok(nar.map(|nar| Box::new(Cursor::new(nar)) as Box<dyn Read>))
    }

    fn store(&self, nar_hash: &str, nar: &[u8]) -> io::Result<()> {
        self.nars
            .lock()
            .unwrap()
            .insert(nar_hash.into(), nar.into());
        Ok(())
    }

    fn open_record(&self, key: &str) -> io::Result<Option<String>> {
        Ok(self.records.lock().unwrap().get(key).cloned())
    }

    fn store_record(&self, key: &str, record: &str) -> io::Result<()> {
        // The first record wins, as the trait requires.
        self.records
            .lock()
            .unwrap()
            .entry(key.into())
            .or_insert_with(|| record.into());
        Ok(())
    }
}

fn tarball(top: &str, files: &[(&str, &str)]) -> Vec<u8> {
    let mut tar = tar::Builder::new(Vec::new());
    for (path, text) in files {
        let mut header = tar::Header::new_ustar();
        header.set_path(format!("{top}/{path}")).unwrap();
        header.set_mode(0o644);
        header.set_size(text.len() as u64);
        header.set_mtime(MODIFIED);
        header.set_cksum();
        tar.append(&header, text.as_bytes()).unwrap();
    }
    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
    gz.write_all(&tar.into_inner().unwrap()).unwrap();
    gz.finish().unwrap()
}

struct Served {
    github: Vec<u8>,
    data: Vec<u8>,
    github_hash: String,
    data_hash: String,
}

fn served() -> Served {
    let github = tarball(
        &format!("lib-{REV}"),
        &[("default.nix", r#"{ greeting = "hello"; }"#)],
    );
    let data = tarball("data", &[("value.txt", "42")]);
    let hash = |archive: &[u8]| {
        nar_from_unpinned_tarball(archive, TarballLimits::default())
            .unwrap()
            .1
    };
    Served {
        github_hash: hash(&github),
        data_hash: hash(&data),
        github,
        data,
    }
}

fn flake(data_hash: &str) -> String {
    format!(
        r#"{{
        outputs = {{ self }}: {{
            packages.x86_64-linux.default = let
                lib = builtins.fetchTree {{
                    type = "github"; owner = "example"; repo = "lib"; rev = "{REV}";
                }};
                data = builtins.fetchTarball {{ url = "{TARBALL}"; sha256 = "{data_hash}"; }};
                unused = builtins.fetchTarball {{ url = "https://example.com/unused.tar.gz";
                    sha256 = "{data_hash}"; }};
            in derivation {{
                name = "fetched-${{(import lib).greeting}}-${{builtins.readFile "${{data}}/value.txt"}}";
                builder = "/bin/sh"; system = "x86_64-linux";
                inherit lib data;
                renamed = builtins.path {{ path = data; name = "renamed"; }};
                modified = toString lib.lastModified;
            }};
        }};
    }}"#
    )
}

fn snapshot(flake: &str) -> (tempfile::TempDir, LocalFlake) {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("flake.nix"), flake).unwrap();
    let root = LocalFlake::snapshot(dir.path(), |_| true).unwrap();
    (dir, root)
}

fn offline(request: &Request<'_>) -> io::Result<Cursor<Vec<u8>>> {
    Err(io::Error::other(format!("offline: {}", request.url)))
}

fn resolve(
    root: &LocalFlake,
    fetches: &LockedFetches<'_, impl FnMut(&Request<'_>) -> io::Result<Cursor<Vec<u8>>> + Send>,
) -> Result<FlakeClosure, String> {
    let inputs = root
        .fetch(|_: &str| -> io::Result<io::Empty> { panic!("no inputs") })
        .unwrap();
    root.resolve_installable_with_fetches(
        &inputs,
        "x86_64-linux",
        Installable::Package("default"),
        fetches,
    )
    .map(|resolved| resolved.closure)
    .map_err(|err| err.to_string())
}

fn source_path(nar: &[u8], hash: &str) -> String {
    LargeSource::verify(nar, hash)
        .unwrap()
        .source_path()
        .unwrap()
}

#[test]
fn forced_fetches_download_once_then_resolve_offline_from_the_cache() {
    let served = served();
    let (_dir, root) = snapshot(&flake(&served.data_hash));
    let cache = Cache::default();
    let requests = Mutex::new(Vec::new());
    let online = LockedFetches::new(
        &cache,
        LockedFetchPolicy::default(),
        |request: &Request<'_>| {
            requests.lock().unwrap().push(request.url.to_owned());
            let body = match request.url {
                TARBALL => served.data.clone(),
                url if url.ends_with(&format!("/example/lib/archive/{REV}.tar.gz")) => {
                    served.github.clone()
                }
                url => panic!("unexpected request {url}"),
            };
            Ok(Cursor::new(body))
        },
    );
    let closure = resolve(&root, &online).unwrap();
    // Derivation attributes are forced in name order: data, then lib.
    assert_eq!(
        *requests.lock().unwrap(),
        [
            TARBALL.to_owned(),
            format!("https://github.com/example/lib/archive/{REV}.tar.gz"),
        ]
    );
    assert_eq!(online.downloads(), 2);
    let env = &closure.derivations[&closure.drv_path].json["env"];
    assert_eq!(env["name"], "fetched-hello-42");
    assert_eq!(env["modified"], MODIFIED.to_string());
    let nars: Vec<_> = online.fetched().collect();
    assert_eq!(
        nars.iter()
            .map(|(request, _)| (*request).clone())
            .collect::<Vec<_>>(),
        [
            LockedFetch::Tarball {
                url: TARBALL.into(),
                nar_hash: served.data_hash.clone(),
            },
            LockedFetch::GitHub {
                owner: "example".into(),
                repo: "lib".into(),
                rev: REV.into(),
                nar_hash: None,
            },
        ]
    );
    let data = source_path(nars[0].1, &served.data_hash);
    let lib = source_path(nars[1].1, &served.github_hash);
    assert_eq!(env["lib"], lib);
    assert_eq!(env["data"], data);
    // A whole fetched tree copied under another name keeps its NAR.
    let renamed = env["renamed"].as_str().unwrap().to_owned();
    assert!(renamed.ends_with("-renamed"), "{renamed}");
    let planned = online.plan_sources(&closure).unwrap();
    assert_eq!(planned.len(), 3);
    assert_eq!(planned[&data], nars[0].1);
    assert_eq!(planned[&lib], nars[1].1);
    assert_eq!(planned[&renamed], nars[0].1);
    // A second evaluation reads the same identities from the cache alone.
    let cached = LockedFetches::new(&cache, LockedFetchPolicy::default(), offline);
    let again = resolve(&root, &cached).unwrap();
    assert_eq!(again.drv_path, closure.drv_path);
    assert_eq!(cached.downloads(), 0);
}

#[test]
fn wrong_content_policy_and_transport_failures_fail_closed() {
    let served = served();
    let (_dir, root) = snapshot(&flake(&served.data_hash));
    // The tarball URL serves other bytes than its pinned hash.
    let cache = Cache::default();
    let tampered = LockedFetches::new(
        &cache,
        LockedFetchPolicy::default(),
        |request: &Request<'_>| {
            Ok(Cursor::new(if request.url == TARBALL {
                tarball("data", &[("value.txt", "43")])
            } else {
                served.github.clone()
            }))
        },
    );
    let err = resolve(&root, &tampered).unwrap_err();
    assert!(err.contains(TARBALL), "{err}");
    assert!(
        !cache
            .records
            .lock()
            .unwrap()
            .keys()
            .any(|k| k.contains(TARBALL))
    );
    // A cached record must agree with the request's own hash.
    let cache = Cache::default();
    cache
        .store_record(
            &format!("locked-fetch-v2 {TARBALL} {}", served.data_hash),
            &format!(r#"{{"narHash":"{}","lastModified":1}}"#, served.github_hash),
        )
        .unwrap();
    let mismatched = LockedFetches::new(&cache, LockedFetchPolicy::default(), offline);
    let err = resolve(&root, &mismatched).unwrap_err();
    assert!(err.contains("cached record"), "{err}");
    // Without the policy, an unhashed GitHub commit is refused unfetched.
    let policy = LockedFetchPolicy {
        github_revisions: false,
        ..LockedFetchPolicy::default()
    };
    let cache = Cache::default();
    let data = served.data.clone();
    let refused = LockedFetches::new(&cache, policy, move |_: &Request<'_>| {
        Ok(Cursor::new(data.clone()))
    });
    let err = resolve(&root, &refused).unwrap_err();
    assert!(err.contains("without narHash"), "{err}");
    assert_eq!(refused.downloads(), 1);
    // A transport failure is final.
    let empty = Cache::default();
    let failing = LockedFetches::new(&empty, LockedFetchPolicy::default(), offline);
    let err = resolve(&root, &failing).unwrap_err();
    assert!(err.contains("offline"), "{err}");
    // A failed attempt spends the allowance, so reuse cannot retry forever.
    let once = LockedFetchPolicy {
        fetches: 1,
        ..LockedFetchPolicy::default()
    };
    let failing = LockedFetches::new(&empty, once, offline);
    assert!(resolve(&root, &failing).unwrap_err().contains("offline"));
    let err = resolve(&root, &failing).unwrap_err();
    assert!(err.contains("too many locked fetches"), "{err}");
}

#[test]
fn unlocked_fetches_fail_as_in_pure_nix_without_a_request() {
    let (_dir, root) = snapshot(
        r#"{ outputs = { self }: { packages.x86_64-linux.default =
            builtins.fetchTarball "https://example.com/data.tar.gz"; }; }"#,
    );
    let cache = Cache::default();
    let fetches = LockedFetches::new(&cache, LockedFetchPolicy::default(), offline);
    let err = resolve(&root, &fetches).unwrap_err();
    assert!(
        err.contains("in pure evaluation mode, 'fetchTarball' requires a 'sha256' argument"),
        "{err}"
    );
    assert_eq!(fetches.fetched().count(), 0);
}

#[test]
fn a_concurrent_fetch_adopts_the_record_published_first() {
    // Another process published the record but its NAR is not visible yet:
    // this one downloads, keeps that record and uses its time.
    let served = served();
    let (_dir, root) = snapshot(&flake(&served.data_hash));
    let cache = Cache::default();
    let key = format!("locked-fetch-v2 github:example/lib/{REV} -");
    let first = format!(r#"{{"narHash":"{}","lastModified":7}}"#, served.github_hash);
    cache.store_record(&key, &first).unwrap();
    let fetches = LockedFetches::new(
        &cache,
        LockedFetchPolicy::default(),
        |request: &Request<'_>| {
            Ok(Cursor::new(if request.url == TARBALL {
                served.data.clone()
            } else {
                served.github.clone()
            }))
        },
    );
    let closure = resolve(&root, &fetches).unwrap();
    assert_eq!(fetches.downloads(), 2);
    let env = &closure.derivations[&closure.drv_path].json["env"];
    assert_eq!(env["modified"], "7");
    assert_eq!(cache.records.lock().unwrap()[&key], first);
}

#[test]
fn files_and_named_tarballs_download_once_then_resolve_offline() {
    // Nix 2.36.0 gives this file `narHash` and path, unpacked or not.
    const FILE: &str = "https://example.com/tree-sitter.json";
    const FILE_BODY: &str = r#"{"metadata":{"version":"4.2.0"}}"#;
    const FILE_HASH: &str = "sha256-QMeo4s//veIq3I4siKqBWPU617n+nsMXGUwDX6LNG28=";
    const FILE_SOURCE: &str = "/nix/store/zy58wyq3dg4hl4i8dpd4hbfgvmzgah8i-source";
    let served = served();
    let (_dir, root) = snapshot(&format!(
        r#"{{
        outputs = {{ self }}: {{
            packages.x86_64-linux.default = let
                file = builtins.fetchTree {{ type = "file"; url = "{FILE}"; narHash = "{FILE_HASH}"; }};
                data = builtins.fetchTarball {{ url = "{TARBALL}"; sha256 = "{}"; name = "data"; }};
            in derivation {{
                name = "v${{(builtins.fromJSON (builtins.readFile file)).metadata.version}}";
                builder = "/bin/sh"; system = "x86_64-linux";
                inherit data;
                file = file.outPath;
                value = builtins.readFile "${{data}}/value.txt";
            }};
        }};
    }}"#,
        served.data_hash
    ));
    let cache = Cache::default();
    let body = Mutex::new(FILE_BODY.to_owned());
    let transport = |request: &Request<'_>| {
        Ok(Cursor::new(match request.url {
            TARBALL => served.data.clone(),
            FILE => body.lock().unwrap().clone().into_bytes(),
            url => panic!("unexpected request {url}"),
        }))
    };
    // Other bytes at the file URL fail closed and are not cached.
    *body.lock().unwrap() = "{}".into();
    let tampered = LockedFetches::new(&cache, LockedFetchPolicy::default(), transport);
    let err = resolve(&root, &tampered).unwrap_err();
    assert!(err.contains(&format!("file+{FILE}")), "{err}");
    assert!(cache.nars.lock().unwrap().get(FILE_HASH).is_none());
    *body.lock().unwrap() = FILE_BODY.into();
    let online = LockedFetches::new(&cache, LockedFetchPolicy::default(), transport);
    let closure = resolve(&root, &online).unwrap();
    // The tarball, forced first, was already cached by the failed run.
    assert_eq!(online.downloads(), 1);
    let env = &closure.derivations[&closure.drv_path].json["env"];
    assert_eq!(env["name"], "v4.2.0");
    assert_eq!(env["value"], "42");
    assert_eq!(env["file"], FILE_SOURCE);
    let data = env["data"].as_str().unwrap().to_owned();
    assert!(data.ends_with("-data"), "{data}");
    let nars: BTreeMap<_, _> = online.fetched().collect();
    let file_request = LockedFetch::File {
        url: FILE.into(),
        nar_hash: FILE_HASH.into(),
    };
    let data_request = LockedFetch::Tarball {
        url: TARBALL.into(),
        nar_hash: served.data_hash.clone(),
    };
    let planned = online.plan_sources(&closure).unwrap();
    assert_eq!(
        planned,
        BTreeMap::from([
            (FILE_SOURCE.to_owned(), nars[&file_request]),
            (data.clone(), nars[&data_request]),
        ])
    );
    // A warm evaluation reads both from the cache, without the network.
    let cached = LockedFetches::new(&cache, LockedFetchPolicy::default(), offline);
    let again = resolve(&root, &cached).unwrap();
    assert_eq!(again.drv_path, closure.drv_path);
    assert_eq!(cached.downloads(), 0);
    assert_eq!(cached.plan_sources(&again).unwrap().len(), 2);
}

#[test]
fn subpath_and_filtered_copies_of_fetched_trees_are_exported() {
    let data = tarball(
        "data",
        &[
            ("keep.txt", "kept"),
            ("drop.txt", "dropped"),
            ("sub/nested.txt", "inside"),
        ],
    );
    let data_hash = nar_from_unpinned_tarball(&data, TarballLimits::default())
        .unwrap()
        .1;
    let flake = format!(
        r#"{{
  outputs = {{ self }}: let
    data = builtins.fetchTarball {{
      url = "{TARBALL}";
      sha256 = "{data_hash}";
    }};
    sub = builtins.path {{
      path = data + "/sub";
      name = "sub-copy";
    }};
    unnamedSub = builtins.path {{
      path = data + "/sub";
    }};
    filtered = builtins.path {{
      path = data;
      name = "filtered-copy";
      filter = path: _: builtins.baseNameOf path != "drop.txt";
    }};
  in {{
    packages.x86_64-linux.default = derivation {{
      name = "copies";
      system = "x86_64-linux";
      builder = "/bin/sh";
      inherit sub unnamedSub filtered;
    }};
  }};
}}"#
    );
    let (_dir, root) = snapshot(&flake);
    let cache = Cache::default();
    let online = LockedFetches::new(
        &cache,
        LockedFetchPolicy::default(),
        |request: &Request<'_>| {
            assert_eq!(request.url, TARBALL);
            Ok(Cursor::new(data.clone()))
        },
    );
    let closure = resolve(&root, &online).unwrap();
    let env = &closure.derivations[&closure.drv_path].json["env"];
    let sub = env["sub"].as_str().unwrap();
    let unnamed_sub = env["unnamedSub"].as_str().unwrap();
    let filtered = env["filtered"].as_str().unwrap();
    assert!(sub.ends_with("-sub-copy"), "{sub}");
    assert!(unnamed_sub.ends_with("-sub"), "{unnamed_sub}");
    assert!(filtered.ends_with("-filtered-copy"), "{filtered}");

    let nars: BTreeMap<_, _> = online.fetched().collect();
    let data_request = LockedFetch::Tarball {
        url: TARBALL.into(),
        nar_hash: data_hash.clone(),
    };
    let source = LargeSource::verify(nars[&data_request], &data_hash).unwrap();
    let expected_sub = source
        .copied_nar_metered("sub", |_| Ok(()))
        .unwrap()
        .unwrap();
    let (expected_filtered_path, expected_filtered) = source
        .filtered_path("", "filtered-copy", |child, _, _| Ok(child != b"drop.txt"))
        .unwrap();

    assert_eq!(filtered, expected_filtered_path);
    assert_eq!(closure.generated_sources.get(sub), Some(&expected_sub));
    assert_eq!(
        closure.generated_sources.get(unnamed_sub),
        Some(&expected_sub)
    );
    assert_eq!(
        closure.generated_sources.get(filtered),
        Some(&expected_filtered)
    );
}

#[test]
fn fetchurl_downloads_caches_plans_and_installs_flat_file() {
    use jdix_store::derivation::FixedHash;
    use sha2::{Digest, Sha256};

    const FILE: &str = "https://example.com/tree-sitter.json";
    const FILE_BODY: &str = r#"{"metadata":{"version":"4.2.0"}}"#;

    let flat_digest: [u8; 32] = Sha256::digest(FILE_BODY.as_bytes()).into();
    let flat_sri = FixedHash::Flat(flat_digest).encode("sri").unwrap();
    let expected_path = jdix_store::identity::flat("tree-sitter.json", flat_digest).unwrap();
    let (_dir, root) = snapshot(&format!(
        r#"{{
  outputs = {{ self }}: let
    file = builtins.fetchurl {{
      url = "{FILE}";
      sha256 = "{flat_sri}";
    }};
    version = (builtins.fromJSON (builtins.readFile file)).metadata.version;
  in {{
    packages.x86_64-linux.default = derivation {{
      name = "url-${{version}}";
      builder = "/bin/sh";
      system = "x86_64-linux";
      inherit file;
    }};
  }};
}}"#
    ));

    let cache = Cache::default();
    let body = Mutex::new(FILE_BODY.to_owned());
    let transport = |request: &Request<'_>| {
        assert_eq!(request.url, FILE);
        Ok(Cursor::new(body.lock().unwrap().clone().into_bytes()))
    };

    // Tampered bytes fail closed and are never cached.
    *body.lock().unwrap() = "{}".into();
    let tampered = LockedFetches::new(&cache, LockedFetchPolicy::default(), transport);
    let err = resolve(&root, &tampered).unwrap_err();
    assert!(err.contains(&format!("url+{FILE}")), "{err}");
    assert!(cache.nars.lock().unwrap().is_empty());

    // Valid bytes download, verify, cache, and plan under the flat store path.
    *body.lock().unwrap() = FILE_BODY.into();
    let online = LockedFetches::new(&cache, LockedFetchPolicy::default(), transport);
    let closure = resolve(&root, &online).unwrap();
    assert_eq!(online.downloads(), 1);
    let env = &closure.derivations[&closure.drv_path].json["env"];
    assert_eq!(env["name"], "url-4.2.0");
    assert_eq!(env["file"], expected_path);
    let request = LockedFetch::Url {
        url: FILE.into(),
        sha256: flat_sri.clone(),
    };
    let nars: BTreeMap<_, _> = online.fetched().collect();
    let planned = online.plan_sources(&closure).unwrap();
    assert_eq!(
        planned,
        BTreeMap::from([(expected_path.clone(), nars[&request])])
    );

    // Installing the planned source into a private store succeeds and matches the raw bytes.
    let store = tempfile::tempdir().unwrap();
    let store_path = store.path().canonicalize().unwrap().join("store");
    std::fs::create_dir(&store_path).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&store_path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let installed =
        jdix_store::install_source(&store_path, &expected_path, planned[&expected_path]).unwrap();
    assert_eq!(
        std::fs::read(&installed.path).unwrap(),
        FILE_BODY.as_bytes()
    );

    // Warm evaluation hits the cache without network access.
    let cached = LockedFetches::new(&cache, LockedFetchPolicy::default(), offline);
    let again = resolve(&root, &cached).unwrap();
    assert_eq!(again.drv_path, closure.drv_path);
    assert_eq!(cached.downloads(), 0);
    assert_eq!(cached.plan_sources(&again).unwrap(), planned);
}

#[test]
fn a_damaged_tree_in_the_cache_is_fetched_again() {
    let served = served();
    let (_dir, root) = snapshot(&flake(&served.data_hash));
    let transport = |request: &Request<'_>| {
        Ok(Cursor::new(match request.url {
            TARBALL => served.data.clone(),
            _ => served.github.clone(),
        }))
    };
    let cache = Cache::default();
    let first = LockedFetches::new(&cache, LockedFetchPolicy::default(), transport);
    let expected = resolve(&root, &first).unwrap().drv_path;
    let good = cache.nars.lock().unwrap().clone();
    let records = cache.records.lock().unwrap().clone();
    // The commit has no hash in the flake, only in its record.
    for hash in [&served.data_hash, &served.github_hash] {
        let spoil = || {
            let mut nars = cache.nars.lock().unwrap();
            let nar = nars.get_mut(hash).unwrap();
            nar[good[hash].len() / 2] ^= 1;
        };
        spoil();
        let bad = cache.nars.lock().unwrap()[hash].clone();
        let err = resolve(
            &root,
            &LockedFetches::new(&cache, LockedFetchPolicy::default(), offline),
        )
        .unwrap_err();
        assert!(
            err.contains("offline: ") && err.contains("the cached copy is damaged"),
            "{err}"
        );
        // Other contents are refused.
        let other = |_: &Request<'_>| Ok(Cursor::new(tarball("top", &[("default.nix", "{ }")])));
        let err = resolve(
            &root,
            &LockedFetches::new(&cache, LockedFetchPolicy::default(), other),
        )
        .unwrap_err();
        assert!(
            err.contains("it was fetched because the cached copy is damaged"),
            "{err}"
        );
        assert_eq!(cache.nars.lock().unwrap()[hash], bad);
        assert_eq!(cache.nars.lock().unwrap().len(), good.len());

        let again = LockedFetches::new(&cache, LockedFetchPolicy::default(), transport);
        assert_eq!(resolve(&root, &again).unwrap().drv_path, expected);
        assert_eq!(again.downloads(), 1);
        assert_eq!(*cache.nars.lock().unwrap(), good);
        assert_eq!(*cache.records.lock().unwrap(), records);
    }
}

#[test]
fn local_flake_suggestions_are_those_of_the_last_evaluation() {
    let (_dir, root) = snapshot(
        r#"{ outputs = _: let
          sets = { x86_64-linux = { hello = 1; }; aarch64-linux = { }; };
          get = system: { default = sets.${system}.helllo; };
        in { packages.x86_64-linux = get "x86_64-linux"; packages.aarch64-linux = get "aarch64-linux"; }; }"#,
    );
    let inputs = root
        .fetch(|_: &str| -> io::Result<io::Empty> { panic!("no inputs") })
        .unwrap();
    let ask = |root: &LocalFlake, system: &str, name: &str| {
        let package = Installable::Package(name);
        let error = root
            .resolve_installable(&inputs, system, package)
            .unwrap_err();
        let said = root.suggestion(&error).map(|s| s.to_string());
        (error.to_string(), said)
    };
    let hello = Some("did you mean hello?".to_owned());
    let other = root.clone();
    let mut texts = Vec::new();
    for (root, system, expected) in [
        (&root, "aarch64-linux", None),
        (&root, "x86_64-linux", hello.clone()),
        (&root, "aarch64-linux", None),
        (&other, "x86_64-linux", hello.clone()),
        (&root, "aarch64-linux", None),
    ] {
        let (text, said) = ask(root, system, "default");
        assert_eq!(said, expected, "{system}: {text}");
        texts.push(text);
    }
    texts.dedup();
    assert_eq!(texts.len(), 1, "the errors read the same: {texts:?}");
    let (_, said) = ask(&root, "x86_64-linux", "defalt");
    assert_eq!(said.as_deref(), Some("did you mean default?"));
}
