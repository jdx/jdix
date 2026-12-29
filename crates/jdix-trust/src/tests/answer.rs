//! The shared answer: the pair of entries, the refusal file and their order.
use super::super::answer::STEP;
use super::super::store::{FAULT, NO_FLUSH, sys};
use super::*;
use Answer::{ContentsOnly, Declined, Revoked, Trusted};
use serde_json::{Value, json};

const VIA: &str = "jdix 1.4.0";
const ATTR: &str = "devShells.x86_64-linux.default";

/// The fixtures of one release, in the order of [files_written_by_released_versions].
macro_rules! release {
    ($version:literal) => {
        release!($version: "grants", "hook", "yes-allow-env", "yes-revoke-project",
            "yes-revoke-project-trust", "contents-revoke-project",
            "contents-revoke-project-trust", "no-trust")
    };
    ($version:literal: $($name:literal),*) => {
        [$(include_str!(concat!("../../tests/fixtures/", $version, "/", $name, ".json"))),*]
    };
}
const RELEASES: [[&str; 8]; 4] = [
    release!("1.0.0"),
    release!("1.1.0"),
    release!("1.2.0"),
    release!("1.3.0"),
];

impl Fixture {
    fn answer(&self) -> Option<Answer> {
        self.store.answer(&self.root).unwrap()
    }

    fn set(&self, answer: Answer) -> bool {
        self.store.set_answer(&self.root, answer, VIA).unwrap()
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn try_set(&self, answer: Answer) -> Result<()> {
        self.store.set_answer(&self.root, answer, VIA).map(drop)
    }

    fn contents(&self, sha256: &str) -> bool {
        self.store
            .contents_trusted(&self.root, ".", ATTR, sha256)
            .unwrap()
    }

    fn trust_contents(&self, sha256: &str) -> bool {
        self.store
            .trust_contents(&self.root, ".", ATTR, sha256, VIA)
            .unwrap()
    }

    fn refusal_file(&self) -> PathBuf {
        let name = self.file().file_name().unwrap().to_owned();
        self.store.dir().join("v1/refusals").join(name)
    }

    /// Put `bytes` in the project file's place, as an older release would.
    fn put_project(&self, bytes: &[u8]) {
        if !self.file().exists() {
            self.allow(Grant::Project);
        }
        fs::write(self.file(), bytes).unwrap();
    }

    fn put_refusal(&self, bytes: &[u8]) {
        if !self.refusal_file().exists() {
            self.set(Revoked);
        }
        fs::write(self.refusal_file(), bytes).unwrap();
    }

    /// A project file with these entries.
    fn put_entries(&self, entries: &[Value]) {
        let file = json!({ "format": 1, "root": ROOT, "grants": entries });
        self.put_project(&serde_json::to_vec(&file).unwrap());
    }

    /// Both files as a crash between the two writes of a no leaves them.
    fn crash_in_a_no(&self) {
        self.set(Trusted);
        self.trust_contents(A);
        crash_next();
        self.store.set_answer(&self.root, Revoked, VIA).unwrap_err();
        assert!(self.file().exists() && self.refusal_file().exists());
    }
}

/// Run `step` between the two files of the next call on this thread.
fn at_step(step: impl FnOnce() + 'static) {
    STEP.set(Some(Box::new(move || {
        step();
        Ok(())
    })));
}

fn crash_next() {
    STEP.set(Some(Box::new(|| Err(Error::invalid("crash")))));
}

fn project(granted: &str, via: &str) -> Value {
    json!({ "kind": "project", "granted": granted, "via": via })
}

fn trust(granted: &str, via: &str) -> Value {
    json!({ "kind": "trust", "answer": "trusted", "granted": granted, "via": via })
}

const T1: &str = "2026-12-23T10:00:00Z";
const T2: &str = "2026-12-23T10:00:01Z";

#[test]
fn each_answer_replaces_the_one_before() {
    let f = fixture();
    // Reading creates nothing.
    assert_eq!(f.answer(), None);
    assert_eq!(f.store.refusal(&f.root).unwrap(), None);
    assert!(!f.contents(A));
    assert!(!f.store.clear_revoked(&f.root).unwrap());
    assert!(!f.store.dir().exists());

    for from in [Trusted, Declined, Revoked] {
        for to in [Trusted, Declined, Revoked] {
            f.set(from);
            assert_eq!(f.set(to), from != to, "{from:?} {to:?}");
            assert_eq!(f.answer(), Some(to));
            assert_eq!(f.file().exists(), to == Trusted);
            assert_eq!(f.refusal_file().exists(), to != Trusted);
            let refusal = f.store.refusal(&f.root).unwrap();
            assert_eq!(refusal, (to != Trusted).then_some(to));
            let answered = f.store.answered(&f.root).unwrap().unwrap();
            assert_eq!(answered.answer(), to);
            assert_eq!(answered.via(), Some(VIA));
            assert_eq!(answered.granted().unwrap().len(), 20);
        }
    }
    assert!(matches!(
        f.store.set_answer(&f.root, ContentsOnly, VIA),
        Err(Error::Invalid(_))
    ));

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        assert_eq!(mode(&f.refusal_file()), 0o600);
        assert_eq!(mode(f.refusal_file().parent().unwrap()), 0o700);
    }
    let refusals = f.refusal_file().parent().unwrap().to_path_buf();
    assert_eq!(fs::read_dir(refusals).unwrap().count(), 1);
}

#[test]
fn the_files_are_as_documented() {
    let f = fixture();
    f.set(Trusted);
    let raw = f.raw();
    let entries = raw["grants"].as_array().unwrap();
    let granted = entries[0]["granted"].as_str().unwrap();
    assert_eq!(entries, &[project(granted, VIA), trust(granted, VIA)]);
    assert!(f.load().entries()[1].grant().is_none());

    f.trust_contents(A);
    assert_eq!(f.raw()["grants"][2]["sha256"], A);
    assert_eq!(f.raw()["grants"][2]["kind"], "contents");
    assert_eq!(f.raw()["grants"][2]["flake"], ".");
    assert_eq!(f.raw()["grants"][2]["attribute"], ATTR);

    f.set(Declined);
    let bytes = fs::read(f.refusal_file()).unwrap();
    assert_eq!(bytes.last(), Some(&b'\n'));
    let raw: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        raw,
        json!({ "format": 1, "root": ROOT, "answer": "declined",
                "granted": raw["granted"], "via": VIA })
    );
}

#[test]
fn an_answer_is_for_one_exact_directory() {
    let f = fixture();
    let (parent, child) = (f.root.parent().unwrap(), f.root.join("sub"));
    for answer in [Trusted, Declined] {
        f.set(answer);
        for other in [parent, &child] {
            assert_eq!(f.store.answer(other).unwrap(), None);
            assert_eq!(f.store.refusal(other).unwrap(), None);
        }
    }
    assert!(f.store.answer(Path::new("relative")).is_err());
    assert!(f.store.refusal(Path::new("relative")).is_err());
}

/// What each release wrote alone, and after an answer from this crate.
#[test]
fn files_written_by_released_versions() {
    for [
        grants,
        hook,
        allow_env,
        revoked,
        revoked_then_trust,
        contents,
        contents_then_trust,
        after_no,
    ] in RELEASES
    {
        let f = fixture();
        let put = |text: &str| {
            let mut file: Value = serde_json::from_str(text).unwrap();
            file["root"] = ROOT.into();
            f.put_project(&serde_json::to_vec(&file).unwrap());
        };

        // Old grants keep their meaning and are not the new answer.
        put(grants);
        assert_eq!(f.answer(), None);
        assert!(!f.contents(A));
        let caches = nix_config(
            &["https://cache.example.org"],
            &["cache.example.org-1:AAAA"],
        );
        let old = f.load();
        assert!(old.project().is_some() && old.env("PYTHONPATH").is_some());
        assert!(
            old.go_proxy(None, &["github.com/acme-public/x@v1.0.0"])
                .is_some()
        );
        assert!(old.nix_config(&caches).is_some());
        // A yes leaves them alone, and a no takes them.
        f.set(Trusted);
        assert_eq!(f.answer(), Some(Trusted));
        assert_eq!(f.load().entries().len(), old.entries().len() + 1);
        assert!(f.load().nix_config(&caches).is_some());
        assert!(f.load().env("PYTHONPATH").is_some());
        f.set(Revoked);
        assert!(f.load().entries().is_empty());

        f.store.clear_revoked(&f.root).unwrap();
        put(allow_env);
        assert_eq!(f.answer(), Some(Trusted));

        // Its `--revoke project` takes the yes back; a later `trust` of the
        // same release doesn't bring it back, but a new yes does.
        for text in [revoked, revoked_then_trust] {
            put(text);
            let answered = f.store.answered(&f.root).unwrap().unwrap();
            assert_eq!(answered.answer(), Revoked);
            assert_eq!((answered.via(), answered.granted()), (None, None));
            // It is no refusal file.
            assert_eq!(f.store.refusal(&f.root).unwrap(), None);
            assert!(f.set(Trusted));
            assert_eq!(f.answer(), Some(Trusted));
        }

        // The same for a yes to exact contents. One attribute approved again
        // doesn't bring the other back.
        for text in [contents, contents_then_trust] {
            for again in [false, true] {
                put(text);
                assert_eq!(f.load().entries()[0].kind(), "contents");
                assert_eq!(f.load().entries()[1].kind(), "contents");
                assert_eq!(f.answer(), Some(Revoked));
                assert!(!f.contents(A));
                if again {
                    assert!(
                        f.store
                            .trust_contents(&f.root, "sub", ATTR, A, VIA)
                            .unwrap()
                    );
                    assert_eq!(f.answer(), Some(ContentsOnly));
                } else {
                    f.set(Trusted);
                }
                assert!(!f.contents(A));
            }
        }

        put(hook);
        assert_eq!(f.answer(), None);
        let pin = sha256_hex(b"echo hi");
        assert!(f.load().hook(".", ATTR, &pin).is_some());
        assert!(!f.store.contents_trusted(&f.root, ".", ATTR, &pin).unwrap());
        f.set(Trusted);
        assert!(f.load().hook(".", ATTR, &pin).is_some());

        // Its `trust` doesn't end a no, and leaves nothing behind for the end.
        f.set(Declined);
        put(after_no);
        assert_eq!(f.answer(), Some(Declined));
        assert!(!f.contents(A));
        assert!(f.trust_contents(A));
        assert_eq!(f.load().entries().len(), 2);
    }
}

