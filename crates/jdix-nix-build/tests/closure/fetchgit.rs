use super::*;
use flate2::{Compression, write::ZlibEncoder};
use jdix_nix_build::{LocalBuildReceipt, LocalFlake, Request};
use jdix_store::source::nar_from_files;
use sha1::Sha1;
use std::io::Write;

pub(super) const REPO_URL: &str = "https://git.example.invalid/tree-sitter/tree-sitter-json.git";
const FETCHGIT_BUILDER: &str = "h445hjgw9yqxc3yib4pd8flhpr22adjb-builder.sh";
const PREFETCH_GIT: &str = "55555555555555555555555555555555-nix-prefetch-git";
const WRAPPER: &str = "44444444444444444444444444444444-source-stdenv.sh";
pub(super) const GRAMMAR: &[u8] = b"module.exports = grammar({ name: 'json' });\n";
pub(super) const BUILD_SCRIPT: &[u8] = b"#!/bin/sh\necho ok\n";

pub(super) type Oid = [u8; 20];

pub(super) struct SyntheticGit {
    objects: Vec<(u8, Oid, Vec<u8>)>,
    refs: BTreeMap<String, (Oid, Option<Oid>)>,
    log: RefCell<Vec<String>>,
}

impl SyntheticGit {
    pub(super) fn new() -> Self {
        Self {
            objects: Vec::new(),
            refs: BTreeMap::new(),
            log: RefCell::default(),
        }
    }

    fn add(&mut self, kind_name: &str, code: u8, data: Vec<u8>) -> Oid {
        let mut hasher = Sha1::new();
        hasher.update(format!("{kind_name} {}\0", data.len()).as_bytes());
        hasher.update(&data);
        let id: Oid = hasher.finalize().into();
        if !self.objects.iter().any(|(_, existing, _)| *existing == id) {
            self.objects.push((code, id, data));
        }
        id
    }

    pub(super) fn blob(&mut self, bytes: &[u8]) -> Oid {
        self.add("blob", 3, bytes.to_vec())
    }

    pub(super) fn tree(&mut self, entries: &[(&str, &str, Oid)]) -> Oid {
        let mut sorted = entries.to_vec();
        sorted.sort_by_key(|(mode, name, _)| {
            let mut key = name.as_bytes().to_vec();
            if *mode == "40000" {
                key.push(b'/');
            }
            key
        });
        let mut data = Vec::new();
        for (mode, name, id) in sorted {
            data.extend_from_slice(format!("{mode} {name}\0").as_bytes());
            data.extend_from_slice(&id);
        }
        self.add("tree", 2, data)
    }

    pub(super) fn commit(&mut self, tree: Oid) -> Oid {
        let text = format!(
            "tree {}\n\
             author A U Thor <a@example.invalid> 1700000000 +0000\n\
             committer C O Mitter <c@example.invalid> 1700000000 +0000\n\n\
             release\n",
            hex::encode(tree)
        );
        self.add("commit", 1, text.into_bytes())
    }

    fn annotated_tag(&mut self, commit: Oid, tag: &str) -> Oid {
        let text = format!(
            "object {}\n\
             type commit\n\
             tag {tag}\n\
             tagger T A Gger <t@example.invalid> 1700000000 +0000\n\n\
             tag {tag}\n",
            hex::encode(commit)
        );
        self.add("tag", 4, text.into_bytes())
    }

    fn pack_bytes(&self) -> Vec<u8> {
        let mut out = b"PACK".to_vec();
        out.extend_from_slice(&2u32.to_be_bytes());
        out.extend_from_slice(&(self.objects.len() as u32).to_be_bytes());
        for (code, _, data) in &self.objects {
            let mut size = data.len();
            let mut byte = (code << 4) | (size & 15) as u8;
            size >>= 4;
            while size > 0 {
                out.push(byte | 0x80);
                byte = (size & 0x7f) as u8;
                size >>= 7;
            }
            out.push(byte);
            let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
            encoder.write_all(data).unwrap();
            out.extend_from_slice(&encoder.finish().unwrap());
        }
        let sum = Sha1::digest(&out);
        out.extend_from_slice(&sum);
        out
    }

