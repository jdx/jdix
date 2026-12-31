//! A cleanup keeps what it cannot check, with all that it refers to, and
//! goes on with the rest.
use super::*;
use crate::gc::Collected;

const LONE: &str = "/nix/store/22222222222222222222222222222222-lone";
const PROOFS: &str = ".mise-pkg-roots-v1/narinfo-v1";

struct Fixture {
    temp: crate::temp::TempDir,
    registry: Registry,
    client: Client,
    objects: Vec<Object>,
}

/// [ROOT] refers to [DEP], and nothing to [LONE].
fn installed() -> Fixture {
    installed_with(&["(", "type", "regular", "contents", "data", ")"])
}

/// [installed] with these contents in [ROOT].
fn installed_with(root: &[&str]) -> Fixture {
    let root = nar(root);
    let bytes = nar(&["(", "type", "regular", "contents", "data", ")"]);
    let caches = [
        (ROOT, Cache::signed(ROOT, DEP, &root, &root)),
        (DEP, Cache::signed(DEP, "", &bytes, &bytes)),
        (LONE, Cache::signed(LONE, "", &bytes, &bytes)),
    ];
    let temp = crate::temp::tempdir().unwrap();
    let registry = Registry::initialize(&temp.path().join("store")).unwrap();
    registry.enable_links().unwrap();
    let client = caches[0].1.client.clone();
    let fetch = |key: &str| {
        let asked = |(path, cache): &&(&str, Cache)| {
            key.starts_with(&path[PREFIX.len()..][..32]) || cache.info.contains(key)
        };
        Ok(caches.iter().find(asked).unwrap().1.fetch(key))
    };
    let mut objects = Vec::new();
    for path in [ROOT, LONE] {
        let guard = registry.install(&client, path, fetch).unwrap();
        objects.extend(guard.objects().iter().map(|i| i.object.clone()));
    }
    Fixture {
        temp,
        registry,
        client,
        objects,
    }
}

impl Fixture {
    fn path(&self, object: &str) -> std::path::PathBuf {
        self.temp.path().join("store").join(&object[PREFIX.len()..])
    }

    fn there(&self) -> Vec<&'static str> {
        let all = [ROOT, DEP, LONE].into_iter();
        all.filter(|path| self.path(path).exists()).collect()
    }

    /// Edit the file, and with `hidden` leave its metadata as it was, so that
    /// only the hash tells.
    fn edit(&self, object: &str, hidden: bool) {
        let path = self.path(object);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        fs::write(&path, "evil").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
        if hidden {
            nar::normalize_mtime(&path).unwrap();
        }
    }

    fn collect(&self, now: u64, grace: u64, limit: usize) -> io::Result<Collected> {
        self.registry
            .collect(&self.client, now, grace, limit, || Ok(vec![]))
    }

    fn preview(&self) -> io::Result<Collected> {
        self.registry
            .preview_collect(&self.client, 1, || Ok(vec![]))
    }
}

fn kept(collected: &Collected) -> Vec<&str> {
    let kept = collected.kept.iter();
    kept.map(|kept| {
        assert!(!kept.reason.is_empty());
        kept.store_path.as_str()
    })
    .collect()
}

#[test]
fn an_edited_object_stays_with_its_references_and_the_rest_goes() {
    for hidden in [false, true] {
        for (edited, left) in [
            (vec![], vec![]),
            (vec![ROOT], vec![ROOT, DEP]),
            (vec![DEP], vec![DEP]),
            (vec![LONE], vec![LONE]),
            (vec![ROOT, DEP], vec![ROOT, DEP]),
            (vec![ROOT, LONE], vec![ROOT, DEP, LONE]),
        ] {
            let fixture = installed();
            for object in &edited {
                fixture.edit(object, hidden);
            }
            // Without this, one ends the pass and nothing goes.
            if !edited.is_empty() {
                let reclaim = fixture
                    .registry
                    .reclaim(&fixture.client, 1, 0, 10, || Ok(vec![]));
                assert_eq!(reclaim.unwrap_err().kind(), io::ErrorKind::InvalidData);
                assert_eq!(fixture.there(), [ROOT, DEP, LONE]);
            }
            let preview = fixture.preview().unwrap();
            assert_eq!(fixture.there(), [ROOT, DEP, LONE]);
            let done = fixture.collect(1, 0, 10).unwrap();
            assert_eq!(preview, done);
            assert_eq!(kept(&done), edited, "{hidden}");
            assert_eq!(done.objects, 3 - left.len());
            assert_eq!(fixture.there(), left, "{hidden}");
            // Again, with nothing more to remove.
            let again = fixture.collect(2, 0, 10).unwrap();
            assert_eq!((again.objects, kept(&again)), (0, edited));
            assert_eq!(fixture.there(), left);
        }
    }
}