#[test]
fn a_yes_counts_only_with_its_partner() {
    let f = fixture();
    let cases: &[(&[Value], Option<Answer>)] = &[
        (&[project(T1, VIA), trust(T1, VIA)], Some(Trusted)),
        (&[trust(T1, VIA), project(T1, VIA)], Some(Trusted)),
        (&[project(T1, VIA)], None),
        (&[trust(T1, VIA)], Some(Revoked)),
        (&[project(T2, VIA), trust(T1, VIA)], Some(Revoked)),
        (&[project(T1, "mise 1"), trust(T1, VIA)], Some(Revoked)),
        // What an older release writes can't complete a pair, not even one
        // that a faulty tool recorded under its name.
        (
            &[project(T1, "jdix trust"), trust(T1, "jdix trust")],
            Some(Revoked),
        ),
        // One of two may mean something else.
        (
            &[project(T1, VIA), trust(T1, VIA), trust(T2, VIA)],
            Some(Revoked),
        ),
        // Values that are missing are not the same values.
        (
            &[
                json!({ "kind": "project" }),
                json!({ "kind": "trust", "answer": "trusted" }),
            ],
            Some(Revoked),
        ),
        // A partner that is narrower in a way this version doesn't know.
        (
            &[
                json!({ "kind": "project", "granted": T1, "via": VIA, "only": "x" }),
                trust(T1, VIA),
            ],
            Some(Revoked),
        ),
    ];
    for (entries, expected) in cases {
        f.put_entries(entries);
        assert_eq!(f.answer(), *expected, "{entries:?}");
        // Forgetting a revocation never makes a yes of it.
        let cleared = f.store.clear_revoked(&f.root).unwrap();
        // One that isn't understood stays.
        let understood = entries.iter().all(|e| e.get("granted").is_some());
        let clears = *expected == Some(Revoked) && understood;
        assert_eq!(cleared, clears, "{entries:?}");
        let left = if cleared { None } else { *expected };
        assert_eq!(f.answer(), left, "{entries:?}");
    }
}

#[test]
fn what_is_not_understood_is_never_a_yes() {
    let f = fixture();
    for trust in [
        json!({ "kind": "trust", "answer": "trusted", "granted": T1, "via": VIA, "until": "x" }),
        json!({ "kind": "trust", "answer": "maybe", "granted": T1, "via": VIA }),
        json!({ "kind": "trust", "answer": "Trusted", "granted": T1, "via": VIA }),
        json!({ "kind": "trust", "answer": true, "granted": T1, "via": VIA }),
        json!({ "kind": "trust", "granted": T1, "via": VIA }),
    ] {
        f.put_entries(&[project(T1, VIA), trust.clone()]);
        assert_eq!(f.answer(), Some(Revoked), "{trust}");
        // It may be a no of a later version.
        assert!(!f.store.clear_revoked(&f.root).unwrap());
        assert_eq!(f.answer(), Some(Revoked));
        // An explicit yes replaces it.
        assert!(f.set(Trusted));
        assert_eq!(f.answer(), Some(Trusted));
    }

    // A top-level field may narrow everything below it. It isn't dropped by a
    // yes, which would then say more than is recorded.
    let contents = json!({ "kind": "contents", "flake": ".", "attribute": ATTR, "sha256": A,
                           "granted": T1, "via": VIA });
    f.put_project(
        &serde_json::to_vec(&json!({ "format": 1, "root": ROOT, "paused": true,
            "grants": [project(T1, VIA), trust(T1, VIA), contents] }))
        .unwrap(),
    );
    assert_eq!(f.answer(), Some(Revoked));
    assert!(!f.contents(A));
    assert!(!f.store.clear_revoked(&f.root).unwrap());
    let before = fs::read(f.file()).unwrap();
    assert!(
        f.store
            .set_answer(&f.root, Trusted, VIA)
            .unwrap_err()
            .is_unreadable_record()
    );
    assert!(f.store.trust_contents(&f.root, ".", ATTR, A, VIA).is_err());
    assert_eq!(fs::read(f.file()).unwrap(), before);
    f.put_project(
        &serde_json::to_vec(&json!({ "format": 1, "root": ROOT, "paused": true,
            "grants": [project(T1, VIA), contents] }))
        .unwrap(),
    );
    assert_eq!(f.answer(), None);
    assert!(!f.contents(A));

    // A project file that isn't understood is an error, and one that the
    // caller can tell from an unusable store.
    for bytes in [
        &b"{"[..],
        b"",
        br#"{"format":2}"#,
        br#"{"format":1,"root":"/elsewhere","grants":[]}"#,
    ] {
        f.put_project(bytes);
        assert!(f.store.answer(&f.root).unwrap_err().is_unreadable_record());
        assert!(f.store.contents_trusted(&f.root, ".", ATTR, A).is_err());
        assert!(f.store.set_answer(&f.root, Trusted, VIA).is_err());
        assert_eq!(f.store.refusal(&f.root).unwrap(), None);
    }
    // A no can still be recorded, and then counts instead of the error.
    assert!(f.set(Declined));
    f.put_project(b"{");
    assert_eq!(f.answer(), Some(Declined));
}

#[test]
fn a_refusal_file_is_a_no_whatever_is_in_it() {
    let good = json!({ "format": 1, "root": ROOT, "answer": "declined",
                       "granted": T1, "via": VIA });
    let with = |key: &str, value: Value| {
        let mut file = good.clone();
        file[key] = value;
        serde_json::to_vec(&file).unwrap()
    };
    let mut without_via = good.clone();
    without_via.as_object_mut().unwrap().remove("via");
    let padded = |len: usize| {
        let mut bytes = serde_json::to_vec(&good).unwrap();
        bytes.resize(len, b' ');
        bytes
    };

    let f = fixture();
    for (bytes, expected) in [
        (serde_json::to_vec(&good).unwrap(), Declined),
        (padded(64 << 10), Declined),
        (padded((64 << 10) + 1), Revoked),
        (with("answer", "trusted".into()), Revoked),
        (with("answer", "contents".into()), Revoked),
        (with("answer", "later".into()), Revoked),
        (with("answer", Value::Null), Revoked),
        (with("until", T2.into()), Revoked),
        (with("format", 2.into()), Revoked),
        (with("format", "1".into()), Revoked),
        (with("root", "/elsewhere".into()), Revoked),
        (serde_json::to_vec(&without_via).unwrap(), Revoked),
        (b"[]".to_vec(), Revoked),
        (b"{".to_vec(), Revoked),
        (Vec::new(), Revoked),
        (b"[".repeat(60_000), Revoked),
    ] {
        let text = String::from_utf8_lossy(&bytes[..bytes.len().min(200)]).into_owned();
        // Beside a yes, which it overrules.
        f.set(Trusted);
        f.trust_contents(A);
        let yes = fs::read(f.file()).unwrap();
        f.put_refusal(&bytes);
        f.put_project(&yes);
        assert_eq!(f.answer(), Some(expected), "{text}");
        assert_eq!(f.store.refusal(&f.root).unwrap(), Some(expected), "{text}");
        assert!(!f.contents(A), "{text}");
        // It may be a no of a later version, so only a yes ends it.
        assert!(!f.store.clear_revoked(&f.root).unwrap(), "{text}");
        assert_eq!(f.answer(), Some(expected), "{text}");
        assert!(f.set(Trusted));
        assert_eq!(f.answer(), Some(Trusted));
        assert!(!f.contents(A), "{text}");
    }

    // An unclear one becomes the no that is asked for.
    f.put_refusal(b"{");
    assert!(f.set(Revoked));
    assert_eq!(f.store.answered(&f.root).unwrap().unwrap().via(), Some(VIA));
    // Too long to be read again: refused rather than written.
    let long = "x".repeat(64 << 10);
    assert!(f.store.set_answer(&f.root, Declined, &long).is_err());
    assert_eq!(f.answer(), Some(Revoked));
}

/// A huge file costs its owner nothing and must not fill our memory.
#[test]
fn no_more_of_a_refusal_is_read_than_counts() {
    let f = fixture();
    f.put_refusal(&vec![b' '; 1 << 20]);
    let name = f.file().file_name().unwrap().to_str().unwrap().to_owned();
    let bytes = sys::read_unowned(&f.store, &name, 100).unwrap().unwrap();
    assert_eq!(bytes.len(), 101);
}

#[test]
fn clear_revoked_forgets_only_a_revocation() {
    let f = fixture();
    f.set(Declined);
    assert!(!f.store.clear_revoked(&f.root).unwrap());
    assert_eq!(f.answer(), Some(Declined));
    f.set(Trusted);
    assert!(!f.store.clear_revoked(&f.root).unwrap());
    assert_eq!(f.answer(), Some(Trusted));
    f.set(Revoked);
    assert!(f.store.clear_revoked(&f.root).unwrap());
    assert_eq!(f.answer(), None);
    assert!(!f.store.clear_revoked(&f.root).unwrap());

    // Also in a store whose projects directory is gone.
    f.set(Revoked);
    fs::remove_dir(f.store.dir().join("v1/projects")).unwrap();
    assert!(f.store.clear_revoked(&f.root).unwrap());
    assert_eq!(f.answer(), None);

    // A yes taken back in the project file: other entries stay.
    f.put_entries(&[trust(T1, VIA), json!({ "kind": "mise:x" })]);
    assert!(f.store.clear_revoked(&f.root).unwrap());
    assert_eq!(f.answer(), None);
    assert_eq!(f.load().entries().len(), 1);
}

#[test]
fn contents_are_trusted_exactly() {
    let f = fixture();
    assert!(f.trust_contents(A));
    assert!(!f.trust_contents(&A.to_uppercase()));
    assert_eq!(f.answer(), Some(ContentsOnly));
    let answered = f.store.answered(&f.root).unwrap().unwrap();
    assert_eq!(answered.via(), Some(VIA));
    assert!(f.contents(A));
    assert!(!f.contents(B));
    let trusted = |flake, attribute| {
        f.store
            .contents_trusted(&f.root, flake, attribute, A)
            .unwrap()
    };
    assert!(trusted("./", ATTR));
    assert!(!trusted("sub", ATTR));
    assert!(!trusted(".", "devShells.x86_64-linux.ci"));
    // Its partner is the narrow grant that older releases know.
    assert!(f.load().project().is_some());
    assert_eq!(f.load().grants().count(), 1);

    // A new digest replaces the old one of the same attribute only.
    let other = f.store.trust_contents(&f.root, "sub", ATTR, A, VIA);
    assert!(other.unwrap());
    assert!(f.trust_contents(B));
    assert!(f.contents(B) && !f.contents(A));
    assert!(trusted("sub", ATTR));

    // A plain yes is not one to these contents, and doesn't replace them.
    f.set(Trusted);
    assert_eq!(f.load().entries()[0].kind(), "project");
    assert_eq!(f.answer(), Some(Trusted));
    assert!(f.contents(B) && !f.contents(A));
    f.set(Declined);
    assert!(!f.contents(B));

    // A yes to contents ends a no, and brings no plain yes back.
    f.crash_in_a_no();
    assert!(f.trust_contents(B));
    assert_eq!(f.answer(), Some(ContentsOnly));
    assert!(f.contents(B) && !f.contents(A));
    f.put_entries(&[trust(T1, VIA)]);
    assert!(f.trust_contents(B));
    assert_eq!(f.answer(), Some(ContentsOnly));

    for (flake, attribute, sha256) in [("..", ATTR, A), (".", "", A), (".", ATTR, "abc")] {
        let set = f
            .store
            .trust_contents(&f.root, flake, attribute, sha256, VIA);
        assert!(matches!(set, Err(Error::Invalid(_))));
        let get = f.store.contents_trusted(&f.root, flake, attribute, sha256);
        assert!(matches!(get, Err(Error::Invalid(_))));
    }
}