    pub(super) fn respond(&self, request: &Request<'_>) -> io::Result<Cursor<Vec<u8>>> {
        self.respond_at(REPO_URL, request)
    }

    pub(super) fn respond_at(
        &self,
        base_url: &str,
        request: &Request<'_>,
    ) -> io::Result<Cursor<Vec<u8>>> {
        let write_line = |buf: &mut Vec<u8>, line: &str| {
            let len = line.len() + 5;
            buf.extend_from_slice(format!("{len:04x}{line}\n").as_bytes());
        };
        let mut out = Vec::new();
        if request.url == format!("{base_url}/info/refs?service=git-upload-pack") {
            assert_eq!(request.body, None);
            assert_eq!(request.headers, [("Git-Protocol", "version=2")]);
            self.log.borrow_mut().push("info/refs".into());
            write_line(&mut out, "# service=git-upload-pack");
            out.extend_from_slice(b"0000");
            write_line(&mut out, "version 2");
            write_line(&mut out, "ls-refs=unborn");
            write_line(&mut out, "fetch=shallow wait-for-done");
            write_line(&mut out, "object-format=sha1");
            out.extend_from_slice(b"0000");
            return Ok(Cursor::new(out));
        }
        assert_eq!(request.url, format!("{base_url}/git-upload-pack"));
        let body = std::str::from_utf8(request.body.expect("POST body")).unwrap();
        if body.contains("command=ls-refs\n") {
            self.log.borrow_mut().push("ls-refs".into());
            let peel = body.contains("peel\n");
            let prefixes: Vec<&str> = body
                .lines()
                .filter_map(|line| line.get(4..)?.strip_prefix("ref-prefix "))
                .collect();
            for (name, (id, peeled)) in &self.refs {
                if !prefixes.is_empty() && !prefixes.iter().any(|p| name.starts_with(p)) {
                    continue;
                }
                let mut line = format!("{} {name}", hex::encode(id));
                if peel && let Some(peeled) = peeled {
                    line.push_str(&format!(" peeled:{}", hex::encode(peeled)));
                }
                write_line(&mut out, &line);
            }
            out.extend_from_slice(b"0000");
            return Ok(Cursor::new(out));
        }
        assert!(body.contains("command=fetch\n"), "{body}");
        self.log.borrow_mut().push("fetch".into());
        write_line(&mut out, "packfile");
        let pack = self.pack_bytes();
        for chunk in pack.chunks(1024) {
            out.extend_from_slice(format!("{:04x}", chunk.len() + 5).as_bytes());
            out.push(1);
            out.extend_from_slice(chunk);
        }
        out.extend_from_slice(b"0000");
        Ok(Cursor::new(out))
    }
}

/// A repository with these files in its root.
pub(super) fn repo_with(files: &[(&str, &[u8])]) -> (SyntheticGit, Oid) {
    let mut git = SyntheticGit::new();
    let entries: Vec<_> = files
        .iter()
        .map(|(name, bytes)| ("100644", *name, git.blob(bytes)))
        .collect();
    let root = git.tree(&entries);
    let commit = git.commit(root);
    (git, commit)
}

pub(super) fn repo_fixture(with_submodule: bool) -> (SyntheticGit, Oid, Vec<u8>) {
    let mut git = SyntheticGit::new();
    let grammar = git.blob(GRAMMAR);
    let script = git.blob(BUILD_SCRIPT);
    let bin = git.tree(&[("100755", "check", script)]);
    let mut root_entries = vec![("40000", "bin", bin), ("100644", "grammar.js", grammar)];
    if with_submodule {
        root_entries.push(("160000", "vendor", [0xcd; 20]));
    }
    let root = git.tree(&root_entries);
    let commit = git.commit(root);
    let tag = git.annotated_tag(commit, "v0.24.8");
    git.refs
        .insert("refs/tags/v0.24.8".into(), (tag, Some(commit)));
    let nar = nar_from_files([
        ("bin/check", BUILD_SCRIPT, true),
        ("grammar.js", GRAMMAR, false),
    ])
    .unwrap();
    (git, commit, nar)
}

