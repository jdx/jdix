//! `builtin:fetchurl` and `builtin:unpack-channel`, which are part of Nix and
//! have no program that could run. The hashes of unpacked archives are what
//! Nix 2.36.0 made of the same archives.
use super::*;
use jdix_nix_build::{DerivationImports, Installable, LocalFlake, LocalObject};
use sha2::Sha512;
use std::io::{Read, Write};

const URL: &str = "https://go.invalid/go.src.tar.gz";

struct Flake {
    _dir: tempfile::TempDir,
    root: LocalFlake,
}

/// A flake with the packages `fetched`, `channel` that unpacks it as `ch`, and
/// `imports`, whose name is read from the unpacked archive. `fetch` and
/// `unpack` are Nix attributes that replace the usual ones.
fn flake(fetch: &str, unpack: &str) -> Flake {
    let text = r#"{
      outputs = { self }: let
        fetched = derivation ({ name = "go"; builder = "builtin:fetchurl"; system = "builtin"; } // { FETCH });
        channel = derivation ({
          name = "go"; builder = "builtin:unpack-channel"; system = "builtin";
          src = fetched; channelName = "ch";
        } // { UNPACK });
      in {
        packages.SYSTEM = {
          inherit fetched channel;
          imports = derivation {
            name = builtins.readFile "${channel}/ch/name";
            system = "SYSTEM"; builder = "/never";
          };
        };
      };
    }"#
    .replace("SYSTEM", &system())
    .replace("UNPACK", unpack)
    .replace("FETCH", fetch);
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("flake.nix"), text).unwrap();
    let root = LocalFlake::snapshot(dir.path(), |_| true).unwrap();
    Flake { _dir: dir, root }
}

fn system() -> String {
    format!("{}-{OS}", std::env::consts::ARCH)
}

impl Flake {
    fn closure(&self, name: &str) -> FlakeClosure {
        let sources = self.root.fetch::<io::Empty>(|_| panic!("no inputs"));
        self.root
            .closure(&sources.unwrap(), &system(), name)
            .unwrap()
    }
}

/// The attributes for a download of `url` with a flat or recursive hash.
fn pinned(url: &str, mode: &str, digest: &[u8]) -> String {
    let hash = BASE64_STANDARD.encode(digest);
    let algo = format!("sha{}", digest.len() * 8);
    format!(
        r#"url = "{url}"; outputHashMode = "{mode}"; outputHashAlgo = "{algo}"; outputHash = "{algo}-{hash}";"#
    )
}

fn flat(contents: &[u8]) -> String {
    pinned(URL, "flat", &Sha256::digest(contents))
}

/// The root output of a plan: its NAR hash, and what was asked of upstream.
type Outcome = Result<(String, Vec<String>), String>;

fn with_closure_plan(closure: &FlakeClosure, body: &[u8], builders: bool) -> Outcome {
    let (dirs, cache) = (Dirs::new(), FakeCache::new());
    let upstream = Upstream::new(URL, body);
    let mut options = ClosureOptions::new();
    if builders {
        options = options.with_fixed_builders();
    }
    let outcome = ClosurePlan::new(
        closure,
        Some("out"),
        &cache.client(),
        dirs.build_dirs(),
        options,
        |key| cache.fetch(key),
    )
    .and_then(|plan| {
        assert!(plan.network_builds().is_empty());
        plan.execute_trusted(
            &mut BuildCache::default(),
            |url| upstream.get(url),
            &dirs.prefix,
            &dirs.prefix,
        )
    });
    match outcome {
        Ok(report) => {
            let root = &report.relocation.objects[0].source;
            assert_eq!(root.store_path, closure.outputs()["out"]);
            Ok((root.nar_hash.clone(), upstream.requested()))
        }
        Err(error) => {
            // Nothing is left behind.
            let left = dirs.builds.read_dir().unwrap().flatten();
            let left: Vec<_> = left.map(|entry| entry.file_name()).collect();
            assert!(left.len() <= 1, "{left:?}");
            assert_eq!(dirs.prefix.read_dir().unwrap().count(), 0);
            Err(error.to_string())
        }
    }
}