#[test]
fn a_contents_entry_that_is_not_understood_counts_for_nothing() {
    let f = fixture();
    let good = json!({ "kind": "contents", "flake": ".", "attribute": ATTR, "sha256": A,
                       "granted": T1, "via": VIA });
    f.put_entries(&[project(T1, VIA), good.clone()]);
    assert!(f.contents(A));
    for (key, value) in [
        ("system", json!("x")),
        ("flake", json!("./")),
        ("sha256", json!(A.to_uppercase())),
        ("sha256", Value::Null),
        ("via", Value::Null),
    ] {
        let mut bad = good.clone();
        bad[key] = value;
        f.put_entries(&[project(T1, VIA), bad.clone()]);
        assert!(!f.contents(A), "{bad}");
        assert_eq!(f.answer(), None, "{bad}");
    }
    // Its partner may be neither missing nor narrower nor an older release's.
    for partner in [
        json!({ "kind": "mise:x" }),
        project(T1, "jdix trust"),
        json!({ "kind": "project", "granted": T1 }),
        json!({ "kind": "project", "via": VIA }),
        json!({ "kind": "project", "granted": T1, "via": VIA, "only": "x" }),
    ] {
        f.put_entries(&[partner.clone(), good.clone()]);
        assert!(!f.contents(A), "{partner}");
        assert_eq!(f.answer(), Some(Revoked), "{partner}");
    }
    // Nor does any beside a yes that was taken back.
    f.put_entries(&[project(T2, VIA), good, trust(T1, VIA)]);
    assert!(!f.contents(A));
    assert_eq!(f.answer(), Some(Revoked));
}

/// Whoever reads a record that is damaged or from a newer version learns which
/// file it is, and only an explicit yes or a no replaces it.
#[cfg(unix)]
#[test]
fn a_damaged_record_is_told_from_a_revoked_one() {
    use std::os::unix::fs::PermissionsExt;
    let yes = || Change::Trust;
    let exact = || Change::Contents(Contents::new(".", "a", A).unwrap());
    type Damage = fn(&Path);
    let damages: [(&str, Damage); 6] = [
        ("empty", |file| fs::write(file, "").unwrap()),
        ("newer", |file| fs::write(file, r#"{"format":9}"#).unwrap()),
        ("others", |file| {
            fs::write(file, "{").unwrap();
            fs::set_permissions(file, fs::Permissions::from_mode(0o666)).unwrap();
        }),
        ("closed", |file| {
            fs::write(file, "{").unwrap();
            fs::set_permissions(file, fs::Permissions::from_mode(0o0)).unwrap();
        }),
        ("link", |file| {
            let _ = fs::remove_file(file);
            std::os::unix::fs::symlink("/dev/null", file).unwrap();
        }),
        ("large", |file| {
            fs::write(file, vec![b' '; 5 << 20]).unwrap()
        }),
    ];
    for refusal in [true, false] {
        for (kind, damage) in damages {
            for change in [yes(), exact(), Change::Untrust, Change::Ignore] {
                let f = fixture();
                f.set(Declined);
                f.set(if refusal { Declined } else { Trusted });
                let file = if refusal { f.refusal_file() } else { f.file() };
                damage(&file);
                let case = format!("{kind} {refusal} {change:?}");
                match f.store.answered(&f.root) {
                    Ok(found) => {
                        let found = found.unwrap();
                        assert_eq!(found.answer(), Revoked, "{case}");
                        assert_eq!(found.not_understood(), Some(&*file), "{case}");
                    }
                    Err(err) => assert!(err.is_unreadable_record(), "{case}: {err}"),
                }
                // None of these is a user who names the project.
                for change in [
                    Change::AllowAll,
                    Change::AllowContents(Contents::new(".", "a", A).unwrap()),
                    Change::Allow(Grant::Project),
                ] {
                    let done = f.store.change(&f.root, None, change, VIA);
                    assert!(!matches!(done, Ok(Outcome::Done(_))), "{case}: {done:?}");
                }
                let expected = match &change {
                    Change::Trust => Trusted,
                    Change::Contents(_) => ContentsOnly,
                    Change::Untrust => Revoked,
                    _ => Declined,
                };
                let newer =
                    !refusal && kind == "newer" && matches!(expected, Trusted | ContentsOnly);
                let done = f.store.change(&f.root, None, change, VIA);
                assert_eq!(done.is_err(), newer, "{case}: {done:?}");
                if !newer {
                    let now = f.store.answered(&f.root).unwrap().unwrap();
                    assert_eq!(now.answer(), expected, "{case}");
                    assert_eq!(now.not_understood(), None, "{case}");
                    let Ok(Outcome::Done(done)) = done else {
                        panic!("{case}: {done:?}");
                    };
                    assert_eq!(done.had_grants(), !refusal, "{case}");
                }
            }
        }
    }

    // What an older release leaves of a yes is understood.
    let f = fixture();
    f.put_entries(&[trust(T1, VIA)]);
    let found = f.store.answered(&f.root).unwrap().unwrap();
    assert_eq!((found.answer(), found.not_understood()), (Revoked, None));
    let maybe = json!({ "kind": "trust", "answer": "maybe", "granted": T1, "via": VIA });
    f.put_entries(&[project(T1, VIA), maybe]);
    let found = f.store.answered(&f.root).unwrap().unwrap();
    assert_eq!(found.not_understood(), Some(&*f.file()));
}

#[test]
fn no_yes_is_recorded_as_an_older_release_would() {
    let f = fixture();
    let old = "jdix trust";
    assert!(f.store.set_answer(&f.root, Trusted, old).is_err());
    assert!(f.store.trust_contents(&f.root, ".", ATTR, A, old).is_err());
    assert_eq!(f.answer(), None);
}

fn revoke_project(f: &Fixture) {
    let project = Revoke::parse("project").unwrap();
    assert_eq!(f.store.revoke(&f.root, &project).unwrap(), 1);
}

/// `--revoke project`, whose effect on the file is the same in each release.
#[test]
fn contents_that_were_taken_back_never_return() {
    let other = |f: &Fixture| f.store.contents_trusted(&f.root, "sub", ATTR, A).unwrap();
    let trust_other = |f: &Fixture| {
        f.store
            .trust_contents(&f.root, "sub", ATTR, A, VIA)
            .unwrap()
    };
    let taken_back = || {
        let f = fixture();
        f.trust_contents(A);
        trust_other(&f);
        assert!(f.contents(A) && other(&f));
        // Several approvals are still not a yes to the project.
        assert_eq!(f.answer(), Some(ContentsOnly));
        revoke_project(&f);
        assert!(!f.contents(A) && !other(&f));
        assert_eq!(f.answer(), Some(Revoked));
        f
    };

    let f = taken_back();
    f.store
        .allow(&f.root, Grant::Project, "jdix trust")
        .unwrap();
    assert!(!f.contents(A));
    assert_eq!(f.answer(), Some(Revoked));
    // Beside that older grant as well as without one.
    for f in [f, taken_back()] {
        assert!(trust_other(&f));
        assert!(!f.contents(A) && other(&f));
        assert_eq!(f.answer(), Some(ContentsOnly));
    }

    let f = taken_back();
    f.set(Trusted);
    assert!(!f.contents(A) && !other(&f));

    let f = taken_back();
    f.allow(Grant::Project);
    assert!(!f.contents(A) && !other(&f));
    // The no isn't forgotten either.
    assert_eq!(f.answer(), Some(Revoked));
    let f = taken_back();
    f.store.untrust(&f.root).unwrap();
    assert_eq!(f.answer(), Some(Revoked));
    assert!(!f.file().exists());

    let f = taken_back();
    assert!(f.store.clear_revoked(&f.root).unwrap());
    assert_eq!(f.answer(), None);
    f.allow(Grant::Project);
    assert!(!f.contents(A));

    // Beside a plain yes that is taken back along with them.
    let f = fixture();
    f.set(Trusted);
    f.trust_contents(A);
    revoke_project(&f);
    assert!(trust_other(&f));
    assert!(!f.contents(A) && other(&f));
    assert_eq!(f.answer(), Some(ContentsOnly));

    // A pair broken in another way, with a partner for the contents.
    let old = json!({ "kind": "contents", "flake": ".", "attribute": ATTR, "sha256": A,
                      "granted": T1, "via": VIA });
    let broken = [project(T2, VIA), trust(T1, VIA), old];
    f.put_entries(&broken);
    assert!(trust_other(&f));
    assert!(!f.contents(A) && other(&f));
    f.put_entries(&broken);
    assert!(f.store.clear_revoked(&f.root).unwrap());
    assert!(!f.contents(A));
}

#[test]
fn grants_that_were_taken_back_never_return() {
    let caches = nix_config(&["https://cache.example.org"], &[]);
    let grants = [
        Grant::NixConfig(caches.clone()),
        Grant::hook(".", ATTR, A).unwrap(),
        Grant::env("X").unwrap(),
        Grant::go_proxy_sum(B).unwrap(),
    ];
    type Write = fn(&Fixture) -> bool;
    let writes: [Write; 3] = [
        |f| f.set(Trusted),
        |f| f.trust_contents(A),
        |f| f.store.clear_revoked(&f.root).unwrap(),
    ];
    for (clears, write) in [(false, writes[0]), (false, writes[1]), (true, writes[2])] {
        for standing in [true, false] {
            let f = fixture();
            f.set(Trusted);
            for grant in &grants {
                f.allow(grant.clone());
            }
            let mut raw = f.raw();
            let entries = raw["grants"].as_array_mut().unwrap();
            entries.push(json!({ "kind": "mise:x" }));
            if standing {
                // Only the `trust` entry is missing.
                entries.retain(|e| e["kind"] != "trust");
            }
            f.write_raw(&raw);
            if !standing {
                revoke_project(&f);
            }
            assert_eq!(write(&f), !(clears && standing));
            let now = f.load();
            let kept: Vec<_> = grants
                .iter()
                .filter(|g| now.grants().any(|n| n == *g))
                .collect();
            assert_eq!(kept.len(), if standing { grants.len() } else { 0 });
            assert_eq!(now.nix_config(&caches).is_some(), standing);
            assert!(now.entries().iter().any(|e| e.kind() == "mise:x"));
        }
    }
}

/// `allow` with this version can use the same `via` in the same second.
#[test]
fn a_project_grant_never_completes_a_pair() {
    let f = fixture();
    for _ in 0..20 {
        f.set(Trusted);
        assert_eq!(
            f.store
                .revoke(&f.root, &Revoke::parse("project").unwrap())
                .unwrap(),
            1
        );
        assert_eq!(f.answer(), Some(Revoked));
        assert!(f.store.allow(&f.root, Grant::Project, VIA).unwrap());
        assert_eq!(f.answer(), Some(Revoked));
    }
}

#[test]
fn caches_need_their_own_yes() {
    let f = fixture();
    let caches = nix_config(&["https://cache.example.org"], &[]);
    f.set(Trusted);
    assert!(f.load().nix_config(&caches).is_none());
    f.allow(Grant::NixConfig(caches.clone()));
    assert!(f.load().nix_config(&caches).is_some());
    revoke_project(&f);
    assert!(f.load().nix_config(&caches).is_none());
    f.set(Trusted);
    assert!(f.load().nix_config(&caches).is_none());
}

/// A project's record as the rules say it should be.
#[derive(Clone, Debug, Default)]
struct Model {
    no: Option<Answer>,
    trusted: bool,
    contents: [Option<bool>; 2],
    /// A yes was taken back, and the project file shows it.
    broken: bool,
    /// The `project` grant, and whether an older release wrote it.
    project: Option<bool>,
    env: bool,
}

impl Model {
    fn start_yes(&mut self) {
        if self.no.is_some() {
            *self = Self::default();
        }
        self.end_broken();
        self.env &= self.project.is_some();
    }

    /// Nothing from before stays, also when `project` came back meanwhile.
    fn end_broken(&mut self) {
        if self.broken {
            *self = Self::default();
        }
    }

    /// [Change::Allow], before its grant. Returns false if it changes nothing.
    fn start_grant(&mut self) -> bool {
        if self.no == Some(Revoked) {
            *self = Self::default();
        }
        self.end_broken();
        self.no.is_none()
    }

    fn answer(&self) -> Option<Answer> {
        if self.no.is_some() {
            self.no
        } else if self.broken {
            Some(Revoked)
        } else if self.trusted {
            Some(Trusted)
        } else {
            self.contents
                .iter()
                .any(Option::is_some)
                .then_some(ContentsOnly)
        }
    }

    fn revoke_project(&mut self) {
        self.broken |= self.trusted || self.contents.iter().any(Option::is_some);
        self.project = None;
    }
}

/// Long random sequences of everything that can change a record, with the
/// effect that an older release has on the file.
#[test]
fn random_sequences_follow_the_rules() {
    let _no_flush = WithoutFlush::new();
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    let mut random = |below: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % below) as usize
    };
    let revoke = |f: &Fixture, what: &str| {
        let what = Revoke::parse(what).unwrap();
        f.store.revoke(&f.root, &what).unwrap();
    };
    let f = fixture();
    let mut model = Model::default();
    let mut log = Vec::new();
    for _ in 0..1600 {
        let before = f.answer();
        let (op, flake, digest) = (random(15), random(2), random(2) == 1);
        log.push((op, flake, digest));
        match op {
            0 => {
                f.set(Trusted);
                model.start_yes();
                if !model.trusted {
                    (model.trusted, model.project) = (true, Some(false));
                }
            }
            1 | 2 => {
                let no = if op == 1 { Declined } else { Revoked };
                f.set(no);
                model = Model {
                    no: Some(no),
                    ..Model::default()
                };
            }
            3 | 4 => {
                let name = [".", "sub"][flake];
                let digest_text = if digest { A } else { B };
                f.store
                    .trust_contents(&f.root, name, ATTR, digest_text, VIA)
                    .unwrap();
                model.start_yes();
                model.contents[flake] = Some(digest);
                model.project = Some(false);
            }
            5 => {
                f.store.clear_revoked(&f.root).unwrap();
                match model.no {
                    Some(Declined) => {}
                    Some(_) => model = Model::default(),
                    None if model.broken => model.start_yes(),
                    None => {}
                }
            }
            6 | 7 => {
                let old = op == 7;
                let via = if old { "jdix trust" } else { VIA };
                f.store.allow(&f.root, Grant::Project, via).unwrap();
                model.project = model.project.or(Some(old));
            }
            8 => {
                f.allow(Grant::env("X").unwrap());
                model.env = true;
            }
            9 => {
                revoke(&f, "project");
                model.revoke_project();
            }
            10 => {
                f.store.untrust(&f.root).unwrap();
                let no = if model.no.is_none() && model.broken {
                    Some(Revoked)
                } else {
                    model.no
                };
                model = Model {
                    no,
                    ..Model::default()
                };
            }
            12 => {
                change(&f, Change::Trust);
                if model.no.is_some() {
                    model = Model::default();
                }
                model.end_broken();
                if !model.trusted {
                    (model.trusted, model.project) = (true, Some(false));
                }
            }
            13 => {
                change(&f, Change::Allow(Grant::env("X").unwrap()));
                model.env |= model.start_grant();
            }
            14 => {
                change(&f, Change::Allow(Grant::Project));
                if model.start_grant() {
                    model.project = model.project.or(Some(true));
                }
            }
            _ if random(3) == 0 => {
                // `--untrust` of an older release.
                let _ = fs::remove_file(f.file());
                model = Model {
                    no: model.no,
                    ..Model::default()
                };
            }
            _ => {
                revoke(&f, "env:X");
                model.env = false;
            }
        }
        let last = &log[log.len().saturating_sub(12)..];
        let answer = f.answer();
        assert_eq!(answer, model.answer(), "{model:?} {last:?}");
        assert_eq!(f.store.refusal(&f.root).unwrap(), model.no, "{last:?}");
        for (flake, name) in [".", "sub"].into_iter().enumerate() {
            for digest in [A, B] {
                let counts = model.no.is_none()
                    && !model.broken
                    && model.contents[flake] == Some(digest == A);
                let trusted = f.store.contents_trusted(&f.root, name, ATTR, digest);
                assert_eq!(trusted.unwrap(), counts, "{model:?} {last:?}");
            }
        }
        let load = f.load();
        assert_eq!(load.project().is_some(), model.project.is_some());
        let env = model.env && model.project.is_some();
        assert_eq!(load.env("X").is_some(), env, "{model:?} {last:?}");
        // Whatever the model says: a no ends only by an explicit yes, by
        // `clear_revoked`, or by an older release that deletes its trace.
        if matches!(before, Some(Declined | Revoked)) && answer != before {
            let grant = before == Some(Revoked) && matches!(op, 13 | 14);
            assert!(grant || matches!(op, 0..=5 | 11 | 12), "{last:?}");
        }
    }
}