fn fetchgit_closure(
    nar_sha256: [u8; 32],
    rev: &str,
    mutate: impl FnOnce(&mut Value),
) -> (FlakeClosure, String) {
    let hash = FixedHash::Nar(nar_sha256);
    let name = "tree-sitter-json";
    let path = FixedOutput::from_hash(name, hash).unwrap().path;
    let mut closure = with_source(|drv| {
        drv["name"] = json!(name);
        drv["builder"] = json!(format!("{BUSYBOX}/bin/bash"));
        drv["args"] = json!([
            "-e",
            format!("/nix/store/{WRAPPER}"),
            format!("/nix/store/{FETCHGIT_BUILDER}"),
        ]);
        drv["env"] = json!({ "out": path });
        drv["inputs"]["srcs"] = json!([FETCHGIT_BUILDER, PREFETCH_GIT, WRAPPER]);
        drv["outputs"]["out"] = json!({ "hash": hash.sri(), "method": "nar" });
        drv["structuredAttrs"] = json!({
            "NIX_PREFETCH_GIT_CHECKOUT_HOOK": "",
            "branchName": null,
            "builder": format!("{BUSYBOX}/bin/bash"),
            "deepClone": false,
            "env": {
                "NIX_PREFETCH_GIT_CHECKOUT_HOOK": "",
            },
            "fetchLFS": false,
            "fetchSubmodules": true,
            "fetchTags": false,
            "fetcher": format!("/nix/store/{PREFETCH_GIT}"),
            "gitConfigFile": null,
            "hash": hash.sri(),
            "leaveDotGit": false,
            "name": name,
            "nonConeMode": false,
            "outputChecks": { "out": {} },
            "outputHash": hash.sri(),
            "outputHashAlgo": null,
            "outputHashMode": "recursive",
            "outputs": ["out"],
            "postCheckout": "",
            "postFetch": "",
            "postHook": null,
            "preFetch": "",
            "preferLocalBuild": true,
            "rev": rev,
            "revCustom": rev,
            "rootDir": "",
            "sparseCheckout": [],
            "sparseCheckoutText": "",
            "strictDeps": true,
            "system": format!("{}-{}", std::env::consts::ARCH, OS),
            "tag": null,
            "url": REPO_URL,
        });
        mutate(drv);
    });
    closure.drv_path = SRC_DRV.into();
    closure
        .derivations
        .get_mut(SRC_DRV)
        .unwrap()
        .outputs
        .insert("out".into(), path.clone());
    (closure, path)
}