#[test]
fn a_kept_object_takes_no_place_in_the_limit() {
    let fixture = installed();
    fixture.edit(ROOT, true);
    let done = fixture.collect(1, 0, 1).unwrap();
    assert_eq!((done.objects, kept(&done)), (1, vec![ROOT]));
    assert_eq!(fixture.there(), [ROOT, DEP]);
}

#[test]
fn every_pass_names_a_kept_object_and_leaves_its_age() {
    let fixture = installed();
    // Seen without a use at 100, so old enough at 110.
    assert_eq!(fixture.collect(100, 10, 10).unwrap(), Collected::default());
    fixture.edit(ROOT, true);
    assert_eq!(fixture.collect(109, 10, 10).unwrap(), Collected::default());
    for now in [110, 111, 125] {
        let done = fixture.collect(now, 10, 10).unwrap();
        assert_eq!(kept(&done), [ROOT], "{now}");
        assert_eq!(fixture.there(), [ROOT, DEP]);
    }
    // Repair moves it away. Without it everything starts to age anew.
    assert!(fixture.registry.repair(&fixture.objects[0]).unwrap());
    let done = fixture.collect(126, 10, 10).unwrap();
    assert_eq!((done.objects, kept(&done)), (0, vec![]));
    let done = fixture.collect(136, 10, 10).unwrap();
    assert_eq!((done.objects, kept(&done)), (1, vec![]));
    assert!(fixture.there().is_empty());
}

#[test]
fn a_used_object_with_a_changed_root_is_named_and_stays() {
    let fixture = installed();
    fixture.registry.pin(&fixture.objects[0]).unwrap();
    fixture.edit(ROOT, false);
    let done = fixture.collect(1, 0, 10).unwrap();
    assert_eq!((done.objects, kept(&done)), (1, vec![ROOT]));
    assert_eq!(fixture.there(), [ROOT, DEP]);
}

#[test]
fn a_bad_link_record_keeps_only_its_object() {
    let fixture = installed();
    let records = fixture
        .temp
        .path()
        .join("store/.mise-pkg-roots-v1/links-v1");
    let record = records.join(&ROOT[PREFIX.len()..]);
    fs::write(&record, format!("{}\n", "0".repeat(64))).unwrap();
    fs::set_permissions(&record, fs::Permissions::from_mode(0o600)).unwrap();
    let done = fixture.collect(1, 0, 10).unwrap();
    assert_eq!((done.objects, kept(&done)), (1, vec![ROOT]));
    assert!(done.kept[0].reason.contains("link record"));
    assert_eq!(fixture.there(), [ROOT, DEP]);
}