/// Let the operations that `fails` picks fail while `run` runs.
fn with_faults<T>(fails: impl FnMut(&str, &Path) -> bool + 'static, run: impl FnOnce() -> T) -> T {
    FAULT.set(Some(Box::new(fails)));
    let result = run();
    FAULT.take();
    result
}

/// Until this is dropped, the store of this thread doesn't wait for the disk. For tests that
/// change records thousands of times, which takes minutes on a busy disk. No test can
/// see whether something is on disk already, and [with_faults] still sees every `sync`.
struct WithoutFlush;

impl WithoutFlush {
    fn new() -> Self {
        NO_FLUSH.set(true);
        Self
    }
}

impl Drop for WithoutFlush {
    fn drop(&mut self) {
        NO_FLUSH.set(false);
    }
}

fn is_refusal(path: &Path) -> bool {
    path.parent().is_some_and(|p| p.ends_with("refusals"))
}

#[test]
fn a_full_disk_does_not_keep_a_yes() {
    let no = |f: &Fixture, answer| f.store.set_answer(&f.root, answer, VIA).unwrap_err();
    for answer in [Declined, Revoked] {
        let f = fixture();
        f.set(Trusted);
        f.trust_contents(A);
        let full = |what: &str, path: &Path| what == "write" && is_refusal(path);
        let error = with_faults(full, || no(&f, answer)).to_string();
        assert!(error.contains("no write"), "{error}");
        assert!(!error.contains("still stand"), "{error}");
        assert_eq!(f.answer(), None);
        assert!(!f.contents(A));
        assert!(f.set(answer));
        assert_eq!(f.answer(), Some(answer));

        // Nothing works: the error says what that means.
        f.set(Trusted);
        let error = with_faults(|what, _| what != "sync", || no(&f, answer)).to_string();
        assert!(error.contains("an earlier yes may still stand"), "{error}");
        assert_eq!(f.answer(), Some(Trusted));

        // A yes that was taken back leaves no trace but its own file.
        revoke_project(&f);
        with_faults(full, || no(&f, answer));
        assert_eq!(f.answer(), Some(Revoked));
        with_faults(full, || f.store.untrust(&f.root).unwrap_err());
        assert_eq!(f.answer(), Some(Revoked));

        // An older no still stands.
        f.set(Declined);
        with_faults(full, || {
            f.store.set_answer(&f.root, Revoked, VIA).unwrap_err()
        });
        assert_eq!(f.answer(), Some(Declined));
    }
}

/// A retry after a failed sync must not say that all is well without one.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_retry_repeats_a_failed_sync() {
    type Call = fn(&Fixture) -> Result<()>;
    // Start, call, and the directory that the call changes last.
    type Start = fn(&Fixture) -> bool;
    let calls: [(&str, Start, Call, &str); 9] = [
        ("no", |f| f.set(Trusted), |f| f.try_set(Revoked), "refusals"),
        ("no, v1", |f| f.set(Trusted), |f| f.try_set(Revoked), "v1"),
        (
            "no, yes",
            |f| f.set(Trusted),
            |f| f.try_set(Revoked),
            "projects",
        ),
        (
            "yes",
            |f| f.set(Revoked),
            |f| f.try_set(Trusted),
            "refusals",
        ),
        (
            "first yes",
            |f| f.allow(Grant::env("X").unwrap()),
            |f| f.try_set(Trusted),
            "projects",
        ),
        (
            "clear",
            |f| f.set(Revoked),
            |f| f.store.clear_revoked(&f.root).map(drop),
            "refusals",
        ),
        (
            "revoke",
            |f| f.set(Trusted),
            |f| {
                let project = Revoke::parse("project")?;
                f.store.revoke(&f.root, &project).map(drop)
            },
            "projects",
        ),
        (
            "allow",
            |f| f.allow(Grant::Project),
            |f| f.store.allow(&f.root, Grant::env("X")?, VIA).map(drop),
            "projects",
        ),
        (
            "untrust",
            |f| f.allow(Grant::Project),
            |f| f.store.untrust(&f.root).map(drop),
            "projects",
        ),
    ];
    for (name, start, call, dir) in calls {
        let f = fixture();
        start(&f);
        for _ in 0..3 {
            let fails = move |what: &str, path: &Path| what == "sync" && path.ends_with(dir);
            assert!(with_faults(fails, || call(&f)).is_err(), "{name}");
        }
        call(&f).unwrap();
    }
}