#[test]
fn realizes_and_replays_fetchgit_tag_and_commit_fixed_outputs() {
    let (git, commit, expected_nar) = repo_fixture(false);
    let digest: [u8; 32] = Sha256::digest(&expected_nar).into();
    let (closure, path) = fetchgit_closure(digest, "v0.24.8", |_| {});

    let dirs = Dirs::new();
    let cache = FakeCache::new();
    let plan = dirs.plan_closure(&closure, &cache).unwrap();
    assert_eq!(plan.fetches(), [SRC_DRV]);
    assert!(plan.builds().is_empty());

    // Plain GET transports refuse fetchgit before any network call.
    let get_only = plan.execute_trusted(
        &mut BuildCache::default(),
        |_: &str| -> io::Result<Cursor<Vec<u8>>> { panic!("unexpected GET") },
        &dirs.prefix,
        &dirs.prefix,
    );
    assert!(
        matches!(&get_only, Err(BuildError::Unsupported(m)) if m.contains("with_requests")),
        "{get_only:?}"
    );
    assert_eq!(dirs.builds.read_dir().unwrap().count(), 0);

    // Recorded execution realizes the tag via ls-refs + shallow fetch and replays offline.
    fs::write(
        dirs.tmp.path().join("flake.nix"),
        "{ outputs = { self }: {}; }",
    )
    .unwrap();
    let root = LocalFlake::snapshot(dirs.tmp.path(), |p| p == Path::new("flake.nix")).unwrap();
    let client = cache.client();
    let recorded = root
        .plan_recorded(
            &closure,
            "out",
            &client,
            dirs.build_dirs(),
            PlanOptions::new(),
            |key| cache.fetch(key),
        )
        .unwrap();
    let (first, receipt) = recorded
        .execute_trusted_with_requests(|req| git.respond(req), &dirs.prefix, &dirs.prefix)
        .unwrap();
    assert_eq!(*git.log.borrow(), ["info/refs", "ls-refs", "fetch"]);
    assert_eq!(first.origins[&path], Origin::Fetched);
    let installed = &first.relocation.objects[0].path;
    assert_eq!(fs::read(installed.join("grammar.js")).unwrap(), GRAMMAR);
    assert_eq!(fs::read(installed.join("bin/check")).unwrap(), BUILD_SCRIPT);
    assert_ne!(
        fs::metadata(installed.join("bin/check"))
            .unwrap()
            .permissions()
            .mode()
            & 0o111,
        0
    );

    let receipt_path = dirs.tmp.path().join("receipt.json");
    let pin = receipt.publish(&receipt_path).unwrap();
    let receipt = LocalBuildReceipt::open(&receipt_path, pin).unwrap();
    let replay_prefix = dirs.tmp.path().join("r");
    fs::create_dir(&replay_prefix).unwrap();
    fs::set_permissions(&replay_prefix, fs::Permissions::from_mode(0o700)).unwrap();
    let replayed = receipt
        .replay(
            &root,
            (&closure, "out"),
            &client,
            dirs.build_dirs(),
            PlanOptions::new(),
            (&replay_prefix, &replay_prefix),
        )
        .unwrap();
    assert_eq!(
        fs::read(replayed.relocation.objects[0].path.join("grammar.js")).unwrap(),
        GRAMMAR
    );

    // Pre-source-stdenv 2-arg builder shape with empty-string sparseCheckout
    // and a 40-hex commit skips ls-refs.
    git.log.borrow_mut().clear();
    let commit_hex = hex::encode(commit);
    let (closure_2arg, _) = fetchgit_closure(digest, &commit_hex, |drv| {
        drv["args"] = json!(["-e", format!("/nix/store/{FETCHGIT_BUILDER}")]);
        drv["inputs"]["srcs"] = json!([FETCHGIT_BUILDER, PREFETCH_GIT]);
        drv["structuredAttrs"]["sparseCheckout"] = json!("");
    });
    let dirs2 = Dirs::new();
    let plan2 = dirs2.plan_closure(&closure_2arg, &cache).unwrap();
    plan2
        .execute_trusted_with_requests(
            &mut BuildCache::default(),
            |req| git.respond(req),
            &dirs2.prefix,
            &dirs2.prefix,
        )
        .unwrap();
    assert_eq!(*git.log.borrow(), ["info/refs", "fetch"]);

    // Hash mismatches and unexpected submodules fail closed and clean up builds.
    let (wrong_closure, _) = fetchgit_closure([9; 32], &commit_hex, |_| {});
    let dirs3 = Dirs::new();
    let mismatch = dirs3
        .plan_closure(&wrong_closure, &cache)
        .unwrap()
        .execute_trusted_with_requests(
            &mut BuildCache::default(),
            |req| git.respond(req),
            &dirs3.prefix,
            &dirs3.prefix,
        );
    assert!(
        matches!(&mismatch, Err(BuildError::Fixed { reason, .. }) if reason.contains("mismatch")),
        "{mismatch:?}"
    );
    assert_eq!(dirs3.builds.read_dir().unwrap().count(), 0);

    let (sub_git, sub_commit, _) = repo_fixture(true);
    let (sub_closure, _) = fetchgit_closure(digest, &hex::encode(sub_commit), |_| {});
    let dirs4 = Dirs::new();
    let sub_err = dirs4
        .plan_closure(&sub_closure, &cache)
        .unwrap()
        .execute_trusted_with_requests(
            &mut BuildCache::default(),
            |req| sub_git.respond(req),
            &dirs4.prefix,
            &dirs4.prefix,
        );
    assert!(
        matches!(&sub_err, Err(BuildError::Unsupported(m)) if m.contains("submodules")),
        "{sub_err:?}"
    );
    assert_eq!(dirs4.builds.read_dir().unwrap().count(), 0);
}