#[test]
fn nothing_goes_when_the_references_of_an_object_are_unknown() {
    let hash = |path: &str| path[PREFIX.len()..][..32].to_owned();
    for damage in ["empty", "cut", "flipped", "mode"] {
        let fixture = installed();
        let proofs = fixture.temp.path().join("store").join(PROOFS);
        let proof = proofs.join(format!("{}.narinfo", hash(ROOT)));
        let mut text = fs::read(&proof).unwrap();
        match damage {
            "empty" => text.clear(),
            "cut" => text.truncate(text.len() / 2),
            "flipped" => {
                let at = text.windows(11).position(|w| w == b"References:");
                text[at.unwrap() + 12] ^= 1;
            }
            _ => {}
        }
        fs::write(&proof, text).unwrap();
        if damage == "mode" {
            fs::set_permissions(&proof, fs::Permissions::from_mode(0o644)).unwrap();
        }
        for result in [fixture.collect(1, 0, 10), fixture.preview()] {
            let error = result.unwrap_err().to_string();
            assert!(error.contains(ROOT), "{damage}: {error}");
        }
        assert_eq!(fixture.there(), [ROOT, DEP, LONE], "{damage}");
    }

    // What a missing object needed isn't known either.
    let fixture = installed();
    fs::remove_file(fixture.path(DEP)).unwrap();
    let error = fixture.collect(1, 0, 10).unwrap_err().to_string();
    assert!(error.contains(DEP), "{error}");
    assert_eq!(fixture.there(), [ROOT, LONE]);
}

/// Put a local output at `path` that names `needs`, as up to 1.7.0: with the
/// proof of the object that was there, and without a record.
fn build_at(store: &Path, path: &str, needs: &str) {
    let bytes = nar(&["(", "type", "regular", "contents", needs, ")"]);
    let hash = nix_hash(&Sha256::digest(&bytes).into());
    let size = (bytes.len() as u64, hash.as_str());
    let name = &path[PREFIX.len()..][..32];
    let proof = store.join(PROOFS).join(format!("{name}.narinfo"));
    let signed = fs::read(&proof).unwrap();
    import_verbatim(
        store,
        || Ok(()),
        path,
        size,
        &[needs.to_owned()],
        &bytes[..],
    )
    .unwrap();
    fs::write(&proof, signed).unwrap();
    fs::set_permissions(&proof, fs::Permissions::from_mode(0o600)).unwrap();
    fs::remove_dir_all(store.join(".mise-pkg-roots-v1/local-v1")).unwrap();
}

#[test]
fn what_other_contents_at_the_path_of_a_removed_object_need_stays() {
    // The proof of the object outlives it, and then describes another tree.
    let fixture = installed();
    assert_eq!(fixture.collect(1, 0, 1).unwrap().objects, 1);
    assert_eq!(fixture.there(), [DEP, LONE]);
    build_at(&fixture.temp.path().join("store"), ROOT, LONE);
    let done = fixture.collect(2, 0, 10).unwrap();
    assert_eq!((done.objects, kept(&done)), (0, vec![ROOT]));
    assert_eq!(fixture.there(), [ROOT, DEP, LONE]);

    // The same in what only a failing object keeps.
    let fixture = installed();
    fixture.edit(ROOT, true);
    fs::remove_file(fixture.path(DEP)).unwrap();
    build_at(&fixture.temp.path().join("store"), DEP, LONE);
    let done = fixture.collect(1, 0, 10).unwrap();
    assert_eq!((done.objects, kept(&done)), (0, vec![ROOT, DEP]));
    assert_eq!(fixture.there(), [ROOT, DEP, LONE]);
}

#[test]
fn nothing_goes_when_the_files_of_a_failing_object_cannot_be_read() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    let fixture = installed();
    let file = fixture.path(ROOT);
    fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
    for result in [fixture.collect(1, 0, 10), fixture.preview()] {
        let error = result.unwrap_err().to_string();
        assert!(error.contains(ROOT), "{error}");
    }
    assert_eq!(fixture.there(), [ROOT, DEP, LONE]);
}

#[test]
fn names_of_objects_that_are_not_there_change_nothing() {
    let fixture = installed();
    let path = fixture.path(ROOT);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&path, format!("{PREFIX}{}-gone", "3".repeat(32))).unwrap();
    let done = fixture.collect(1, 0, 10).unwrap();
    assert_eq!((done.objects, kept(&done)), (1, vec![ROOT]));
    assert_eq!(fixture.there(), [ROOT, DEP]);
}

