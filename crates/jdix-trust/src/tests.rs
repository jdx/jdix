mod answer;

use super::grant::module_matches;
use super::store::{normalize_windows_root, rfc3339_utc};
use super::*;
use std::ffi::OsStr;
use std::fs;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

#[cfg(any(target_os = "linux", target_os = "macos"))]
const ROOT: &str = "/home/u/src/app";
#[cfg(target_os = "windows")]
const ROOT: &str = r"C:\Users\u\src\app";
const A: &str = "3f9a3f9a3f9a3f9a3f9a3f9a3f9a3f9a3f9a3f9a3f9a3f9a3f9a3f9a3f9a3f9a";
const B: &str = "9c1e9c1e9c1e9c1e9c1e9c1e9c1e9c1e9c1e9c1e9c1e9c1e9c1e9c1e9c1e9c1e";

struct Fixture {
    _tmp: tempfile::TempDir,
    store: TrustStore,
    root: PathBuf,
}

fn fixture() -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let store = TrustStore::new(tmp.path().join("state/jdix/trust")).unwrap();
    Fixture {
        _tmp: tmp,
        store,
        root: PathBuf::from(ROOT),
    }
}

impl Fixture {
    fn allow(&self, grant: Grant) -> bool {
        self.store.allow(&self.root, grant, "jdix 0.1.0").unwrap()
    }

    fn file(&self) -> PathBuf {
        self.store.project_file(&self.root).unwrap()
    }

    fn load(&self) -> ProjectGrants {
        self.store.load(&self.root).unwrap()
    }

    /// Replace the project file's contents, keeping its mode.
    fn write_raw(&self, json: &serde_json::Value) {
        if !self.file().exists() {
            self.allow(Grant::Project);
        }
        fs::write(self.file(), serde_json::to_vec(json).unwrap()).unwrap();
    }