/// The derivation nixpkgs 24.05 writes: no structured attributes, every
/// setting a string in the environment.
fn unstructured_fetchgit_closure(
    nar_sha256: [u8; 32],
    rev: &str,
    builder: &str,
    mutate: impl FnOnce(&mut Value),
) -> (FlakeClosure, String) {
    fetchgit_closure(nar_sha256, rev, |drv| {
        let hash = drv["structuredAttrs"]["outputHash"].clone();
        let out = drv["env"]["out"].clone();
        drv.as_object_mut().unwrap().remove("structuredAttrs");
        drv["args"] = json!(["-e", format!("/nix/store/{builder}")]);
        drv["inputs"]["srcs"] = json!([builder, PREFETCH_GIT]);
        drv["env"] = json!({
            "GIT_SSL_CAINFO": "/etc/ssl/certs/ca-bundle.crt",
            "allowedRequisites": "",
            "branchName": "",
            "builder": format!("{BUSYBOX}/bin/bash"),
            "deepClone": "",
            "fetchLFS": "",
            "fetchSubmodules": "1",
            "fetcher": format!("/nix/store/{PREFETCH_GIT}"),
            "impureEnvVars": "http_proxy https_proxy GIT_PROXY_COMMAND SOCKS_SERVER",
            "leaveDotGit": "",
            "name": "tree-sitter-json",
            "nonConeMode": "",
            "out": out,
            "outputHash": hash,
            "outputHashAlgo": "sha256",
            "outputHashMode": "recursive",
            "postFetch": "",
            "postHook": "",
            "preferLocalBuild": "1",
            "rev": rev,
            "sparseCheckout": "",
            "system": format!("{}-{}", std::env::consts::ARCH, OS),
            "url": REPO_URL,
        });
        mutate(drv);
    })
}

#[test]
fn realizes_fetchgit_from_nixpkgs_without_structured_attributes() {
    let (git, commit, expected_nar) = repo_fixture(false);
    let digest: [u8; 32] = Sha256::digest(&expected_nar).into();
    let cache = FakeCache::new();
    for builder in [
        "qkmrvp7kijcp8ky6isxkmxxbbsljhxmg-builder.sh",
        "v7wqh83pzn39kjx6pdfixwyqlbmsqid3-builder.sh",
        "q6s7g5chcr4pybil3qxxhmm4mrr70995-builder.sh",
        "f16y4iaj8w3pnpbggcq7yc9bjq16rqpq-builder.sh",
        "8jila4w19nb5sflkkzgh9qpva1d7wyhd-builder.sh",
        "ydhgjgfz4g9absksiz11k9rlxclgilcn-builder.sh",
    ] {
        git.log.borrow_mut().clear();
        let (closure, path) =
            unstructured_fetchgit_closure(digest, &hex::encode(commit), builder, |drv| {
                // This builder does not read it, but `fetchurl`'s does.
                drv["env"]["urls"] = json!("https://example.invalid/source.tar.gz");
            });
        let dirs = Dirs::new();
        let plan = dirs.plan_closure(&closure, &cache).unwrap();
        assert_eq!(plan.fetches(), [SRC_DRV]);
        let built = plan
            .execute_trusted_with_requests(
                &mut BuildCache::default(),
                |req| git.respond(req),
                &dirs.prefix,
                &dirs.prefix,
            )
            .unwrap();
        assert_eq!(*git.log.borrow(), ["info/refs", "fetch"]);
        assert_eq!(built.origins[&path], Origin::Fetched);
        let installed = &built.relocation.objects[0].path;
        assert_eq!(fs::read(installed.join("grammar.js")).unwrap(), GRAMMAR);
    }
}