fn with_build_graph(closure: &FlakeClosure, body: &[u8]) -> Outcome {
    let dirs = Dirs::new();
    let upstream = Upstream::new(URL, body);
    let root = base(&closure.drv_path);
    let document = serde_json::to_vec(&document(closure)).unwrap();
    BuildGraph::from_json(&document, root, &dirs.builds, &StoreInputs::default())
        .and_then(|graph| {
            let mut fetcher = Fetcher::new(|url: &str| upstream.get(url));
            let mut cache = BuildCache::default();
            let mut outputs = graph.execute_trusted_with_fetcher(&mut cache, &mut fetcher)?;
            let object = outputs.remove("out").unwrap().object;
            // A second run takes the receipts and downloads nothing.
            let again = graph.execute_trusted(&mut cache)?;
            assert_eq!(again["out"].object, object);
            assert!(object.references.is_empty());
            Ok(object)
        })
        .map(|object: LocalObject| {
            assert_eq!(object.store_path, closure.outputs()["out"]);
            (object.nar_hash, upstream.requested())
        })
        .map_err(|error| error.to_string())
}

fn document(closure: &FlakeClosure) -> Value {
    let derivations = closure.derivations.iter();
    let derivations: serde_json::Map<_, _> = derivations
        .map(|(drv, derivation)| (base(drv).to_owned(), derivation.json.clone()))
        .collect();
    json!({ "version": 4, "derivations": derivations })
}

/// Both kinds of plan have to agree.
fn realize(closure: &FlakeClosure, body: &[u8]) -> Outcome {
    let graph = with_build_graph(closure, body);
    for builders in [false, true] {
        let plan = with_closure_plan(closure, body, builders);
        match (&plan, &graph) {
            (Ok(plan), Ok(graph)) => assert_eq!(plan, graph),
            (Err(_), Err(_)) => {}
            _ => panic!("{plan:?} but {graph:?}"),
        }
        plan?;
    }
    graph
}

fn sri(hash: &str) -> String {
    let digest = hash.strip_prefix("sha256-").unwrap();
    format!("sha256:{}", nix32(&BASE64_STANDARD.decode(digest).unwrap()))
}

fn nar_of(node: &Node) -> Vec<u8> {
    let mut nar = Vec::new();
    token(&mut nar, b"nix-archive-1");
    encode(&mut nar, node);
    nar
}

fn xz(bytes: &[u8]) -> Vec<u8> {
    let options = lzma_rust2::XzOptions::with_preset(1);
    let mut writer = lzma_rust2::XzWriter::new(Vec::new(), options).unwrap();
    writer.write_all(bytes).unwrap();
    writer.finish().unwrap()
}

/// A tar archive of (path, kind, mode, contents or link target).
fn tar(entries: &[(&str, tar::EntryType, u32, &str)]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for (path, kind, mode, text) in entries {
        let mut header = tar::Header::new_gnu();
        // The checked setters refuse `..`.
        let name = &mut header.as_gnu_mut().unwrap().name;
        name[..path.len()].copy_from_slice(path.as_bytes());
        header.set_entry_type(*kind);
        header.set_mode(*mode);
        let link = matches!(kind, tar::EntryType::Symlink | tar::EntryType::Link);
        let body = if link { "" } else { *text };
        if link {
            header.set_link_name_literal(text).unwrap();
        }
        header.set_size(body.len() as u64);
        header.set_cksum();
        builder.append(&header, body.as_bytes()).unwrap();
    }
    builder.into_inner().unwrap()
}

fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(bytes).unwrap();
    encoder.finish().unwrap()
}

const DIR: tar::EntryType = tar::EntryType::Directory;
const FILE: tar::EntryType = tar::EntryType::Regular;
const LINK: tar::EntryType = tar::EntryType::Symlink;
const HARD: tar::EntryType = tar::EntryType::Link;