#[test]
fn nothing_goes_when_a_failing_object_holds_a_pipe() {
    let fixture = installed_with(&["(", "type", "directory", ")"]);
    let object = fixture.path(ROOT);
    fs::set_permissions(&object, fs::Permissions::from_mode(0o755)).unwrap();
    let made = std::process::Command::new("mkfifo")
        .arg(object.join("pipe"))
        .status();
    assert!(made.unwrap().success());
    fs::set_permissions(&object, fs::Permissions::from_mode(0o555)).unwrap();
    for result in [fixture.collect(1, 0, 10), fixture.preview()] {
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains("pipe") && error.contains("it is not a file"),
            "{error}"
        );
    }
    assert_eq!(fixture.there(), [ROOT, DEP, LONE]);
}

const MOUNTED: &str = "TEST_STORE_MOUNTED_OBJECT";

// Runs inside the mount namespace that bwrap sets up.
#[test]
#[ignore = "run by nothing_goes_when_something_is_mounted_in_a_failing_object"]
fn mounted_object_child() {
    let store = std::path::PathBuf::from(std::env::var_os(MOUNTED).unwrap());
    let registry = Registry::open(&store).unwrap();
    let bytes = nar(&["(", "type", "regular", "contents", "data", ")"]);
    let client = Cache::signed(LONE, "", &bytes, &bytes).client;
    for result in [
        registry.collect(&client, 1, 0, 10, || Ok(vec![])),
        registry.preview_collect(&client, 1, || Ok(vec![])),
    ] {
        let error = result.unwrap_err().to_string();
        assert!(error.contains("something is mounted there"), "{error}");
        assert!(error.contains(ROOT), "{error}");
    }
}

// Needs bwrap and user namespaces, and skips without them.
#[test]
fn nothing_goes_when_something_is_mounted_in_a_failing_object() {
    use std::process::Command;
    let directory = ["(", "type", "directory", ")"];
    let file = ["(", "type", "regular", "contents", "data", ")"];
    for (node, on_file) in [(&directory[..], false), (&file[..], true)] {
        let mut tokens = vec!["(", "type", "directory", "entry", "(", "name", "d", "node"];
        tokens.extend(node);
        tokens.extend([")", ")"]);
        let fixture = installed_with(&tokens);
        let store = fixture.temp.path().join("store");
        let mounted = fixture.temp.path().join("mounted");
        if on_file {
            fs::write(&mounted, "other").unwrap();
        } else {
            fs::create_dir(&mounted).unwrap();
            fs::write(mounted.join("file"), "other").unwrap();
        }
        let bwrap = |args: &[&std::ffi::OsStr]| {
            Command::new("bwrap")
                .args(["--dev-bind", "/", "/"])
                .args(args)
                .env(MOUNTED, &store)
                .status()
        };
        if !bwrap(&["--".as_ref(), "true".as_ref()]).is_ok_and(|status| status.success()) {
            eprintln!("skipped: bwrap cannot create a mount namespace here");
            return;
        }
        let exe = std::env::current_exe().unwrap();
        let test = module_path!().split_once("::").unwrap().1;
        let status = bwrap(&[
            "--bind".as_ref(),
            mounted.as_os_str(),
            fixture.path(ROOT).join("d").as_os_str(),
            "--".as_ref(),
            exe.as_os_str(),
            "--exact".as_ref(),
            format!("{test}::mounted_object_child").as_ref(),
            "--ignored".as_ref(),
            "--quiet".as_ref(),
        ]);
        assert!(status.unwrap().success(), "{on_file}");
        assert_eq!(fixture.there(), [ROOT, DEP, LONE]);
        // Without the mount, all of it goes.
        let done = fixture.collect(1, 0, 10).unwrap();
        assert_eq!((done.objects, kept(&done)), (3, vec![]));
    }
}

#[test]
fn a_preview_leaves_no_history() {
    let fixture = installed();
    fixture.preview().unwrap();
    let history = fixture
        .temp
        .path()
        .join("store/.mise-pkg-roots-v1/grace-v1");
    assert!(!history.exists());
}