#[test]
fn rejects_unsupported_unstructured_fetchgit_options_while_planning() {
    let cache = FakeCache::new();
    for (expected, key, value) in [
        ("leaveDotGit", "leaveDotGit", "1"),
        ("leaveDotGit", "NIX_PREFETCH_GIT_LEAVE_DOT_GIT", "1"),
        ("deepClone", "deepClone", "1"),
        ("fetchLFS", "fetchLFS", "1"),
        ("fetchLFS is not a boolean", "fetchLFS", "yes"),
        ("nonConeMode", "nonConeMode", "1"),
        ("sparseCheckout", "sparseCheckout", "src"),
        ("branchName", "branchName", "main"),
        ("postFetch", "postFetch", "rm -rf $out/tests"),
        ("netrcPhase", "postHook", "mv netrc .netrc"),
        ("custom fetchgit env", "GIT_SSL_NO_VERIFY", "1"),
        ("custom fetchgit env", "env", "1"),
        ("passAsFile", "passAsFile", "postFetch"),
        ("HEAD", "rev", "HEAD"),
        ("no HTTPS URL", "url", "http://git.example.invalid/repo.git"),
        (
            "unsupported fetcher",
            "fetcher",
            "/nix/store/99999999999999999999999999999999-nix-prefetch-git",
        ),
    ] {
        let (closure, _) = unstructured_fetchgit_closure(
            [5; 32],
            "v0.24.8",
            "qkmrvp7kijcp8ky6isxkmxxbbsljhxmg-builder.sh",
            |drv| drv["env"][key] = json!(value),
        );
        let dirs = Dirs::new();
        let err = match dirs.plan_closure(&closure, &cache) {
            Ok(_) => panic!("expected {key} to fail planning"),
            Err(err) => err,
        };
        assert!(
            matches!(&err, BuildError::Unsupported(m) if m.contains(base(SRC_DRV)) && m.contains(expected)),
            "expected {expected:?}, got {err}"
        );
    }
}

#[test]
fn realizes_fetchgit_fixed_output_with_submodules() {
    const SUB_URL: &str = "https://git.example.invalid/tree-sitter/vendor-lib.git";
    const SUB_FILE: &[u8] = b"let answer = 42\n";
    let gitmodules = b"[submodule \"vendor\"]\n\tpath = vendor\n\turl = ../vendor-lib.git\n";

    let mut sub_git = SyntheticGit::new();
    let sub_blob = sub_git.blob(SUB_FILE);
    let sub_root = sub_git.tree(&[("100644", "lib.ml", sub_blob)]);
    let sub_commit = sub_git.commit(sub_root);

    let mut main_git = SyntheticGit::new();
    let gm_blob = main_git.blob(gitmodules);
    let grammar_blob = main_git.blob(GRAMMAR);
    let main_root = main_git.tree(&[
        ("100644", ".gitmodules", gm_blob),
        ("100644", "grammar.js", grammar_blob),
        ("160000", "vendor", sub_commit),
    ]);
    let main_commit = main_git.commit(main_root);

    let expected_nar = nar_from_files([
        (".gitmodules", gitmodules.as_slice(), false),
        ("grammar.js", GRAMMAR, false),
        ("vendor/lib.ml", SUB_FILE, false),
    ])
    .unwrap();
    let digest: [u8; 32] = Sha256::digest(&expected_nar).into();
    let (closure, path) = fetchgit_closure(digest, &hex::encode(main_commit), |_| {});

    let dirs = Dirs::new();
    let cache = FakeCache::new();
    let plan = dirs.plan_closure(&closure, &cache).unwrap();
    let outcome = plan
        .execute_trusted_with_requests(
            &mut BuildCache::default(),
            |req| {
                if req.url.starts_with(REPO_URL) {
                    main_git.respond_at(REPO_URL, req)
                } else if req.url.starts_with(SUB_URL) {
                    sub_git.respond_at(SUB_URL, req)
                } else {
                    panic!("unexpected URL: {}", req.url)
                }
            },
            &dirs.prefix,
            &dirs.prefix,
        )
        .unwrap();

    assert_eq!(outcome.origins[&path], Origin::Fetched);
    let installed = &outcome.relocation.objects[0].path;
    assert_eq!(fs::read(installed.join("grammar.js")).unwrap(), GRAMMAR);
    assert_eq!(fs::read(installed.join(".gitmodules")).unwrap(), gitmodules);
    assert_eq!(fs::read(installed.join("vendor/lib.ml")).unwrap(), SUB_FILE);
    assert_eq!(*main_git.log.borrow(), ["info/refs", "fetch"]);
    assert_eq!(*sub_git.log.borrow(), ["info/refs", "fetch"]);
}