#[test]
fn a_key_that_is_there_twice_is_not_understood() {
    let f = fixture();
    let root = Value::from(ROOT);
    let pair = format!(r#"{},{}"#, project(T1, VIA), trust(T1, VIA));
    let put = |text: String| f.put_project(text.as_bytes());
    put(format!(r#"{{"format":1,"root":{root},"grants":[{pair}]}}"#));
    assert_eq!(f.answer(), Some(Trusted));
    for text in [
        format!(r#"{{"format":2,"format":1,"root":{root},"grants":[{pair}]}}"#),
        format!(r#"{{"format":1,"root":"/x","root":{root},"grants":[{pair}]}}"#),
        format!(r#"{{"format":1,"root":{root},"grants":[],"grants":[{pair}]}}"#),
        // Written in two ways, it is still the same key.
        format!(r#"{{"format":1,"root":{root},"\u0067rants":[],"grants":[{pair}]}}"#),
        format!(
            r#"{{"format":1,"root":{root},"grants":[{},{}]}}"#,
            project(T1, VIA),
            trust(T1, VIA)
                .to_string()
                .replace(r#""answer":"#, r#""answer":"declined","answer":"#)
        ),
        format!(
            r#"{{"format":1,"root":{root},"grants":[{pair},{{"kind":"mise:x","a":[{{"b":1,"b":1}}]}}]}}"#
        ),
    ] {
        put(text.clone());
        let error = f.store.answer(&f.root).unwrap_err();
        assert!(error.is_unreadable_record(), "{text}");
        assert!(f.store.load(&f.root).is_err(), "{text}");
    }
    let good = json!({ "format": 1, "root": ROOT, "answer": "declined",
                       "granted": T1, "via": VIA })
    .to_string();
    for (once, twice) in [
        (r#""answer":"#, r#""answer":"revoked","answer":"#),
        (r#""format":"#, r#""format":1,"format":"#),
    ] {
        f.put_refusal(good.as_bytes());
        assert_eq!(f.answer(), Some(Declined));
        f.put_refusal(good.replace(once, twice).as_bytes());
        assert_eq!(f.answer(), Some(Revoked));
        assert_eq!(f.store.refusal(&f.root).unwrap(), Some(Revoked));
    }
}

#[test]
fn only_trusted_is_trusted() {
    assert!(Trusted.is_trusted());
    for other in [ContentsOnly, Declined, Revoked] {
        assert!(!other.is_trusted());
    }
}

/// A link to a directory; on Windows a junction, which needs no privilege.
fn link_dir(target: &Path, link: &Path) {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    symlink(target, link).unwrap();
    #[cfg(target_os = "windows")]
    {
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .args([link, target])
            .output()
            .unwrap();
        assert!(made.status.success());
    }
}

#[test]
fn a_canonical_root_is_the_one_form() {
    let tmp = tempfile::tempdir().unwrap();
    let real = tmp.path().join("real");
    fs::create_dir(&real).unwrap();
    let root = canonical_root(&real).unwrap();
    project_id(&root).unwrap();
    assert!(!root.to_str().unwrap().starts_with(r"\\?\"));
    assert_eq!(canonical_root(&root).unwrap(), root);
    assert_eq!(canonical_root(&real.join("..").join("real")).unwrap(), root);
    link_dir(&real, &tmp.path().join("link"));
    assert_eq!(canonical_root(&tmp.path().join("link")).unwrap(), root);

    assert!(matches!(
        canonical_root(&tmp.path().join("missing")),
        Err(Error::Io { .. })
    ));
    fs::write(real.join("flake.nix"), "").unwrap();
    assert!(matches!(
        canonical_root(&real.join("flake.nix")),
        Err(Error::Invalid(_))
    ));
    // macOS has no such names.
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;
        let name = real.join(OsStr::from_bytes(b"\xff"));
        fs::create_dir(&name).unwrap();
        assert!(matches!(canonical_root(&name), Err(Error::Invalid(_))));
    }
}

/// The store takes the root as text, so what became of the directory makes no
/// difference.
#[test]
fn trust_can_be_taken_back_when_the_project_is_gone() {
    let replace: [fn(&Path); 5] = [
        |app| fs::remove_dir(app).unwrap(),
        |app| fs::remove_dir_all(app.parent().unwrap()).unwrap(),
        |app| {
            fs::remove_dir(app).unwrap();
            fs::write(app, "").unwrap();
        },
        |app| {
            fs::remove_dir(app).unwrap();
            let other = app.with_file_name("other");
            fs::create_dir(&other).unwrap();
            link_dir(&other, app);
        },
        |app| {
            // A link whose target is gone as well.
            fs::remove_dir(app).unwrap();
            let other = app.with_file_name("other");
            fs::create_dir(&other).unwrap();
            link_dir(&other, app);
            fs::remove_dir(&other).unwrap();
        },
    ];
    for replace in replace {
        for no in [Declined, Revoked] {
            let mut f = fixture();
            let app = f._tmp.path().join("src").join("app");
            fs::create_dir_all(&app).unwrap();
            f.root = canonical_root(&app).unwrap();
            f.set(Trusted);
            f.trust_contents(A);
            replace(&app);

            assert_eq!(f.answer(), Some(Trusted));
            assert!(f.contents(A));
            assert!(f.set(no));
            assert!(!f.file().exists());
            assert_eq!(f.answer(), Some(no));
            let answered = f.store.answered(&f.root).unwrap().unwrap();
            assert_eq!((answered.answer(), answered.via()), (no, Some(VIA)));
            assert_eq!(f.store.refusal(&f.root).unwrap(), Some(no));
            assert!(!f.contents(A));
            let cleared = f.store.clear_revoked(&f.root).unwrap();
            assert_eq!(cleared, no == Revoked);

            f.set(Trusted);
            revoke_project(&f);
            assert_eq!(f.answer(), Some(Revoked));
            f.set(Trusted);
            assert!(f.store.untrust(&f.root).unwrap());
            assert_eq!(f.answer(), None);
        }
    }
}

#[test]
fn a_crash_between_two_writes_ends_in_a_no() {
    let f = fixture();
    // A no: the yes is still in its file.
    f.crash_in_a_no();
    assert_eq!(f.answer(), Some(Revoked));
    assert_eq!(f.store.refusal(&f.root).unwrap(), Some(Revoked));
    assert!(!f.contents(A));
    // Giving it again finishes it.
    assert!(f.set(Revoked));
    assert!(!f.file().exists());

    // Forgetting the revocation doesn't bring the yes back, not even when it
    // crashes in between as well.
    f.crash_in_a_no();
    crash_next();
    f.store.clear_revoked(&f.root).unwrap_err();
    assert_eq!(f.answer(), Some(Revoked));
    f.crash_in_a_no();
    assert!(f.store.clear_revoked(&f.root).unwrap());
    assert_eq!(f.answer(), None);
    assert!(!f.contents(A));

    // A yes: the refusal is still there.
    for no in [Declined, Revoked] {
        f.set(no);
        crash_next();
        f.store.set_answer(&f.root, Trusted, VIA).unwrap_err();
        assert!(f.file().exists());
        assert_eq!(f.answer(), Some(no));
        assert!(f.set(Trusted));
        assert_eq!(f.answer(), Some(Trusted));
    }
}

#[test]
fn a_reader_never_sees_a_yes_between_two_writes() {
    let f = fixture();
    let read = |f: &Fixture, expected: &'static [Option<Answer>]| {
        let (store, root) = (f.store.clone(), f.root.clone());
        at_step(move || {
            let answer = store.answer(&root).unwrap();
            assert!(expected.contains(&answer), "{answer:?}");
        });
    };
    f.set(Trusted);
    read(&f, &[Some(Declined)]);
    f.set(Declined);
    read(&f, &[Some(Declined)]);
    f.set(Trusted);
    f.set(Revoked);
    read(&f, &[Some(Revoked)]);
    assert!(f.store.clear_revoked(&f.root).unwrap());

    // A no that comes while a reader is between the two files.
    let (store, root) = (f.store.clone(), f.root.clone());
    f.set(Trusted);
    at_step(move || assert!(store.set_answer(&root, Declined, VIA).unwrap()));
    assert_eq!(f.answer(), Some(Declined));

    // A yes that a crash left is not read as one while the refusal goes.
    f.crash_in_a_no();
    let (store, root) = (f.store.clone(), f.root.clone());
    at_step(move || assert!(store.clear_revoked(&root).unwrap()));
    assert_ne!(f.answer(), Some(Trusted));
    STEP.take();
}

/// A no and then a yes, both between two looks of a reader, who finds neither
/// file then. It must not say that nothing was recorded.
#[test]
fn a_reader_looks_again_before_it_finds_nothing() {
    for last in [Trusted, Declined] {
        let f = fixture();
        assert_eq!(f.answer(), None);
        let (store, root) = (f.store.clone(), f.root.clone());
        at_step(move || {
            store.set_answer(&root, Declined, VIA).unwrap();
            store.set_answer(&root, Trusted, VIA).unwrap();
            if last == Declined {
                store.set_answer(&root, Declined, VIA).unwrap();
            }
        });
        assert_eq!(f.answer(), Some(last));
    }
}

#[test]
fn writers_take_turns() {
    let f = fixture();
    f.set(Revoked);
    std::thread::scope(|s| {
        for thread in 0..8 {
            let f = &f;
            s.spawn(move || {
                for turn in 0..25 {
                    match (thread + turn) % 4 {
                        0 | 1 => f.set(Trusted),
                        2 => f.set(Declined),
                        _ => f.set(Revoked),
                    };
                }
            });
        }
        for _ in 0..200 {
            f.answer();
        }
    });
    // Never both, and never half a yes.
    assert_ne!(f.file().exists(), f.refusal_file().exists());
    let expected = f.file().exists();
    assert_eq!(f.answer() == Some(Trusted), expected);
}

#[test]
fn errors_tell_a_bad_record_from_an_unusable_store() {
    let dir = fixture().store.dir().to_path_buf();
    let id = project_id(Path::new(ROOT)).unwrap();
    let insecure = |path: PathBuf| Error::insecure(path, "x").is_unreadable_record();
    for sub in ["projects", "refusals"] {
        let sub = dir.join("v1").join(sub);
        assert!(insecure(sub.join(format!("{id}.json"))));
        assert!(!insecure(sub.join(format!(".{id}.json.tmp"))));
        assert!(!insecure(sub));
    }
    assert!(!insecure(dir.join("v1/lock")));
    assert!(!insecure(dir));
    assert!(!Error::invalid("x").is_unreadable_record());
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix {
    use super::*;
    use std::sync::mpsc;

    fn chmod(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    /// The error of `refusal`, which must come at once.
    fn refusal_error(f: &Fixture) -> Error {
        let (send, receive) = mpsc::channel();
        let (store, root) = (f.store.clone(), f.root.clone());
        std::thread::spawn(move || send.send(store.refusal(&root)));
        receive
            .recv_timeout(Duration::from_secs(20))
            .expect("refusal() blocks")
            .unwrap_err()
    }

    #[test]
    fn a_refusal_counts_whoever_can_write_it() {
        let f = fixture();
        f.set(Declined);
        let v1 = f.store.dir().join("v1");
        for path in [f.store.dir(), &v1, &v1.join("refusals"), &f.refusal_file()] {
            let private = mode(path);
            chmod(path, private | 0o055);
            assert_eq!(f.store.refusal(&f.root).unwrap(), Some(Declined));
            // Every other reader refuses such a store.
            let error = f.store.answer(&f.root).unwrap_err();
            assert_eq!(error.is_unreadable_record(), path == f.refusal_file());
            chmod(path, private);
        }

        // A yes in such a store is no answer, and not a no either.
        f.set(Trusted);
        chmod(f.store.dir(), 0o755);
        assert_eq!(f.store.refusal(&f.root).unwrap(), None);
        let error = f.store.answer(&f.root).unwrap_err();
        assert!(!error.is_unreadable_record());
        chmod(f.store.dir(), 0o700);
        chmod(&f.file(), 0o644);
        let error = f.store.answer(&f.root).unwrap_err();
        assert!(error.is_unreadable_record());
    }

    /// Only root can give a file away, so this checks nothing for others.
    #[test]
    fn a_refusal_counts_in_another_accounts_store() {
        use std::os::unix::fs::{chown, lchown};
        if !rustix::process::geteuid().is_root() {
            return;
        }
        let f = fixture();
        f.set(Trusted);
        f.set(Revoked);
        let v1 = f.store.dir().join("v1");
        let (projects, refusals) = (v1.join("projects"), v1.join("refusals"));
        let answer = || f.store.answer(&f.root).unwrap_err();
        // Only the project's own record: nothing is known about the project.
        chown(f.refusal_file(), Some(1), Some(1)).unwrap();
        assert_eq!(f.store.refusal(&f.root).unwrap(), Some(Revoked));
        assert!(answer().is_unreadable_record() && !answer().is_foreign_owner());

        // The whole store, as for `sudo -E`.
        for path in [f.store.dir(), &v1, &projects, &refusals] {
            chown(path, Some(1), Some(1)).unwrap();
            assert!(insecure(f.store.answer(&f.root)).contains("owned by uid 1"));
            assert!(answer().is_foreign_owner() && !answer().is_unreadable_record());
        }
        assert_eq!(f.store.refusal(&f.root).unwrap(), Some(Revoked));
        let error = f.store.set_answer(&f.root, Trusted, VIA).unwrap_err();
        assert!(error.is_foreign_owner());

        // Something else is wrong as well, anywhere.
        let record = f.refusal_file();
        for path in [f.store.dir(), &v1, &projects, &refusals, &record] {
            let private = mode(path);
            chmod(path, private | 0o020);
            assert!(!answer().is_foreign_owner(), "{}", path.display());
            chmod(path, private);
            assert!(answer().is_foreign_owner());
        }
        let moved = f._tmp.path().join("moved");
        for path in [&v1, &projects, &refusals, &record] {
            fs::rename(path, &moved).unwrap();
            symlink(&moved, path).unwrap();
            lchown(path, Some(1), Some(1)).unwrap();
            assert!(!answer().is_foreign_owner(), "{}", path.display());
            fs::remove_file(path).unwrap();
            fs::rename(&moved, path).unwrap();
        }
    }

    #[test]
    fn a_wrong_mode_is_not_a_foreign_owner() {
        let f = fixture();
        f.set(Declined);
        chmod(f.store.dir(), 0o770);
        let error = f.store.answer(&f.root).unwrap_err();
        assert!(!error.is_foreign_owner() && !error.is_unreadable_record());
    }

    #[test]
    fn a_refusal_is_never_read_through_a_link() {
        for depth in 0..4 {
            let f = fixture();
            f.set(Declined);
            let v1 = f.store.dir().join("v1");
            let path = [
                f.store.dir().to_path_buf(),
                v1.clone(),
                v1.join("refusals"),
                f.refusal_file(),
            ][depth]
                .clone();
            let moved = f._tmp.path().join("moved");
            fs::rename(&path, &moved).unwrap();
            symlink(&moved, &path).unwrap();
            assert_eq!(insecure(f.store.refusal(&f.root)), "is a symlink");
            assert_eq!(insecure(f.store.answer(&f.root)), "is a symlink");
            // A dangling one is no missing file.
            fs::remove_file(&path).unwrap();
            symlink(f._tmp.path().join("nowhere"), &path).unwrap();
            assert_eq!(insecure(f.store.refusal(&f.root)), "is a symlink");
        }
    }

    #[test]
    fn a_refusal_is_read_only_from_a_regular_file() {
        let f = fixture();
        f.set(Declined);
        let path = f.refusal_file();
        fs::remove_file(&path).unwrap();

        let made = std::process::Command::new("mkfifo").arg(&path).status();
        assert!(made.unwrap().success());
        // With a writer, a reader that got past the check would wait for it.
        let _writer = fs::File::options()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        assert_eq!(
            refusal_error(&f).to_string(),
            format!(
                "refusing trust store at {}: not a regular file",
                path.display()
            )
        );
        assert!(insecure(f.store.answer(&f.root)).contains("not a regular file"));
        drop(_writer);
        refusal_error(&f);
        fs::remove_file(&path).unwrap();

        fs::create_dir(&path).unwrap();
        assert!(matches!(refusal_error(&f), Error::Insecure { .. }));
        // A no can't be recorded over it, and says so.
        assert!(f.store.set_answer(&f.root, Declined, VIA).is_err());
        assert!(f.store.set_answer(&f.root, Trusted, VIA).is_err());
        assert!(f.store.answer(&f.root).is_err());
        fs::remove_dir(&path).unwrap();

        // Something else than a directory on the way.
        let refusals = path.parent().unwrap();
        fs::remove_dir(refusals).unwrap();
        fs::write(refusals, "secret").unwrap();
        let text = refusal_error(&f).to_string();
        assert!(text.contains("not a directory"), "{text}");
        assert!(!text.contains("secret"));
    }

    /// Only root can make one, so this checks nothing for others.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_refusal_is_not_read_from_a_device() {
        use rustix::fs::{CWD, FileType, Mode, makedev, mknodat};
        if !rustix::process::geteuid().is_root() {
            return;
        }
        let f = fixture();
        f.set(Declined);
        fs::remove_file(f.refusal_file()).unwrap();
        // /dev/zero, which never ends.
        let (kind, mode) = (FileType::CharacterDevice, Mode::RUSR | Mode::WUSR);
        mknodat(CWD, f.refusal_file(), kind, mode, makedev(1, 5)).unwrap();
        let error = refusal_error(&f).to_string();
        assert!(error.ends_with("not a regular file"), "{error}");
    }

    /// A trust directory chosen so that a component is a device.
    #[test]
    fn a_device_is_not_a_trust_directory() {
        let store = TrustStore::new("/dev/null").unwrap();
        assert_eq!(insecure(store.refusal(Path::new(ROOT))), "not a directory");
    }

    #[test]
    fn a_refusal_that_cannot_be_looked_at_is_an_error() {
        if rustix::process::geteuid().is_root() {
            return;
        }
        let f = fixture();
        f.set(Declined);
        let refusals = f.refusal_file().parent().unwrap().to_path_buf();
        chmod(&refusals, 0);
        assert!(f.store.refusal(&f.root).is_err());
        assert!(f.store.answer(&f.root).is_err());
        chmod(&refusals, 0o700);
        chmod(&f.refusal_file(), 0);
        assert!(f.store.refusal(&f.root).is_err());
        assert!(f.store.answer(&f.root).is_err());
        // The owner can still change the answer.
        assert!(f.set(Trusted));
        assert_eq!(f.answer(), Some(Trusted));
    }
}

#[cfg(target_os = "windows")]
#[test]
fn a_refusal_is_never_read_through_a_junction() {
    for depth in 0..3 {
        let f = fixture();
        f.set(Declined);
        let v1 = f.store.dir().join("v1");
        let path = [f.store.dir().to_path_buf(), v1.clone(), v1.join("refusals")][depth].clone();
        let moved = f._tmp.path().join("moved");
        fs::rename(&path, &moved).unwrap();
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .args([&path, &moved])
            .output()
            .unwrap();
        assert!(made.status.success());
        for error in [
            f.store.refusal(&f.root).unwrap_err(),
            f.store.answer(&f.root).unwrap_err(),
        ] {
            assert!(error.to_string().contains("is a reparse point"), "{error}");
        }
    }
}

/// What a test compares after two commands: the answer and the grants.
fn recorded(fx: &Fixture) -> (Option<Answer>, Vec<String>) {
    let grants = fx.store.load(&fx.root).unwrap();
    let grants = grants.grants().map(ToString::to_string).collect();
    (fx.answer(), grants)
}

fn change(fx: &Fixture, change: Change) -> Outcome {
    let via = match change {
        Change::Allow(_) => "jdix trust",
        _ => VIA,
    };
    fx.store.change(&fx.root, None, change, via).unwrap()
}

/// A command that waits for the lock while another one finishes ends as if it
/// had started after that one.
#[test]
fn a_change_never_acts_on_what_stood_before_it_had_the_lock() {
    use super::super::store::BEFORE_LOCK;
    let _no_flush = WithoutFlush::new();
    let env = |name| Grant::env(name).unwrap();
    let commands = [
        Change::Trust,
        Change::AllowAll,
        Change::Allow(Grant::Project),
        Change::Allow(env("A")),
        Change::Revoke(Revoke::Grant(Grant::Project)),
        Change::Revoke(Revoke::Grant(env("A"))),
        Change::Untrust,
        Change::Ignore,
    ];
    let starts: [&[Change]; 5] = [
        &[],
        &[Change::Allow(env("A"))],
        &[Change::Trust, Change::Allow(env("A"))],
        &[Change::Untrust],
        &[Change::Ignore],
    ];
    for start in starts {
        for waiting in &commands {
            for other in &commands {
                let what = format!("{start:?}, then {other:?} while {waiting:?} waits");
                let [raced, ordered] = [fixture(), fixture()];
                for first in start {
                    change(&raced, first.clone());
                    change(&ordered, first.clone());
                }
                let (store, root, late) = (raced.store.clone(), raced.root.clone(), other.clone());
                BEFORE_LOCK.set(Some(Box::new(move || {
                    let via = match late {
                        Change::Allow(_) => "jdix trust",
                        _ => VIA,
                    };
                    store.change(&root, None, late, via).unwrap();
                })));
                let outcome = change(&raced, waiting.clone());
                assert!(BEFORE_LOCK.take().is_none(), "{what}");
                change(&ordered, other.clone());
                let expected = change(&ordered, waiting.clone());
                match (&outcome, &expected) {
                    // Each fixture has a root of its own.
                    (Outcome::Declined(_), Outcome::Declined(_)) => {}
                    _ => assert_eq!(outcome, expected, "{what}"),
                }
                assert_eq!(recorded(&raced), recorded(&ordered), "{what}");
            }
        }
    }
}

#[test]
fn a_change_says_what_it_found() {
    let fx = fixture();
    let done = |change_: Change| match change(&fx, change_) {
        Outcome::Done(done) => done,
        other => panic!("{other:?}"),
    };
    let project = || Change::Revoke(Revoke::Grant(Grant::Project));
    // To revoke creates nothing.
    assert!(!done(project()).changed());
    assert!(!fx.store.dir().exists());

    let first = done(Change::Allow(Grant::env("A").unwrap()));
    assert_eq!((first.before(), first.changed()), (None, true));
    assert!(!first.had_grants());
    // A grant from before the yes counts with it.
    let trusted = done(Change::Trust);
    assert_eq!((trusted.before(), trusted.changed()), (None, true));
    assert!(trusted.had_grants());
    assert_eq!(recorded(&fx).0, Some(Trusted));
    assert_eq!(fx.store.load(&fx.root).unwrap().env_names(), ["A"]);
    assert!(!done(Change::Trust).changed());

    let revoked = done(project());
    assert_eq!((revoked.before(), revoked.removed()), (Some(Trusted), 1));
    assert_eq!(recorded(&fx), (Some(Revoked), vec![]));
    assert_eq!(done(project()).removed(), 0);

    // A no around the project stops a yes and a grant, but not another no.
    let around = fx.root.parent().unwrap();
    fx.store.set_answer(around, Declined, VIA).unwrap();
    for (change, stopped) in [
        (Change::Trust, true),
        (Change::Allow(Grant::Project), true),
        (project(), false),
        (Change::Untrust, false),
    ] {
        let outcome = fx.store.change(&fx.root, Some(around), change, VIA);
        let expected = Outcome::Declined(around.to_owned());
        assert_eq!(outcome.unwrap() == expected, stopped);
        assert_eq!(fx.answer(), Some(Revoked));
    }

    // One that isn't understood ends only with a yes to the project.
    fs::write(fx.refusal_file(), "{}").unwrap();
    let grant = Change::Allow(Grant::Project);
    assert_eq!(change(&fx, grant), Outcome::Unclear);
    assert_eq!(recorded(&fx), (Some(Revoked), vec![]));
    // The `via` of older releases stays reserved.
    let via = "jdix trust";
    assert!(fx.store.change(&fx.root, None, Change::Trust, via).is_err());
    assert!(done(Change::Trust).changed());
    assert_eq!(fx.answer(), Some(Trusted));

    // A no replaces a project file that can't be read.
    fs::write(fx.file(), "{}").unwrap();
    let ignored = done(Change::Ignore);
    assert_eq!((ignored.before(), ignored.had_grants()), (None, true));
    assert_eq!(fx.answer(), Some(Declined));
}

/// How much a project may do: no two noes are the same, and a yes is more than
/// any grants.
fn looseness(f: &Fixture) -> (u8, Vec<String>) {
    let (answer, grants) = recorded(f);
    match answer {
        Some(Declined) => (0, vec![]),
        Some(Revoked) => (1, vec![]),
        None => (2, grants),
        Some(ContentsOnly) => (3, grants),
        Some(_) => (4, grants),
    }
}

/// Whichever write, deletion or sync fails, alone or with those that follow, a
/// change that reports an error leaves no more trusted than before.
#[test]
fn a_change_that_fails_leaves_nothing_looser() {
    use std::{cell::Cell, rc::Rc};
    let _no_flush = WithoutFlush::new();
    let env = |name| Grant::env(name).unwrap();
    let start = |f: &Fixture, n: usize| match n {
        0 => {}
        1 => drop(change(f, Change::Allow(env("A")))),
        2 => {
            change(f, Change::Allow(Grant::Project));
            change(f, Change::Allow(env("A")));
        }
        3 => {
            change(f, Change::Trust);
            change(f, Change::Allow(env("A")));
        }
        4 => drop(f.trust_contents(A)),
        5 | 6 => {
            change(f, [Change::Untrust, Change::Ignore][n - 5].clone());
            // What an older release adds beside it.
            for grant in [Grant::Project, env("OLD")] {
                f.store.allow(&f.root, grant, "jdix trust").unwrap();
            }
        }
        _ => {
            // An older release took the yes back, which leaves only a trace.
            change(f, Change::Trust);
            change(f, Change::Allow(env("A")));
            let project = Revoke::Grant(Grant::Project);
            f.store.revoke(&f.root, &project).unwrap();
            assert_eq!(f.answer(), Some(Revoked));
        }
    };
    type Run = Box<dyn Fn(&Fixture) -> Result<()>>;
    let mut runs: Vec<(String, Run)> = Vec::new();
    for new in [
        Change::Trust,
        Change::AllowAll,
        Change::Allow(Grant::Project),
        Change::Allow(env("B")),
        Change::Revoke(Revoke::Grant(Grant::Project)),
        Change::Revoke(Revoke::Grant(env("A"))),
        Change::Untrust,
        Change::Ignore,
        Change::Contents(contents(B)),
        Change::AllowContents(contents(B)),
    ] {
        let via = match new {
            Change::Allow(_) => "jdix trust",
            _ => VIA,
        };
        let run = move |f: &Fixture| f.store.change(&f.root, None, new.clone(), via).map(drop);
        runs.push((format!("run {}", runs.len()), Box::new(run)));
    }
    for answer in [Trusted, Revoked, Declined] {
        let run = move |f: &Fixture| f.store.set_answer(&f.root, answer, VIA).map(drop);
        runs.push((format!("{answer:?}"), Box::new(run)));
    }
    runs.push((
        "contents".into(),
        Box::new(|f| {
            let done = f.store.trust_contents(&f.root, ".", ATTR, A, VIA);
            done.map(drop)
        }),
    ));
    runs.push((
        "clear".into(),
        Box::new(|f| f.store.clear_revoked(&f.root).map(drop)),
    ));

    let mut failed = 0;
    for (name, run) in &runs {
        for n in 0..8 {
            for after in ["none", "same", "all"] {
                for step in 0.. {
                    let f = fixture();
                    // So that the store is there.
                    f.store.allow(&f.root, env("X"), "test").unwrap();
                    f.store.untrust(&f.root).unwrap();
                    start(&f, n);
                    let before = looseness(&f);
                    let count = Rc::new(Cell::new(0));
                    let seen = count.clone();
                    let first = Rc::new(Cell::new(' '));
                    let kept = first.clone();
                    // The one at `step`, then none, those of its kind or all.
                    let fails = move |kind: &str, _: &Path| {
                        let at = seen.replace(seen.get() + 1);
                        let kind = kind.chars().next().unwrap();
                        if at == step {
                            kept.set(kind);
                        }
                        at == step
                            || at > step
                                && (after == "all" || after == "same" && kind == kept.get())
                    };
                    let result = with_faults(fails, || run(&f));
                    if count.get() <= step {
                        result.unwrap();
                        break;
                    }
                    let what = format!("{name} from {n}, step {step}, then {after}");
                    // A sync fails with the new file in place already. When
                    // nothing can be written after that, nothing can be put back.
                    if result.is_err() && (first.get(), after) != ('s', "all") {
                        failed += 1;
                        let now = looseness(&f);
                        let fewer = now.1.iter().all(|grant| before.1.contains(grant));
                        assert!(now.0 <= before.0 && fewer, "{what}");
                    }
                }
            }
        }
    }
    // Fewer on Windows, which has no sync of a directory.
    assert!(failed > 300, "{failed}");
}

/// What stands for a project, for those who may trust it unasked.
#[cfg(unix)]
#[derive(Debug, PartialEq)]
enum Stands {
    /// Nobody can tell what the record says, so nothing trusts it unasked.
    Unclear,
    Answer(Option<Answer>),
}

#[cfg(unix)]
fn stands(store: &TrustStore, root: &Path) -> Stands {
    match store.answered(root) {
        Err(err) if err.is_unreadable_record() => Stands::Unclear,
        Ok(Some(found)) if found.not_understood().is_some() => Stands::Unclear,
        found => Stands::Answer(found.unwrap().map(|found| found.answer())),
    }
}

#[cfg(unix)]
type Damage = fn(&Path);

/// Ways to damage a project file or a refusal in one step, as readers may look.
#[cfg(unix)]
fn damages() -> [(&'static str, Damage); 5] {
    use std::os::unix::fs::PermissionsExt;
    fn put(file: &Path, bytes: &[u8], mode: u32) {
        let new = file.with_extension("new");
        fs::write(&new, bytes).unwrap();
        fs::set_permissions(&new, fs::Permissions::from_mode(mode)).unwrap();
        fs::rename(new, file).unwrap();
    }
    [
        ("cut", |file| put(file, b"{", 0o600)),
        ("others", |file| put(file, b"{", 0o666)),
        ("closed", |file| put(file, b"{", 0)),
        ("large", |file| put(file, &vec![b' '; 5 << 20], 0o600)),
        ("link", |file| {
            let new = file.with_extension("new");
            std::os::unix::fs::symlink("/dev/null", &new).unwrap();
            fs::rename(new, file).unwrap();
        }),
    ]
}

/// Wherever a change of a damaged record stops, either the record still can't be
/// understood or the new answer stands. Nothing in between could be trusted
/// unasked, as [Revoked] or no record can.
#[cfg(unix)]
#[test]
fn a_change_of_a_damaged_record_can_stop_anywhere() {
    use std::{cell::Cell, rc::Rc};
    let _no_flush = WithoutFlush::new();
    let changes = [
        (Change::Trust, Trusted),
        (Change::Contents(contents(B)), ContentsOnly),
        (Change::Untrust, Revoked),
        (Change::Ignore, Declined),
    ];
    let mut stopped = 0;
    // One that can be read again and put back, and two that can't.
    let kinds = ["cut", "closed", "link"];
    for (kind, damage) in damages()
        .into_iter()
        .filter(|(kind, _)| kinds.contains(kind))
    {
        for (change, answer) in &changes {
            // What is damaged: the project file, the refusal, or both.
            for (project, refusal) in [(true, false), (false, true), (true, true)] {
                for (at, after) in (0..).flat_map(|at| [(at, false), (at, true)]) {
                    let f = fixture();
                    f.set(Declined);
                    if project {
                        f.set(Trusted);
                        damage(&f.file());
                    }
                    if refusal {
                        f.put_refusal(b"{}");
                        damage(&f.refusal_file());
                    }
                    let what = format!("{kind} {change:?} {project} {refusal} {at} {after}");
                    assert_eq!(stands(&f.store, &f.root), Stands::Unclear, "{what}");
                    let count = Rc::new(Cell::new(0));
                    let seen = count.clone();
                    // With `after`, nothing is written from then on, as when the
                    // process is killed.
                    let fails = move |_: &str, _: &Path| {
                        let now = seen.replace(seen.get() + 1);
                        now == at || after && now > at
                    };
                    let run = || f.store.change(&f.root, None, change.clone(), VIA);
                    let done = with_faults(fails, run);
                    let now = stands(&f.store, &f.root);
                    if count.get() <= at {
                        assert!(matches!(done, Ok(Outcome::Done(_))), "{what}: {done:?}");
                        assert_eq!(now, Stands::Answer(Some(*answer)), "{what}");
                        break;
                    }
                    stopped += 1;
                    let new = now == Stands::Answer(Some(*answer));
                    assert!(now == Stands::Unclear || new, "{what}: {now:?}");
                    // Nobody was told that this yes was recorded.
                    if done.is_err() && !after && matches!(answer, Trusted | ContentsOnly) {
                        assert!(!new, "{what}");
                    }
                    // It works the next time.
                    f.store.change(&f.root, None, change.clone(), VIA).unwrap();
                    assert_eq!(f.answer(), Some(*answer), "{what}");
                }
            }
        }
    }
    assert!(stopped > 100, "{stopped}");
}

/// A yes to a source leaves the damaged record of the repository around it, and
/// both keep theirs.
#[cfg(unix)]
#[test]
fn a_yes_beside_a_damaged_record_of_the_repository_changes_nothing() {
    let around = Path::new("/srv");
    for (kind, damage) in damages() {
        for own in [false, true] {
            let f = fixture();
            f.store.set_answer(around, Trusted, VIA).unwrap();
            damage(&f.store.project_file(around).unwrap());
            f.set(Trusted);
            if own {
                damage(&f.file());
            }
            let before = stands(&f.store, &f.root);
            let done = f.store.change(&f.root, Some(around), Change::Trust, VIA);
            assert!(done.is_err(), "{kind} {own}: {done:?}");
            assert_eq!(stands(&f.store, &f.root), before, "{kind} {own}");
            assert_eq!(stands(&f.store, around), Stands::Unclear, "{kind} {own}");
        }
    }
}

/// While two processes replace a damaged record, nobody ever reads an answer
/// that neither gave, and none that could be trusted unasked is left.
#[cfg(unix)]
#[test]
fn two_changes_of_a_damaged_record_leave_one_of_their_answers() {
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
    let f = fixture();
    let read = |stop: &AtomicBool| {
        while !stop.load(Relaxed) {
            let now = stands(&f.store, &f.root);
            assert!(
                matches!(
                    now,
                    Stands::Unclear | Stands::Answer(Some(Trusted | Declined))
                ),
                "{now:?}"
            );
        }
    };
    for round in 0..40 {
        let (_, damage) = damages()[round % 5];
        // Without a refusal, which would say no by itself.
        f.set(Trusted);
        damage(&f.file());
        let stop = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let readers = [0; 2].map(|_| scope.spawn(|| read(&stop)));
            let change = |new| f.store.change(&f.root, None, new, VIA).map(drop);
            let writers = [
                scope.spawn(move || change(Change::Trust)),
                scope.spawn(move || change(Change::Ignore)),
            ];
            let done = writers.map(|writer| writer.join());
            stop.store(true, Relaxed);
            for reader in readers {
                reader.join().unwrap();
            }
            for done in done {
                done.unwrap().unwrap();
            }
        });
        let now = f.answer();
        assert!(matches!(now, Some(Trusted | Declined)), "{now:?}");
    }
}

#[test]
fn an_invalid_grant_changes_nothing() {
    let f = fixture();
    let odd = || {
        Change::Allow(Grant::Env {
            name: "not valid".into(),
        })
    };
    let run = || f.store.change(&f.root, None, odd(), "jdix trust");
    assert!(run().is_err());
    assert!(!f.store.dir().exists());
    f.set(Revoked);
    assert!(run().is_err());
    assert_eq!(recorded(&f), (Some(Revoked), vec![]));
}

/// A crash between the grant and the end of the no leaves the no.
#[test]
fn a_crash_before_a_no_ends_leaves_it() {
    let f = fixture();
    f.set(Revoked);
    let grant = Change::Allow(Grant::Project);
    with_faults(
        |kind, path| kind == "delete" && is_refusal(path),
        || f.store.change(&f.root, None, grant.clone(), "jdix trust"),
    )
    .unwrap_err();
    assert!(f.file().exists());
    assert_eq!(f.answer(), Some(Revoked));
    change(&f, grant);
    assert_eq!(recorded(&f), (None, vec!["project".into()]));
}

#[test]
fn a_grant_after_a_no_brings_nothing_back() {
    let f = fixture();
    f.set(Revoked);
    // What an older release adds beside it.
    f.store
        .allow(&f.root, Grant::Project, "jdix trust")
        .unwrap();
    change(&f, Change::Allow(Grant::env("A").unwrap()));
    assert_eq!(recorded(&f), (None, vec!["env:A".into()]));
}

/// An older release takes a yes back, and allows `project` again. That must not
/// bring back what the yes stood beside, whatever ends the no.
#[test]
fn a_project_grant_after_a_broken_yes_brings_nothing_back() {
    let env = |name| Grant::env(name).unwrap();
    type End = fn(&Fixture);
    let ends: [(End, &[&str]); 8] = [
        (|f| assert!(f.set(Trusted)), &["project"]),
        (|f| assert!(f.trust_contents(B)), &["project"]),
        (|f| assert!(f.store.clear_revoked(&f.root).unwrap()), &[]),
        (|f| drop(change(f, Change::Trust)), &["project"]),
        (|f| drop(change(f, Change::AllowAll)), &["project"]),
        (
            |f| {
                let new = Contents::new(".", ATTR, B).unwrap();
                drop(change(f, Change::AllowContents(new)));
            },
            &["project"],
        ),
        (
            |f| drop(change(f, Change::Allow(Grant::Project))),
            &["project"],
        ),
        (
            |f| drop(change(f, Change::Allow(Grant::env("B").unwrap()))),
            &["env:B"],
        ),
    ];
    for contents in [false, true] {
        for (n, (end, left)) in ends.into_iter().enumerate() {
            let f = fixture();
            match contents {
                true => assert!(f.trust_contents(A)),
                false => assert!(f.set(Trusted)),
            }
            change(&f, Change::Allow(env("A")));
            let mut raw = f.raw();
            let entries = raw["grants"].as_array_mut().unwrap();
            entries.push(json!({ "kind": "mise:x" }));
            f.write_raw(&raw);
            revoke_project(&f);
            for grant in [Grant::Project, env("C")] {
                f.store.allow(&f.root, grant, "jdix trust").unwrap();
            }
            assert_eq!(f.answer(), Some(Revoked));
            end(&f);
            assert_ne!(f.answer(), Some(Revoked), "{contents} {n}");
            assert_eq!(recorded(&f).1, left, "{contents} {n}");
            assert!(!f.contents(A));
            // Of a kind that this version doesn't know, so it counts for nothing.
            assert!(f.load().entries().iter().any(|e| e.kind() == "mise:x"));
        }
    }
}

/// Grants without any answer are no trace of a no.
#[test]
fn grants_without_an_answer_stay() {
    let f = fixture();
    for grant in [Grant::Project, Grant::env("A").unwrap()] {
        f.store.allow(&f.root, grant, "jdix trust").unwrap();
    }
    change(&f, Change::Allow(Grant::env("B").unwrap()));
    assert_eq!(recorded(&f).1, ["project", "env:A", "env:B"]);
    change(&f, Change::Trust);
    let (answer, mut grants) = recorded(&f);
    grants.sort();
    assert_eq!(answer, Some(Trusted));
    assert_eq!(grants, ["env:A", "env:B", "project"]);
}

/// A no that is in place but not surely on disk is reported, and stays.
#[cfg(unix)]
#[test]
fn a_new_no_stays_when_its_sync_fails() {
    let f = fixture();
    f.set(Trusted);
    // So that the directory of the refusals is there.
    f.set(Revoked);
    f.set(Trusted);
    let failed = std::cell::Cell::new(false);
    let fails = move |kind: &str, path: &Path| {
        kind == "sync" && path.ends_with("refusals") && !failed.replace(true)
    };
    with_faults(fails, || f.store.set_answer(&f.root, Revoked, VIA)).unwrap_err();
    assert_eq!(f.answer(), Some(Revoked));
}

fn contents(sha256: &str) -> crate::Contents {
    crate::Contents::new(".", ATTR, sha256).unwrap()
}

/// A yes that no `jdix trust` gave can't end an ignore, also not one of the
/// repository around it, and brings no grant from before a no back.
#[test]
fn a_yes_without_the_command_ends_no_decline() {
    let f = fixture();
    let run = |new: Change| change(&f, new);
    assert!(matches!(run(Change::AllowAll), Outcome::Done(done) if done.changed()));
    assert_eq!(f.answer(), Some(Trusted));
    run(Change::Allow(Grant::env("A").unwrap()));
    run(Change::Untrust);
    run(Change::AllowAll);
    assert_eq!(recorded(&f), (Some(Trusted), vec!["project".into()]));
    run(Change::Ignore);
    let declined = Outcome::Declined(f.root.clone());
    assert_eq!(run(Change::AllowAll), declined);
    assert_eq!(recorded(&f), (Some(Declined), vec![]));

    let around = f.root.parent().unwrap().to_owned();
    run(Change::Untrust);
    f.store.set_answer(&around, Declined, VIA).unwrap();
    let all = f
        .store
        .change(&f.root, Some(&around), Change::AllowAll, VIA);
    assert_eq!(all.unwrap(), Outcome::Declined(around));
    assert_eq!(f.answer(), Some(Revoked));
}

/// A question can't end a no that the user recorded while it was open.
#[test]
fn contents_that_were_asked_about_end_no_decline() {
    let f = fixture();
    let run = |new: Change| f.store.change(&f.root, None, new, VIA).unwrap();
    let trusted = |sha256| {
        f.store
            .contents_trusted(&f.root, ".", ATTR, sha256)
            .unwrap()
    };
    f.set(Declined);
    let declined = Outcome::Declined(f.root.clone());
    assert_eq!(run(Change::AllowContents(contents(A))), declined);
    assert_eq!(f.answer(), Some(Declined));
    assert!(!trusted(A));
    // The command does.
    run(Change::Contents(contents(A)));
    assert!(trusted(A) && !trusted(B));
    f.set(Revoked);
    assert!(!trusted(A));
    run(Change::AllowContents(contents(B)));
    assert!(trusted(B) && !trusted(A));
    assert_eq!(f.answer(), Some(ContentsOnly));

    // One of the repository around it stops both.
    let around = f.root.parent().unwrap().to_owned();
    f.store.set_answer(&around, Declined, VIA).unwrap();
    for new in [
        Change::Contents(contents(A)),
        Change::AllowContents(contents(A)),
    ] {
        let out = f.store.change(&f.root, Some(&around), new, VIA).unwrap();
        assert_eq!(out, Outcome::Declined(around.clone()));
    }

    // Nor one that isn't understood.
    f.set(Revoked);
    let refusal = f
        .store
        .dir()
        .join("v1/refusals")
        .join(f.file().file_name().unwrap());
    fs::write(&refusal, "{}").unwrap();
    assert_eq!(run(Change::AllowContents(contents(A))), Outcome::Unclear);
    assert_eq!(run(Change::AllowAll), Outcome::Unclear);
    assert!(!trusted(A));

    // Nor an answer in the project's own file that isn't.
    fs::remove_file(&refusal).unwrap();
    let maybe = json!({ "kind": "trust", "answer": "maybe", "granted": T1, "via": VIA });
    f.put_entries(&[project(T1, VIA), maybe]);
    let before = fs::read(f.file()).unwrap();
    assert_eq!(run(Change::AllowContents(contents(A))), Outcome::Unclear);
    assert_eq!(run(Change::AllowAll), Outcome::Unclear);
    assert_eq!(fs::read(f.file()).unwrap(), before);
    assert!(!trusted(A));
    // An explicit yes replaces it, and an answer that is understood ends.
    assert!(matches!(
        run(Change::Contents(contents(A))),
        Outcome::Done(_)
    ));
    assert!(trusted(A));
    f.put_entries(&[trust(T1, VIA)]);
    assert_eq!(f.answer(), Some(Revoked));
    let done = run(Change::AllowContents(contents(B)));
    assert!(matches!(done, Outcome::Done(_)), "{done:?}");
    assert!(trusted(B));
}

#[test]
fn files_have_sorted_keys() {
    // Also with serde_json's `preserve_order`: `test:json-order` in mise.toml.
    let sorted = |path: PathBuf| {
        let text = fs::read_to_string(path).unwrap();
        let mut value: Value = serde_json::from_str(&text).unwrap();
        value.sort_all_objects();
        assert_eq!(text, format!("{value:#}\n"));
    };
    let f = fixture();
    f.set(Trusted);
    f.allow(Grant::hook(".", ATTR, A).unwrap());
    sorted(f.file());
    f.set(Declined);
    sorted(f.refusal_file());
}