    fn raw(&self) -> serde_json::Value {
        serde_json::from_slice(&fs::read(self.file()).unwrap()).unwrap()
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
}

fn nix_config(subs: &[&str], keys: &[&str]) -> NixConfig {
    NixConfig::new(subs.iter().copied(), keys.iter().copied()).unwrap()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn insecure<T: std::fmt::Debug>(result: Result<T>) -> String {
    match result {
        Err(Error::Insecure { reason, .. }) => reason,
        other => panic!("expected an insecure-store error, got {other:?}"),
    }
}

#[test]
fn round_trip() {
    let f = fixture();
    assert!(f.load().entries().is_empty());
    assert!(f.store.show(&f.root).unwrap().is_none());

    let grants = [
        Grant::Project,
        Grant::hook("nix", "devShells.x86_64-linux.ci", A).unwrap(),
        Grant::NixConfig(nix_config(
            &["https://cache.example.org"],
            &["cache.example.org-1:AAAA"],
        )),
        Grant::go_proxy_sum(B).unwrap(),
        Grant::go_proxy_module("github.com/acme-public/*").unwrap(),
        Grant::env("PYTHONPATH").unwrap(),
    ];
    for grant in &grants {
        assert!(f.allow(grant.clone()));
    }

    let loaded = f.load();
    assert_eq!(loaded.root(), Path::new(ROOT));
    assert_eq!(loaded.grants().cloned().collect::<Vec<_>>(), grants);
    for entry in loaded.entries() {
        assert_eq!(entry.via(), Some("jdix 0.1.0"));
        let granted = entry.granted().unwrap();
        assert_eq!(granted.len(), 20, "{granted}");
        assert!(granted.ends_with('Z') && granted.as_bytes()[10] == b'T');
    }
    assert_eq!(f.store.show(&f.root).unwrap(), Some(loaded));

    let raw = f.raw();
    assert_eq!(raw["format"], 1);
    assert_eq!(raw["root"], ROOT);
    assert_eq!(raw["grants"][1]["flake"], "nix");
    assert_eq!(raw["grants"][3]["go_sum_sha256"], B);
    assert_eq!(raw["grants"][4]["module"], "github.com/acme-public/*");

    let dir = f.store.dir();
    assert_eq!(
        f.file(),
        dir.join("v1/projects")
            .join(format!("{}.json", project_id(&f.root).unwrap()))
    );
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        assert_eq!(
            project_id(&f.root).unwrap(),
            "bb40879b78960cda8aa8d44f13fc7c3b1312ee9a0d1cd7c0bfe9d993e09f6a5c"
        );
        for d in [dir.to_path_buf(), dir.join("v1"), dir.join("v1/projects")] {
            assert_eq!(mode(&d), 0o700, "{}", d.display());
        }
        assert_eq!(mode(&f.file()), 0o600);
        assert_eq!(mode(&dir.join("v1/lock")), 0o600);
    }
    #[cfg(target_os = "windows")]
    {
        assert_eq!(project_id(&f.root).unwrap(), sha256_hex(ROOT.as_bytes()));
        assert!(dir.join("v1/lock").is_file());
    }
    // No temporary file is left behind.
    assert_eq!(fs::read_dir(dir.join("v1/projects")).unwrap().count(), 1);

    // Recording the same pin again writes nothing.
    let before = fs::read(f.file()).unwrap();
    assert!(!f.allow(Grant::Project));
    assert_eq!(fs::read(f.file()).unwrap(), before);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn refuses_group_readable_dir() {
    let f = fixture();
    fs::create_dir_all(f.store.dir()).unwrap();
    fs::set_permissions(f.store.dir(), fs::Permissions::from_mode(0o755)).unwrap();
    assert!(insecure(f.store.load(&f.root)).contains("0755"));
    insecure(f.store.allow(&f.root, Grant::Project, "t"));
    insecure(f.store.untrust(&f.root));

    // The same for a directory below it.
    fs::set_permissions(f.store.dir(), fs::Permissions::from_mode(0o700)).unwrap();
    f.allow(Grant::Project);
    let projects = f.store.dir().join("v1/projects");
    fs::set_permissions(&projects, fs::Permissions::from_mode(0o750)).unwrap();
    insecure(f.store.load(&f.root));
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn refuses_group_readable_file() {
    let f = fixture();
    f.allow(Grant::Project);
    fs::set_permissions(f.file(), fs::Permissions::from_mode(0o644)).unwrap();
    assert!(insecure(f.store.load(&f.root)).contains("0644"));
    insecure(f.store.allow(&f.root, Grant::env("X").unwrap(), "t"));
    // Untrust can still remove it.
    assert!(f.store.untrust(&f.root).unwrap());
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn refuses_symlinked_file() {
    let f = fixture();
    f.allow(Grant::Project);
    let elsewhere = f._tmp.path().join("elsewhere.json");
    fs::rename(f.file(), &elsewhere).unwrap();
    symlink(&elsewhere, f.file()).unwrap();
    assert_eq!(insecure(f.store.load(&f.root)), "is a symlink");
    insecure(f.store.allow(&f.root, Grant::env("X").unwrap(), "t"));
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn refuses_symlinked_dir() {
    let f = fixture();
    let real = f._tmp.path().join("real");
    fs::create_dir(&real).unwrap();
    fs::set_permissions(&real, fs::Permissions::from_mode(0o700)).unwrap();
    fs::create_dir_all(f.store.dir().parent().unwrap()).unwrap();
    symlink(&real, f.store.dir()).unwrap();
    assert_eq!(insecure(f.store.load(&f.root)), "is a symlink");
    insecure(f.store.allow(&f.root, Grant::Project, "t"));
    // Trailing `/` or `/.` would open the target; they are dropped.
    for suffix in ["/", "/.", "//./"] {
        let dir = format!("{}{suffix}", f.store.dir().display());
        let store = TrustStore::new(&dir).unwrap();
        assert_eq!(store.dir(), f.store.dir());
        assert_eq!(insecure(store.load(&f.root)), "is a symlink", "{dir}");
    }

    // A symlinked directory inside the store too.
    fs::remove_file(f.store.dir()).unwrap();
    f.allow(Grant::Project);
    let projects = f.store.dir().join("v1/projects");
    let moved = f._tmp.path().join("projects");
    fs::rename(&projects, &moved).unwrap();
    symlink(&moved, &projects).unwrap();
    assert_eq!(insecure(f.store.load(&f.root)), "is a symlink");
}

#[test]
fn unknown_format_fails_closed() {
    let f = fixture();
    f.write_raw(&serde_json::json!({
        "format": 2,
        "root": ROOT,
        "grants": [{ "kind": "project", "via": "jdix 0.9.0" }],
    }));
    let err = f.store.load(&f.root).unwrap_err();
    match &err {
        Error::UnknownFormat {
            format, written_by, ..
        } => {
            assert_eq!(format, "2");
            assert_eq!(written_by, &["jdix 0.9.0"]);
        }
        other => panic!("{other:?}"),
    }
    let text = err.to_string();
    assert!(
        text.contains("format 2") && text.contains("jdix 0.9.0"),
        "{text}"
    );
    // A writer refuses it too, rather than overwriting a newer file.
    assert!(matches!(
        f.store.allow(&f.root, Grant::env("X").unwrap(), "t"),
        Err(Error::UnknownFormat { .. })
    ));

    f.write_raw(&serde_json::json!({ "root": ROOT, "grants": [] }));
    assert!(matches!(
        f.store.load(&f.root),
        Err(Error::UnknownFormat { format, .. }) if format == "missing"
    ));
}

#[test]
fn malformed_files_fail_closed() {
    let f = fixture();
    for bad in [
        serde_json::json!({ "format": 1, "root": "/elsewhere", "grants": [] }),
        serde_json::json!({ "format": 1, "root": ROOT }),
        serde_json::json!({ "format": 1, "root": ROOT, "grants": [{ "kind": "hook", "flake": ".", "attribute": "a" }] }),
        serde_json::json!({ "format": 1, "root": ROOT, "grants": [{ "kind": "env", "name": "1X" }] }),
        serde_json::json!({ "format": 1, "root": ROOT, "grants": [{ "kind": "go-proxy", "module": "a/*", "go_sum_sha256": A }] }),
        serde_json::json!({ "format": 1, "root": ROOT, "grants": [{ "granted": "x" }] }),
    ] {
        f.write_raw(&bad);
        assert!(
            matches!(f.store.load(&f.root), Err(Error::Malformed { .. })),
            "{bad}"
        );
    }
}

#[test]
fn a_known_kind_with_an_unknown_field_matches_nothing() {
    let f = fixture();
    let attr = "devShells.x86_64-linux.default";
    f.allow(Grant::Project);
    f.allow(Grant::hook(".", attr, A).unwrap());
    let flake = f.load().entries()[1].raw()["flake"].clone();
    assert!(f.load().hook(flake.as_str().unwrap(), attr, A).is_some());

    // A later version narrows the hook grant with a field this one does not
    // know. Read as a plain hook grant, it would allow more than was granted.
    let mut raw = f.raw();
    raw["grants"][1]["system"] = "aarch64-darwin".into();
    let narrowed = raw["grants"][1].clone();
    f.write_raw(&raw);
    let loaded = f.load();
    assert_eq!(loaded.entries()[1].kind(), "hook");
    assert_eq!(loaded.entries()[1].grant(), None);
    assert!(loaded.hook(flake.as_str().unwrap(), attr, A).is_none());
    assert_eq!(loaded.grants().count(), 1);

    // It is kept on rewrite, and the project grant still applies.
    assert!(f.allow(Grant::env("PATH").unwrap()));
    assert_eq!(f.raw()["grants"][1], narrowed);
    assert!(f.load().project().is_some());
}

#[test]
fn unknown_kind_is_preserved() {
    let f = fixture();
    let future = serde_json::json!({
        "kind": "future", "pin": [1, 2], "granted": "2027-01-01T00:00:00Z", "via": "jdix 9.0.0"
    });
    f.write_raw(&serde_json::json!({
        "format": 1,
        "root": ROOT,
        "grants": [{ "kind": "project" }, future],
        "note": "kept",
    }));

    let loaded = f.load();
    let entry = &loaded.entries()[1];
    assert_eq!(entry.kind(), "future");
    assert_eq!(entry.grant(), None);
    assert_eq!(entry.via(), Some("jdix 9.0.0"));
    assert_eq!(loaded.grants().count(), 1);

    assert!(f.allow(Grant::env("PATH").unwrap()));
    assert_eq!(f.store.revoke(&f.root, &Revoke::AllHooks).unwrap(), 0);
    assert_eq!(
        f.store
            .revoke(&f.root, &Revoke::parse("env:PATH").unwrap())
            .unwrap(),
        1
    );
    let raw = f.raw();
    assert_eq!(raw["grants"][1], future);
    assert_eq!(raw["grants"].as_array().unwrap().len(), 2);
    assert_eq!(raw["note"], "kept");

    assert!(f.store.untrust(&f.root).unwrap());
    assert!(!f.file().exists());
}

#[test]
fn hook_reapproval_replaces_the_pin() {
    let f = fixture();
    let attr = "devShells.x86_64-linux.default";
    f.allow(Grant::hook(".", attr, A).unwrap());
    // Without a project grant nothing applies.
    assert!(f.load().hook(".", attr, A).is_none());
    f.allow(Grant::Project);
    assert!(f.load().hook(".", attr, A).is_some());
    assert!(f.load().hook("./", attr, &A.to_uppercase()).is_some());

    f.allow(Grant::hook("sub", attr, A).unwrap());
    assert!(f.allow(Grant::hook("./", attr, B).unwrap()));
    let loaded = f.load();
    assert!(loaded.hook(".", attr, A).is_none(), "the old pin is gone");
    assert!(loaded.hook(".", attr, B).is_some());
    // Another flake's grant is separate.
    assert!(loaded.hook("sub", attr, A).is_some());
    assert!(loaded.hook("sub", attr, B).is_none());
    assert!(loaded.hook(".", "devShells.x86_64-linux.ci", B).is_none());
    assert_eq!(
        loaded
            .grants()
            .filter(|g| matches!(g, Grant::Hook { .. }))
            .count(),
        2
    );
}

#[test]
fn nix_config_matches_subsets_and_replaces() {
    let f = fixture();
    f.allow(Grant::Project);
    let granted = nix_config(
        &["https://a.example.org", "https://b.example.org"],
        &["a-1:AAAA", "b-1:BBBB"],
    );
    f.allow(Grant::NixConfig(granted));
    let loaded = f.load();
    assert!(
        loaded
            .nix_config(&nix_config(&["https://b.example.org"], &["a-1:AAAA"]))
            .is_some()
    );
    assert!(
        loaded
            .nix_config(&nix_config(&["https://c.example.org"], &[]))
            .is_none()
    );
    assert!(loaded.nix_config(&nix_config(&[], &["c-1:CCCC"])).is_none());

    // A new grant replaces the old set.
    f.allow(Grant::NixConfig(nix_config(
        &["https://c.example.org"],
        &["c-1:CCCC"],
    )));
    let loaded = f.load();
    assert!(
        loaded
            .nix_config(&nix_config(&["https://a.example.org"], &[]))
            .is_none()
    );
    assert!(
        loaded
            .nix_config(&nix_config(&["https://c.example.org"], &["c-1:CCCC"]))
            .is_some()
    );
    assert_eq!(
        loaded
            .grants()
            .filter(|g| matches!(g, Grant::NixConfig(_)))
            .count(),
        1
    );

    assert!(matches!(
        Grant::NixConfig(nix_config(&[], &[])).validate(),
        Err(Error::Invalid(_))
    ));
    assert!(NixConfig::new(["https://a b"], Vec::<String>::new()).is_err());
}

#[test]
fn nix_config_digest_is_stable_and_order_independent() {
    let one = nix_config(
        &["https://cache.example.org", "https://a.example.org"],
        &["cache.example.org-1:BBBB", "a.example.org-1:AAAA"],
    );
    let two = nix_config(
        &[
            "https://a.example.org",
            "https://cache.example.org",
            "https://a.example.org",
        ],
        &["a.example.org-1:AAAA", "cache.example.org-1:BBBB"],
    );
    assert_eq!(one, two);
    // printf 'substituter %s\n' https://a.example.org https://cache.example.org;
    // printf 'trusted-public-key %s\n' a.example.org-1:AAAA cache.example.org-1:BBBB
    assert_eq!(
        one.digest(),
        "43c6a8b3da68f1e72e4feeae9c0185e2949b2868b3833d3f63e98c1a53f5f007"
    );
    assert_eq!(one.digest(), two.digest());
    // A key moved to the substituter list changes the digest.
    let moved = nix_config(
        &[
            "https://a.example.org",
            "https://cache.example.org",
            "a.example.org-1:AAAA",
        ],
        &["cache.example.org-1:BBBB"],
    );
    assert_ne!(moved.digest(), one.digest());
    assert_eq!(
        nix_config(&[], &[]).digest(),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );

    let grant = one.grant_for_digest(&one.digest().to_uppercase()).unwrap();
    assert_eq!(grant, Grant::NixConfig(two));
    assert_eq!(
        grant.to_string(),
        format!("nix-config=sha256:{}", one.digest())
    );
    assert!(matches!(
        one.grant_for_digest(A),
        Err(Error::PinMismatch { .. })
    ));
}

#[test]
fn env_names_compare_case_insensitively() {
    let f = fixture();
    f.allow(Grant::env("PYTHONPATH").unwrap());
    assert!(f.load().env("PYTHONPATH").is_none(), "needs project");
    assert!(f.load().env_names().is_empty());
    f.allow(Grant::Project);
    let loaded = f.load();
    assert!(loaded.env("pythonpath").is_some());
    assert!(loaded.env("PythonPath").is_some());
    assert!(loaded.env("PYTHONPATH2").is_none());
    assert_eq!(loaded.env_names(), ["PYTHONPATH"]);
    // The same name in another case is already granted.
    assert!(!f.allow(Grant::env("pythonPath").unwrap()));
    // Bash functions differ by case, so each name is a grant of its own.
    assert!(f.allow(Grant::env("BASH_FUNC_ls").unwrap()));
    assert!(f.load().env("BASH_FUNC_LS").is_none());
    assert!(f.allow(Grant::env("BASH_FUNC_LS").unwrap()));
    assert!(!f.allow(Grant::env("BASH_FUNC_LS").unwrap()));
    assert!(f.load().env("BASH_FUNC_LS").is_some());
    assert_eq!(
        f.load().env_names(),
        ["PYTHONPATH", "BASH_FUNC_ls", "BASH_FUNC_LS"]
    );
    assert!(Grant::env("1X").is_err());
    assert!(Grant::env("A-B").is_err());
    assert!(Grant::env("").is_err());
}

#[test]
fn go_proxy_patterns() {
    let p = "github.com/acme-public/*";
    assert!(module_matches(p, "github.com/acme-public/x"));
    assert!(module_matches(p, "github.com/acme-public/x/v2"));
    assert!(!module_matches(p, "github.com/acme-public"));
    assert!(!module_matches(p, "github.com/acme-public/"));
    // Every further segment is non-empty.
    assert!(!module_matches(p, "github.com/acme-public/x/"));
    assert!(!module_matches(p, "github.com/acme-public//x"));
    assert!(!module_matches(p, "github.com/acme-public/x//v2"));
    assert!(!module_matches(p, "github.com/acme-publicity/x"));
    assert!(!module_matches(p, "github.com/Acme-public/x"));
    assert!(module_matches("golang.org/x/mod", "golang.org/x/mod"));
    assert!(!module_matches("golang.org/x/mod", "golang.org/x/mod/v2"));
    for bad in ["", "*", "a/*/b", "a/b*", "a//b", "/a", "a/", "a b/*"] {
        assert!(Grant::go_proxy_module(bad).is_err(), "{bad:?}");
    }

    let f = fixture();
    f.allow(Grant::go_proxy_module(p).unwrap());
    f.allow(Grant::go_proxy_module("golang.org/x/mod").unwrap());
    f.allow(Grant::go_proxy_sum(A).unwrap());
    assert!(
        f.load().go_proxy(Some(A), &[] as &[&str]).is_none(),
        "needs project"
    );
    f.allow(Grant::Project);
    let loaded = f.load();

    let by_sum = loaded.go_proxy(Some(A), &["evil.example/x"]).unwrap();
    assert_eq!(by_sum, [&Grant::go_proxy_sum(A).unwrap()]);

    let used = loaded
        .go_proxy(
            Some(B),
            &[
                "github.com/acme-public/a",
                "github.com/acme-public/b/v3",
                "golang.org/x/mod",
            ],
        )
        .unwrap();
    assert_eq!(used.len(), 2);
    assert!(
        loaded
            .go_proxy(
                None,
                &["github.com/acme-public/a", "github.com/acme/private"]
            )
            .is_none()
    );
    assert!(loaded.go_proxy(Some(B), &[] as &[&str]).is_none());
}

#[test]
fn a_module_grant_can_be_for_one_version() {
    let f = fixture();
    f.allow(Grant::Project);
    let AllowRequest::Grant(grant) =
        AllowRequest::parse("go-proxy:module=corp.example/x@v1.0.0").unwrap()
    else {
        panic!("not a grant");
    };
    f.allow(grant);
    f.allow(Grant::go_proxy_module("github.com/acme/*").unwrap());
    let loaded = f.load();
    let allowed = |module: &str| loaded.go_proxy(None, &[module]).is_some();
    assert!(allowed("corp.example/x@v1.0.0"));
    for other in [
        "corp.example/x@v1.0.1",
        "corp.example/x",
        "corp.example/x/y@v1.0.0",
    ] {
        assert!(!allowed(other), "{other}");
    }
    assert!(allowed("github.com/acme/a@v2.0.0") && allowed("github.com/acme/a"));
    assert!(!allowed("github.com/acme@v2.0.0"));
}

#[test]
fn every_grant_needs_project() {
    let f = fixture();
    f.allow(Grant::hook(".", "a", A).unwrap());
    f.allow(Grant::NixConfig(nix_config(&["https://x"], &[])));
    f.allow(Grant::go_proxy_sum(A).unwrap());
    f.allow(Grant::env("X").unwrap());
    let loaded = f.load();
    assert!(loaded.project().is_none());
    assert!(loaded.hook(".", "a", A).is_none());
    assert!(
        loaded
            .nix_config(&nix_config(&["https://x"], &[]))
            .is_none()
    );
    assert!(loaded.go_proxy(Some(A), &[] as &[&str]).is_none());
    assert!(loaded.env("X").is_none());
}

#[test]
fn allow_grammar() {
    let parse = |s: &str| AllowRequest::parse(s).unwrap();
    assert_eq!(parse("project"), AllowRequest::Grant(Grant::Project));
    assert_eq!(parse("hook"), AllowRequest::Bare(BareKind::Hook));
    assert_eq!(parse("nix-config"), AllowRequest::Bare(BareKind::NixConfig));
    assert_eq!(parse("go-proxy"), AllowRequest::Bare(BareKind::GoProxy));
    assert_eq!(
        parse(&format!("hook:.#devShells.x86_64-linux.default=sha256:{A}")),
        AllowRequest::Grant(Grant::hook(".", "devShells.x86_64-linux.default", A).unwrap())
    );
    // The last `=sha256:` splits, so attributes may hold `=`; flakes are
    // normalized and pins lowercased.
    assert_eq!(
        parse(&format!(
            "hook:./nix/#devShells.x.\"a=b\"=sha256:{}",
            B.to_uppercase()
        )),
        AllowRequest::Grant(Grant::Hook {
            flake: "nix".into(),
            attribute: "devShells.x.\"a=b\"".into(),
            sha256: B.into(),
        })
    );
    assert_eq!(
        parse(&format!("nix-config=sha256:{A}")),
        AllowRequest::NixConfig { digest: A.into() }
    );
    assert_eq!(
        parse(&format!("go-proxy=sha256:{B}")),
        AllowRequest::Grant(Grant::go_proxy_sum(B).unwrap())
    );
    assert_eq!(
        parse("go-proxy:module=github.com/acme-public/*"),
        AllowRequest::Grant(Grant::go_proxy_module("github.com/acme-public/*").unwrap())
    );
    assert_eq!(
        parse("env:PYTHONPATH"),
        AllowRequest::Grant(Grant::env("PYTHONPATH").unwrap())
    );
    assert_eq!("project".parse::<AllowRequest>().unwrap(), parse("project"));

    // Display gives the argument back.
    for grant in [
        Grant::Project,
        Grant::hook("nix", "devShells.x.ci", A).unwrap(),
        Grant::go_proxy_sum(B).unwrap(),
        Grant::go_proxy_module("example.com/m").unwrap(),
        Grant::env("Path").unwrap(),
    ] {
        assert_eq!(parse(&grant.to_string()), AllowRequest::Grant(grant));
    }

    for bad in [
        "".to_owned(),
        "projects".to_owned(),
        "Project".to_owned(),
        "env".to_owned(),
        "env:".to_owned(),
        "env:1A".to_owned(),
        "hook:".to_owned(),
        "hook:.#attr".to_owned(),
        format!("hook:attr=sha256:{A}"),
        format!("hook:.#=sha256:{A}"),
        format!("hook:../x#a=sha256:{A}"),
        format!("hook:/abs#a=sha256:{A}"),
        "hook:.#a=sha256:abc".to_owned(),
        format!("hook:.#a=sha256:{A}0"),
        "nix-config=sha256:".to_owned(),
        format!("nix-config=sha1:{A}"),
        format!("go-proxy=sha256:{}", "g".repeat(64)),
        "go-proxy:module=".to_owned(),
        "go-proxy:module=*".to_owned(),
        "go-proxy:module=a/*/b".to_owned(),
        "go-proxy:pattern=a/*".to_owned(),
        "trust".to_owned(),
    ] {
        assert!(
            matches!(AllowRequest::parse(&bad), Err(Error::Invalid(_))),
            "{bad:?}"
        );
    }
}

#[test]
fn revoke_grammar() {
    let parse = |s: &str| Revoke::parse(s).unwrap();
    assert_eq!(parse("hook"), Revoke::AllHooks);
    assert_eq!(parse("nix-config"), Revoke::AllNixConfig);
    assert_eq!(parse("go-proxy"), Revoke::AllGoProxy);
    assert_eq!(parse("project"), Revoke::Grant(Grant::Project));
    assert_eq!(
        parse("hook:.#devShells.x.ci"),
        Revoke::Hook {
            flake: ".".into(),
            attribute: "devShells.x.ci".into(),
            sha256: None,
        }
    );
    assert_eq!(
        parse(&format!("hook:nix#a=sha256:{A}")),
        Revoke::Hook {
            flake: "nix".into(),
            attribute: "a".into(),
            sha256: Some(A.into()),
        }
    );
    assert_eq!(
        parse(&format!("nix-config=sha256:{B}")),
        Revoke::NixConfig { digest: B.into() }
    );
    assert_eq!(
        parse("env:path"),
        Revoke::Grant(Grant::env("path").unwrap())
    );
    // `=sha256:` inside a quoted attribute is part of the attribute.
    let quoted = r#"devShells.x."ci=sha256:notes""#;
    assert_eq!(
        parse(&format!("hook:.#{quoted}")),
        Revoke::Hook {
            flake: ".".into(),
            attribute: quoted.into(),
            sha256: None,
        }
    );
    assert_eq!(
        parse(&format!("hook:.#{quoted}=sha256:{A}")),
        Revoke::Hook {
            flake: ".".into(),
            attribute: quoted.into(),
            sha256: Some(A.into()),
        }
    );
    let escaped = r#"devShells.x."a\"=sha256:b""#;
    assert_eq!(
        parse(&format!("hook:.#{escaped}")),
        Revoke::Hook {
            flake: ".".into(),
            attribute: escaped.into(),
            sha256: None,
        }
    );
    for bad in [
        "",
        "hook:",
        "hook:attr",
        &format!("hook:.=sha256:{A}"),
        &format!("hook:.#{quoted}=sha256:notes"),
        "env:",
        "go-proxy:module=*",
        "all",
    ] {
        assert!(Revoke::parse(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn revoke_and_untrust() {
    let f = fixture();
    assert_eq!(f.store.revoke(&f.root, &Revoke::AllHooks).unwrap(), 0);
    assert!(!f.store.untrust(&f.root).unwrap());
    assert!(!f.store.dir().exists(), "revoke and untrust create nothing");

    for grant in [
        Grant::Project,
        Grant::hook(".", "a", A).unwrap(),
        Grant::hook(".", "b", A).unwrap(),
        Grant::hook("sub", "a", A).unwrap(),
        Grant::go_proxy_sum(A).unwrap(),
        Grant::go_proxy_module("example.com/*").unwrap(),
        Grant::env("PYTHONPATH").unwrap(),
        Grant::NixConfig(nix_config(&["https://x"], &[])),
    ] {
        f.allow(grant);
    }
    let revoke = |s: &str| f.store.revoke(&f.root, &Revoke::parse(s).unwrap()).unwrap();

    assert_eq!(revoke(&format!("hook:.#a=sha256:{B}")), 0, "pin differs");
    assert_eq!(revoke("hook:.#a"), 1);
    assert!(f.load().hook(".", "b", A).is_some());
    assert_eq!(revoke("hook"), 2);
    assert!(f.load().hook("sub", "a", A).is_none());
    assert_eq!(revoke("env:pythonpath"), 1);
    assert_eq!(revoke("go-proxy"), 2);
    let digest = nix_config(&["https://x"], &[]).digest();
    assert_eq!(revoke(&format!("nix-config=sha256:{digest}")), 1);
    assert_eq!(
        f.load().grants().cloned().collect::<Vec<_>>(),
        [Grant::Project]
    );
    assert_eq!(revoke("project"), 1);
    assert!(f.load().grants().next().is_none());
    assert!(f.file().exists());

    f.allow(Grant::Project);
    f.allow(Grant::env("X").unwrap());
    assert!(f.store.untrust(&f.root).unwrap());
    assert!(!f.file().exists());
    assert!(f.load().entries().is_empty());
    assert!(!f.store.untrust(&f.root).unwrap());
}

#[test]
fn grants_digest_covers_kind_and_pin_only() {
    let hook = Grant::hook(".", "a", A).unwrap();
    let env = Grant::env("X").unwrap();
    let d = grants_digest([&Grant::Project, &hook, &env]);
    assert_eq!(d, grants_digest([&env, &hook, &Grant::Project, &hook]));
    assert_ne!(d, grants_digest([&Grant::Project, &hook]));
    assert_ne!(
        d,
        grants_digest([&Grant::Project, &Grant::hook(".", "a", B).unwrap(), &env])
    );
    assert_eq!(
        hook.canonical_json(),
        format!(r#"{{"attribute":"a","flake":".","kind":"hook","sha256":"{A}"}}"#)
    );
    assert_eq!(
        Grant::NixConfig(nix_config(&["b", "a"], &["k"])).canonical_json(),
        r#"{"kind":"nix-config","substituters":["a","b"],"trusted_public_keys":["k"]}"#
    );
    // `[{"kind":"project"}]`
    assert_eq!(
        grants_digest([&Grant::Project]),
        sha256_hex(br#"[{"kind":"project"}]"#)
    );

    // `granted` and `via` do not enter it.
    let f = fixture();
    f.allow(Grant::Project);
    let first = grants_digest(f.load().grants());
    f.store.untrust(&f.root).unwrap();
    f.store
        .allow(&f.root, Grant::Project, "mise 2026.12.4")
        .unwrap();
    assert_eq!(grants_digest(f.load().grants()), first);
}

#[test]
fn roots_must_be_absolute_and_canonical() {
    let f = fixture();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let bad_roots = [
        "relative/app",
        "/home/u/app/",
        "/home/u/./app",
        "/home/u/../app",
        "//home/u",
    ];
    #[cfg(target_os = "windows")]
    let bad_roots = [
        r"relative\app",
        r"C:\Users\u\app\",
        r"C:\Users\u\.\app",
        r"C:\Users\u\..\app",
        r"C:\Users\\u\app",
    ];
    for bad in bad_roots {
        assert!(
            matches!(f.store.load(Path::new(bad)), Err(Error::Invalid(_))),
            "{bad}"
        );
        assert!(f.store.allow(Path::new(bad), Grant::Project, "t").is_err());
    }
    assert!(TrustStore::new("relative").is_err());
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        assert!(TrustStore::new("/").is_err());
        assert!(TrustStore::new("/home/u/trust/..").is_err());
    }
    #[cfg(target_os = "windows")]
    {
        assert!(TrustStore::new(r"C:\").is_err());
        assert!(TrustStore::new(r"C:\Users\u\trust\..").is_err());
    }
}

#[test]
fn windows_root_normalization() {
    assert_eq!(
        normalize_windows_root(r"\\?\c:\Users\u\app"),
        r"C:\Users\u\app"
    );
    assert_eq!(
        normalize_windows_root(r"\\?\C:\Users\u\app"),
        r"C:\Users\u\app"
    );
    assert_eq!(normalize_windows_root(r"c:\Users\u\app"), r"C:\Users\u\app");
    assert_eq!(normalize_windows_root(r"C:\Users\u\app"), r"C:\Users\u\app");
    assert_eq!(
        normalize_windows_root(r"\\?\UNC\server\share\app"),
        r"\\?\UNC\server\share\app"
    );
}

#[cfg(target_os = "windows")]
#[test]
fn equivalent_windows_roots_share_grants() {
    let f = fixture();
    assert!(f.allow(Grant::Project));
    for spelling in [
        r"\\?\c:\Users\u\src\app",
        r"\\?\C:\Users\u\src\app",
        r"c:\Users\u\src\app",
        r"C:\Users\u\src\app",
    ] {
        let p = Path::new(spelling);
        assert_eq!(project_id(p).unwrap(), project_id(&f.root).unwrap());
        let loaded = f.store.load(p).unwrap();
        assert!(loaded.project().is_some(), "{spelling}");
        assert_eq!(loaded.root(), Path::new(ROOT), "{spelling}");
    }
}

#[test]
fn a_file_too_large_to_read_is_never_written() {
    let f = fixture();
    f.allow(Grant::Project);
    let before = fs::read(f.file()).unwrap();
    let via = "v".repeat(4 << 20);
    let err = f.store.allow(&f.root, Grant::env("X").unwrap(), &via);
    assert!(matches!(err, Err(Error::Invalid(_))), "{err:?}");
    assert_eq!(fs::read(f.file()).unwrap(), before);
    assert!(f.allow(Grant::env("X").unwrap()));
}

/// Under a umask that takes even the owner's access, the store still comes
/// out private and usable: directories 0700, the lock and file 0600, and a
/// second write can reopen the lock. A umask is per process, so the test
/// runs again in a child that sets it.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn creates_a_usable_store_under_any_umask() {
    const CHILD: &str = "MISE_PKG_TRUST_TEST_UMASK";
    if std::env::var_os(CHILD).is_some() {
        let f = fixture();
        fs::create_dir_all(f.store.dir().parent().unwrap()).unwrap();
        rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o777));
        assert!(f.allow(Grant::Project));
        assert!(f.allow(Grant::env("X").unwrap()));
        let v1 = f.store.dir().join("v1");
        for dir in [f.store.dir().to_owned(), v1.clone(), v1.join("projects")] {
            assert_eq!(mode(&dir), 0o700, "{}", dir.display());
        }
        assert_eq!(mode(&v1.join("lock")), 0o600);
        assert_eq!(mode(&f.file()), 0o600);
        assert!(f.load().env("X").is_some());
        return;
    }
    let name = "tests::creates_a_usable_store_under_any_umask";
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([name, "--exact", "--test-threads=1"])
        .env(CHILD, "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn trust_dir_resolution() {
    let o = |s: &'static str| Some(OsStr::new(s));
    assert_eq!(
        trust_dir(o("/t"), o("/x"), o("/h")).unwrap(),
        PathBuf::from("/t")
    );
    assert!(trust_dir(o("t"), o("/x"), o("/h")).is_err());
    assert_eq!(
        trust_dir(o(""), o("/x"), o("/h")).unwrap(),
        PathBuf::from("/x/jdix/trust")
    );
    assert_eq!(
        trust_dir(None, o("x"), o("/h")).unwrap(),
        PathBuf::from("/h/.local/state/jdix/trust")
    );
    assert_eq!(
        trust_dir(None, None, o("/h")).unwrap(),
        PathBuf::from("/h/.local/state/jdix/trust")
    );
    assert!(trust_dir(None, None, o("h")).is_err());
    assert!(trust_dir(None, None, None).is_err());
}

#[cfg(target_os = "windows")]
#[test]
fn trust_dir_resolution() {
    let o = |s: &'static str| Some(OsStr::new(s));
    assert_eq!(
        trust_dir(o(r"C:\t"), o(r"C:\Users\u\AppData\Local")).unwrap(),
        PathBuf::from(r"C:\t")
    );
    assert!(trust_dir(o("t"), o(r"C:\Users\u\AppData\Local")).is_err());
    assert_eq!(
        trust_dir(o(""), o(r"C:\Users\u\AppData\Local")).unwrap(),
        PathBuf::from(r"C:\Users\u\AppData\Local\jdix\state\trust")
    );
    assert_eq!(
        trust_dir(None, o(r"C:\Users\u\AppData\Local")).unwrap(),
        PathBuf::from(r"C:\Users\u\AppData\Local\jdix\state\trust")
    );
    assert!(trust_dir(None, o(r"relative\local")).is_err());
    assert!(trust_dir(None, None).is_err());
}

#[test]
fn timestamps_are_rfc3339_utc() {
    let at = |secs| rfc3339_utc(UNIX_EPOCH + Duration::from_secs(secs));
    assert_eq!(at(0), "1970-01-01T00:00:00Z");
    assert_eq!(at(951_782_400), "2000-02-29T00:00:00Z");
    assert_eq!(at(1_797_711_303), "2026-12-19T20:15:03Z");
    assert_eq!(at(4_107_628_799), "2100-03-01T23:59:59Z");
}