/// What zon2nix puts in `build.zig.zon.nix`.
const WITHOUT_ATTRIBUTES: &str = "\
export GIT_ATTR_SOURCE=4b825dc642cb6eb9a060e54bf8d69288fbee4904
export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.autocrlf GIT_CONFIG_VALUE_0=false
";

#[test]
fn checks_out_files_as_committed_with_the_prefetch_of_zon2nix() {
    let attributes: &[u8] = b"*.bat eol=crlf\n*.txt ident\n";
    let nested: &[u8] = b"*.zig text eol=crlf\n";
    let files: [(&str, &[u8], bool); 5] = [
        (".gitattributes", attributes, false),
        ("id.txt", b"$Id$\n", false),
        ("run.bat", b"echo\n", false),
        ("src/.gitattributes", nested, false),
        ("src/main.zig", b"a\nb\n", false),
    ];
    let mut git = SyntheticGit::new();
    let ids = files.map(|(_, bytes, _)| git.blob(bytes));
    let src = git.tree(&[
        ("100644", ".gitattributes", ids[3]),
        ("100644", "main.zig", ids[4]),
    ]);
    let root = git.tree(&[
        ("100644", ".gitattributes", ids[0]),
        ("100644", "id.txt", ids[1]),
        ("100644", "run.bat", ids[2]),
        ("40000", "src", src),
    ]);
    let rev = hex::encode(git.commit(root));
    let digest: [u8; 32] = Sha256::digest(nar_from_files(files).unwrap()).into();
    let cache = FakeCache::new();
    let realize = |pre_fetch: &str| {
        let (closure, _) = fetchgit_closure(digest, &rev, |drv| {
            drv["structuredAttrs"]["fetchSubmodules"] = json!(false);
            drv["structuredAttrs"]["preFetch"] = json!(pre_fetch);
        });
        let dirs = Dirs::new();
        let plan = dirs.plan_closure(&closure, &cache).unwrap();
        let outcome = plan.execute_trusted_with_requests(
            &mut BuildCache::default(),
            |req| git.respond(req),
            &dirs.prefix,
            &dirs.prefix,
        );
        outcome.map(|outcome| {
            let installed = &outcome.relocation.objects[0].path;
            for (path, bytes, _) in files {
                assert_eq!(fs::read(installed.join(path)).unwrap(), bytes, "{path}");
            }
        })
    };
    realize(WITHOUT_ATTRIBUTES).unwrap();
    // An ordinary checkout of the same commit has other contents.
    let error = realize("").unwrap_err().to_string();
    assert!(error.contains("source NAR SHA-256 mismatch"), "{error}");
}