fn plain() -> Vec<u8> {
    tar(&[
        ("top", DIR, 0o755, ""),
        ("top/a", FILE, 0o644, "a\n"),
        ("top/x", FILE, 0o755, "#!/bin/sh\n"),
        ("top/s", DIR, 0o755, ""),
        ("top/s/l", LINK, 0o644, "../a"),
        ("top/empty", DIR, 0o755, ""),
    ])
}

#[test]
fn fetchurl_downloads_the_one_url_of_a_flat_hash() {
    let body = b"synthetic archive\n";
    let expected = node_nar_hash(&Node::File(body.to_vec(), false));
    let sha512 = pinned(URL, "flat", &Sha512::digest(body));
    let cases = [
        flat(body),
        sha512,
        // Nix doesn't read this. A host that only it names is never asked.
        format!(
            r#"{} urls = "https://other.invalid/x"; preferLocalBuild = true;"#,
            flat(body)
        ),
    ];
    for fetch in cases {
        let closure = flake(&fetch, "").closure("fetched");
        let (hash, requests) = realize(&closure, body).unwrap();
        assert_eq!((hash, requests), (expected.clone(), vec![URL.to_owned()]));
        let error = realize(&closure, b"tampered\n").unwrap_err();
        assert!(error.contains("hash mismatch"), "{error}");
    }
}

#[test]
fn fetchurl_makes_files_executable_and_unpacks_nars() {
    let script = Node::File(b"#!/bin/sh\n".to_vec(), true);
    let digest = Sha256::digest(nar_of(&script));
    let fetch = pinned(URL, "recursive", &digest) + "executable = true;";
    let closure = flake(&fetch, "").closure("fetched");
    let (hash, _) = realize(&closure, b"#!/bin/sh\n").unwrap();
    assert_eq!(hash, node_nar_hash(&script));

    let tree = Node::Dir(vec![
        ("b", Node::File(b"b\n".to_vec(), true)),
        ("l", Node::Link("d/a")),
        (
            "d",
            Node::Dir(vec![("a", Node::File(b"a\n".to_vec(), false))]),
        ),
    ]);
    let nar = nar_of(&tree);
    let digest = Sha256::digest(&nar);
    let unpack = |url: &'static str, body: &[u8]| {
        let fetch = pinned(url, "recursive", &digest) + "unpack = true;";
        let closure = flake(&fetch, "").closure("fetched");
        let (dirs, upstream) = (Dirs::new(), Upstream::new(url, body));
        let document = serde_json::to_vec(&document(&closure)).unwrap();
        let root = base(&closure.drv_path);
        let graph =
            BuildGraph::from_json(&document, root, &dirs.builds, &StoreInputs::default()).unwrap();
        let mut fetcher = Fetcher::new(|url: &str| upstream.get(url));
        graph
            .execute_trusted_with_fetcher(&mut BuildCache::default(), &mut fetcher)
            .map(|outputs| outputs["out"].object.nar_hash.clone())
            .map_err(|error| error.to_string())
    };
    let expected = Ok(node_nar_hash(&tree));
    assert_eq!(unpack("https://go.invalid/t.nar", &nar), expected);
    assert_eq!(unpack("https://go.invalid/t.nar.xz", &xz(&nar)), expected);
    // Only the end of the URL says that it is compressed, and only with xz.
    let other = b"synthetic".to_vec();
    for (url, body) in [
        ("https://go.invalid/t.nar", &xz(&nar)),
        ("https://go.invalid/t.nar.xz?x=1", &xz(&nar)),
        ("https://go.invalid/t.nar.xz", &nar),
        ("https://go.invalid/t.nar.gz", &gzip(&nar)),
        ("https://go.invalid/t.nar", &other),
        ("https://go.invalid/t.nar", &nar[..nar.len() - 8].to_vec()),
    ] {
        let error = unpack(url, body).unwrap_err();
        assert!(error.contains("go.drv"), "{url}: {error}");
    }
    let wrong = nar_of(&Node::Dir(vec![]));
    let error = unpack("https://go.invalid/t.nar", &wrong).unwrap_err();
    assert!(error.contains("hash mismatch"), "{error}");
}