#[test]
fn rejects_unsupported_fetchgit_options_while_planning() {
    type Mutate = fn(&mut Value);
    let cache = FakeCache::new();
    let cases: &[(&str, Mutate)] = &[
        ("leaveDotGit", |d| {
            d["structuredAttrs"]["leaveDotGit"] = json!(true)
        }),
        ("leaveDotGit", |d| {
            d["structuredAttrs"]["NIX_PREFETCH_GIT_LEAVE_DOT_GIT"] = json!("1")
        }),
        ("deepClone", |d| {
            d["structuredAttrs"]["deepClone"] = json!(true)
        }),
        ("deepClone", |d| {
            d["structuredAttrs"]["NIX_PREFETCH_GIT_DEEP_CLONE"] = json!("1")
        }),
        ("fetchLFS", |d| {
            d["structuredAttrs"]["fetchLFS"] = json!(true)
        }),
        ("fetchTags", |d| {
            d["structuredAttrs"]["fetchTags"] = json!(true)
        }),
        ("nonConeMode", |d| {
            d["structuredAttrs"]["nonConeMode"] = json!(true)
        }),
        ("sparseCheckout", |d| {
            d["structuredAttrs"]["sparseCheckout"] = json!(["src"])
        }),
        ("sparseCheckout", |d| {
            d["structuredAttrs"]["sparseCheckout"] = json!("src")
        }),
        ("sparseCheckout", |d| {
            d["structuredAttrs"]["sparseCheckout"] = json!(123)
        }),
        ("sparseCheckout", |d| {
            d["structuredAttrs"]["sparseCheckoutText"] = json!("src")
        }),
        ("rootDir", |d| {
            d["structuredAttrs"]["rootDir"] = json!("sub")
        }),
        ("branchName", |d| {
            d["structuredAttrs"]["branchName"] = json!("main")
        }),
        ("preFetch", |d| {
            d["structuredAttrs"]["preFetch"] = json!("echo pre")
        }),
        // A shell takes a no-break space as part of the value.
        ("preFetch", |d| {
            d["structuredAttrs"]["fetchSubmodules"] = json!(false);
            let script = WITHOUT_ATTRIBUTES.trim_end();
            d["structuredAttrs"]["preFetch"] = json!(format!("{script}\u{a0}\n"));
        }),
        ("preFetch", |d| {
            d["structuredAttrs"]["fetchSubmodules"] = json!(false);
            d["structuredAttrs"]["preFetch"] = json!(format!("{WITHOUT_ATTRIBUTES}echo pre\n"));
        }),
        ("preFetch", |d| {
            d["structuredAttrs"]["fetchSubmodules"] = json!(false);
            d["structuredAttrs"]["preFetch"] = json!(WITHOUT_ATTRIBUTES.replace("4b82", "4b83"));
        }),
        // Not checked for submodules.
        ("preFetch", |d| {
            d["structuredAttrs"]["preFetch"] = json!(WITHOUT_ATTRIBUTES)
        }),
        ("postFetch", |d| {
            d["structuredAttrs"]["postFetch"] = json!("rm -rf $out/tests")
        }),
        ("postCheckout", |d| {
            d["structuredAttrs"]["postCheckout"] = json!("git describe")
        }),
        ("postCheckout", |d| {
            d["structuredAttrs"]["env"]["NIX_PREFETCH_GIT_CHECKOUT_HOOK"] = json!("git describe")
        }),
        ("netrcPhase", |d| {
            d["structuredAttrs"]["netrcPhase"] = json!("cat > netrc")
        }),
        ("netrcPhase", |d| {
            d["structuredAttrs"]["postHook"] = json!("mv netrc .netrc")
        }),
        ("gitConfigFile", |d| {
            d["structuredAttrs"]["gitConfigFile"] = json!("/etc/gitconfig")
        }),
        ("custom fetchgit env", |d| {
            d["structuredAttrs"]["env"]["GIT_SSL_NO_VERIFY"] = json!("1")
        }),
        ("HEAD", |d| d["structuredAttrs"]["rev"] = json!("HEAD")),
        ("abbreviated", |d| {
            d["structuredAttrs"]["rev"] = json!("deadbeef")
        }),
        ("invalid git rev", |d| {
            d["structuredAttrs"]["rev"] = json!("bad..ref")
        }),
        ("no HTTPS URL", |d| {
            d["structuredAttrs"]["url"] = json!("http://git.example.invalid/repo.git")
        }),
        ("no HTTPS URL", |d| {
            d["structuredAttrs"]["url"] = json!("ssh://git@git.example.invalid/repo.git")
        }),
        ("unsupported fetcher", |d| {
            d["args"][2] = json!("/nix/store/99999999999999999999999999999999-builder.sh");
            d["inputs"]["srcs"] = json!([
                "99999999999999999999999999999999-builder.sh",
                PREFETCH_GIT,
                WRAPPER
            ]);
        }),
        ("unsupported fetcher", |d| {
            d["inputs"]["srcs"] = json!([FETCHGIT_BUILDER, WRAPPER]);
        }),
    ];

    for (expected, mutate) in cases {
        let (closure, _) = fetchgit_closure([5; 32], "v0.24.8", mutate);
        let dirs = Dirs::new();
        let err = match dirs.plan_closure(&closure, &cache) {
            Ok(_) => panic!("expected {expected} to fail planning"),
            Err(err) => err,
        };
        assert!(
            matches!(&err, BuildError::Unsupported(m) if m.contains(base(SRC_DRV)) && m.contains(expected)),
            "expected {expected:?}, got {err}"
        );
    }
}