/// Refused before anything is requested, whether builders may run or not.
#[test]
fn an_unsupported_fetchurl_downloads_and_runs_nothing() {
    let body = b"synthetic archive\n";
    let good = flat(body);
    let nar = pinned(URL, "recursive", &Sha256::digest(body));
    let to = |url: &str| pinned(url, "flat", &Sha256::digest(body));
    let cases = [
        (to("http://go.invalid/go"), "no HTTPS URL"),
        (to("https://user:secret@go.invalid/go"), "no HTTPS URL"),
        (to("mirror://gnu/go"), "no HTTPS URL"),
        (to("file:///etc/passwd"), "no HTTPS URL"),
        (
            to("")
                .replace("url", "urls")
                .replace("\"\"", &format!("[ \"{URL}\" ]")),
            "no HTTPS URL",
        ),
        (format!("{good} impure = true;"), "with impure"),
        (format!(r#"{good} passAsFile = "x";"#), "with passAsFile"),
        (format!(r#"{good} args = [ "x" ];"#), "with arguments"),
        (
            format!(r#"{good} x = builtins.toFile "x" "";"#),
            "with arguments or inputs",
        ),
        (
            format!(r#"{good} system = "{}";"#, system()),
            "another system",
        ),
        (
            format!("{good} __structuredAttrs = true;"),
            "structured attributes",
        ),
        (format!("{good} executable = true;"), "a flat output"),
        (format!("{good} unpack = true;"), "a flat output"),
        (
            format!(r#"{nar} executable = "true";"#),
            "executable is not a boolean",
        ),
    ];
    for (fetch, reason) in cases {
        let closure = flake(&fetch, "").closure("fetched");
        for builders in [false, true] {
            let (dirs, cache) = (Dirs::new(), FakeCache::new());
            let mut options = ClosureOptions::new();
            if builders {
                options = options.with_fixed_builders();
            }
            let plan = ClosurePlan::new(
                &closure,
                Some("out"),
                &cache.client(),
                dirs.build_dirs(),
                options,
                |key| cache.fetch(key),
            );
            let error = plan.err().expect(reason).to_string();
            assert!(error.contains(reason), "{reason}: {error}");
        }
        let error = with_build_graph(&closure, body).unwrap_err();
        assert!(error.contains(reason), "{reason}: {error}");
    }
}

/// Without a hash there is nothing to check, so nothing is downloaded.
#[test]
fn a_fetchurl_without_a_strong_hash_is_refused() {
    let without = format!(r#"url = "{URL}";"#);
    let sha1 = format!(
        r#"{without} outputHashMode = "flat"; outputHashAlgo = "sha1"; outputHash = "{}";"#,
        "0".repeat(40)
    );
    for fetch in [without, sha1] {
        let closure = flake(&fetch, "").closure("fetched");
        let refuse = |url: &str| -> io::Result<io::Empty> { panic!("asked for {url}") };
        let (dirs, cache) = (Dirs::new(), FakeCache::new());
        for options in [
            ClosureOptions::new(),
            ClosureOptions::new().with_fixed_builders(),
        ] {
            let plan = ClosurePlan::new(
                &closure,
                Some("out"),
                &cache.client(),
                dirs.build_dirs(),
                options,
                |key| cache.fetch(key),
            );
            assert!(plan.is_err(), "{fetch}");
        }
        let document = serde_json::to_vec(&document(&closure)).unwrap();
        let root = base(&closure.drv_path);
        let graph = BuildGraph::from_json(&document, root, &dirs.builds, &StoreInputs::default());
        let result = graph.and_then(|graph| {
            graph
                .execute_trusted_with_fetcher(&mut BuildCache::default(), &mut Fetcher::new(refuse))
        });
        assert!(result.is_err(), "{fetch}");
    }
}

#[test]
fn unpack_channel_renames_the_one_entry_like_nix() {
    let plain_hash = "sha256-50HKalGUv013ucHHIeTRQ9j20hzwIsScG+Tqlu0G+CE=";
    let cases = [
        (plain(), plain_hash),
        (gzip(&plain()), plain_hash),
        (xz(&plain()), plain_hash),
        (
            tar(&[
                ("top", DIR, 0o755, ""),
                ("top/a", FILE, 0o644, "a\n"),
                ("top/h", HARD, 0o644, "top/a"),
            ]),
            "sha256-B7L3axdvsafmmcSrrucYGJbhU+PYT0pKJ/409LyVyYg=",
        ),
        (
            tar(&[("top/s/a", FILE, 0o644, "a\n")]),
            "sha256-KJpTo1LWmh8cj6njjO9OS2lWi9MWrlfhYoinzLDgXaQ=",
        ),
        // The entry doesn't have to be a directory.
        (
            tar(&[("a", FILE, 0o755, "a\n")]),
            "sha256-4qSQRRCDzeq+flj4baZ4vYd60oQoMNl1NTscr1gQrFk=",
        ),
        (
            tar(&[("a", LINK, 0o644, "b")]),
            "sha256-6T5Hq3d++3bIFBjclR2tMXtdPd1jXaKj9E3J4+N299g=",
        ),
    ];
    for (index, (archive, expected)) in cases.into_iter().enumerate() {
        let closure = flake(&flat(&archive), "").closure("channel");
        let (hash, requests) = realize(&closure, &archive).unwrap();
        assert_eq!(hash, sri(expected), "{index}");
        assert_eq!(requests, [URL]);
        // The archive is checked before it is unpacked.
        let error = realize(&closure, &gzip(b"tampered")).unwrap_err();
        assert!(error.contains("hash mismatch"), "{error}");
    }
}

/// In a process of its own, as no build can start in it any more.
#[cfg(target_os = "macos")]
#[test]
fn unpack_channel_does_not_start_after_a_stop() {
    const ALONE: &str = "JDIX_TEST_STOPS_BUILDS";
    if std::env::var_os(ALONE).is_none() {
        let test = std::thread::current().name().unwrap().to_owned();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &test])
            .env(ALONE, "1")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{text}");
        return;
    }
    let closure = flake(&flat(&plain()), "").closure("channel");
    realize(&closure, &plain()).unwrap();
    assert!(jdix_nix_build::stop_builds(std::time::Duration::ZERO));
    let error = realize(&closure, &plain()).unwrap_err();
    assert!(error.contains("the build was stopped"), "{error}");
}

#[test]
fn unpack_channel_refuses_unsafe_archives() {
    let top = ("top", DIR, 0o755, "");
    let file = |path| (path, FILE, 0o644, "b\n");
    let archives = [
        tar(&[]),
        tar(&[top, file("other")]),
        tar(&[top, file(".hidden")]),
        tar(&[top, file("top/../b")]),
        tar(&[top, file("../b")]),
        tar(&[top, file("/top/b")]),
        tar(&[top, ("top/l", LINK, 0o644, "/tmp"), file("top/l/b")]),
        tar(&[top, ("top/h", HARD, 0o644, "top/missing")]),
        tar(&[top, ("top/h", HARD, 0o644, "/etc/passwd")]),
        tar(&[top, ("top/p", tar::EntryType::Fifo, 0o644, "")]),
        tar(&[top, ("top/c", tar::EntryType::Char, 0o644, "")]),
        plain()[..1700].to_vec(),
        b"no archive\n".to_vec(),
    ];
    for (index, archive) in archives.into_iter().enumerate() {
        let closure = flake(&flat(&archive), "").closure("channel");
        let error = realize(&closure, &archive).unwrap_err();
        assert!(error.contains("builtin:unpack-channel"), "{index}: {error}");
    }
}

#[test]
fn an_unsupported_unpack_channel_is_refused_before_a_download() {
    let archive = plain();
    let other = system();
    let nar = BASE64_STANDARD.encode([0; 32]);
    let cases = [
        r#"channelName = "a/b";"#.to_owned(),
        r#"channelName = "../b";"#.into(),
        r#"channelName = "..";"#.into(),
        r#"channelName = ".";"#.into(),
        r#"channelName = "";"#.into(),
        r#"src = "/etc/passwd";"#.into(),
        r#"src = "${fetched}/below";"#.into(),
        r#"src = "${fetched} ${fetched}";"#.into(),
        r#"args = [ "x" ];"#.into(),
        r#"outputs = [ "out" "lib" ];"#.into(),
        r#"passAsFile = "x";"#.into(),
        "__structuredAttrs = true;".into(),
        format!(r#"system = "{other}";"#),
        format!(
            r#"outputHashMode = "recursive"; outputHashAlgo = "sha256"; outputHash = "sha256-{nar}";"#
        ),
    ];
    for unpack in cases {
        let closure = flake(&flat(&archive), &unpack).closure("channel");
        for builders in [false, true] {
            // A download would end with a hash mismatch.
            let error = with_closure_plan(&closure, b"", builders).unwrap_err();
            assert!(error.contains("unpack-channel"), "{unpack}: {error}");
        }
        let error = with_build_graph(&closure, b"").unwrap_err();
        assert!(!error.contains("hash mismatch"), "{unpack}: {error}");
    }
}

/// An archive that the derivation doesn't list as an input.
#[test]
fn unpack_channel_reads_only_its_inputs() {
    let archive = plain();
    let mut closure = flake(&flat(&archive), "").closure("channel");
    let root = closure.drv_path.clone();
    let json = &mut closure.derivations.get_mut(&root).unwrap().json;
    json["env"]["src"] = json!(BOOT);
    for error in [
        with_closure_plan(&closure, &archive, false).unwrap_err(),
        with_build_graph(&closure, &archive).unwrap_err(),
    ] {
        assert!(error.contains(BOOT), "{error}");
    }
}

/// Evaluation reads the unpacked archive, as headscale's Go version does. No
/// sandbox shell or `stdenv` is there, as nothing runs.
#[test]
fn evaluation_can_import_an_unpacked_download() {
    let archive = gzip(&tar(&[
        ("go", DIR, 0o755, ""),
        ("go/name", FILE, 0o644, "from-archive"),
    ]));
    let flake = flake(&flat(&archive), "");
    let sources = flake
        .root
        .fetch::<io::Empty>(|_| panic!("no inputs"))
        .unwrap();
    let (dirs, cache) = (Dirs::new(), FakeCache::new());
    let client = cache.client();
    let directories = (dirs.store.as_path(), dirs.builds.as_path());
    let upstream = Upstream::new(URL, &archive);
    let get = |url: &str| -> io::Result<Box<dyn Read>> { Ok(Box::new(upstream.get(url)?)) };
    let mut imports = DerivationImports::realize(&client, directories, |key| cache.fetch(key), get);
    let select = Installable::Package("imports");
    let resolved = flake
        .root
        .resolve_with_derivation_imports(&sources, &system(), select, &mut imports)
        .unwrap();
    assert!(resolved.closure.drv_path.ends_with("-from-archive.drv"));
    assert_eq!(upstream.requested(), [URL]);

    // Offline, the receipt and the kept output are enough.
    let receipts = imports.into_receipts();
    assert_eq!(receipts.len(), 1);
    let mut replay = DerivationImports::replay(&client, directories, &receipts);
    let replayed = flake
        .root
        .resolve_with_derivation_imports(&sources, &system(), select, &mut replay)
        .unwrap();
    assert_eq!(replayed.closure.drv_path, resolved.closure.drv_path);
    assert_eq!(upstream.requested(), [URL]);
}
