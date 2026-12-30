use super::existing::supports_reuse;
use super::*;
use crate::{SharedObject, SharedObjects, refused_trees, relocate_trees, remove_tree};
use std::collections::BTreeSet;

const APP: &str = "/nix/store/11111111111111111111111111111111-app";
const TOOL: &str = "/nix/store/22222222222222222222222222222222-tool";
const LIB: &str = "/nix/store/33333333333333333333333333333333-lib";

/// A root short enough for names from digests, with `share`, `state` and the
/// unrelocated trees in `in`.
struct Root(Temp);

impl Root {
    fn new() -> Self {
        let tmp = Path::new("/tmp").canonicalize().unwrap();
        let dir = Builder::new().prefix("s").rand_bytes(5).tempdir_in(tmp);
        let dir = dir.unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let root = Self(dir.into());
        for name in ["share", "state", "in"] {
            root.private(name);
        }
        let write = |object: &str, name: &str, text: &str| {
            let dir = root.tree(object);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(name), text).unwrap();
        };
        // The library names a path that is no dependency of its own but one of the app.
        write(LIB, "lib", &format!("self {LIB} not {TOOL}\n"));
        write(TOOL, "tool", &format!("self {TOOL} uses {LIB}/lib\n"));
        symlink(
            format!("./../{}/lib", name(LIB)),
            root.tree(TOOL).join("near"),
        )
        .unwrap();
        write(APP, "app", &format!("self {APP} uses {TOOL}/tool\n"));
        symlink(format!("{LIB}/lib"), root.tree(APP).join("whole")).unwrap();
        // How the private store keeps relative links between objects.
        let link = format!("./../{}/tool", name(TOOL));
        symlink(link, root.tree(APP).join("near")).unwrap();
        let link = format!("./../{}/app", name(APP));
        symlink(link, root.tree(APP).join("own")).unwrap();
        root
    }

    fn at(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    fn private(&self, name: &str) -> PathBuf {
        let dir = self.at(name);
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    fn tree(&self, object: &str) -> PathBuf {
        self.at("in").join(name(object))
    }

    fn shared(&self) -> SharedObjects {
        let shared = |path: &str, closure: &[&str]| {
            let closure = closure.iter().map(|path| (*path).to_owned()).collect();
            SharedObject::new(object(path), self.tree(path), closure)
        };
        let objects = vec![shared(TOOL, &[LIB]), shared(LIB, &[])];
        SharedObjects::new(&self.at("share"), objects).unwrap()
    }

    fn own(&self) -> [(StoreObject, PathBuf); 1] {
        [(object(APP), self.tree(APP))]
    }

    /// Relocate `wanted` and move them to their places.
    fn publish(&self, wanted: &[&str]) {
        let shared = self.shared();
        let wanted: BTreeSet<_> = wanted.iter().map(|path| (*path).to_owned()).collect();
        let stage = self.private("stage");
        shared.relocate(&wanted, &stage).unwrap();
        for (object, path) in shared.objects() {
            if wanted.contains(&object.store_path) {
                let from = stage.join(path.file_name().unwrap());
                jdix_core::sealed::rename(&from, path).unwrap();
            }
        }
        fs::remove_dir(&stage).unwrap();
        shared.record(&wanted, &self.at("state")).unwrap();
    }

    fn different(&self, every_byte: bool) -> Vec<String> {
        let checked = self.shared().check(&self.at("state"), every_byte);
        checked.unwrap().into_keys().collect()
    }
}

fn name(path: &str) -> &str {
    &path["/nix/store/".len()..]
}

fn object(path: &str) -> StoreObject {
    StoreObject {
        store_path: path.into(),
        nar_hash: format!("sha256:{}", "0".repeat(52)),
    }
}

fn local(shared: &SharedObjects, wanted: &str) -> PathBuf {
    let mut objects = shared.objects();
    let found = objects.find(|(object, _)| object.store_path == wanted);
    found.unwrap().1.to_owned()
}

fn text(path: PathBuf) -> String {
    fs::read_to_string(path).unwrap()
}

#[test]
fn a_prefix_refers_to_the_shared_objects() {
    let root = Root::new();
    if !supports_reuse(&root.at("share")) {
        return;
    }
    root.publish(&[LIB, TOOL]);
    let shared = root.shared();
    let (tool, lib) = (local(&shared, TOOL), local(&shared, LIB));
    let prefix = root.private("p");
    let report = shared.relocate_trees(&root.own(), &prefix).unwrap();

    assert_eq!(report.objects.len(), 1);
    let app = &report.objects[0].path;
    assert_eq!(prefix.read_dir().unwrap().count(), 1);
    assert_eq!(
        text(app.join("app")),
        format!("self {} uses {}/tool\n", app.display(), tool.display())
    );
    assert_eq!(fs::read_link(app.join("near")).unwrap(), tool.join("tool"));
    assert_eq!(fs::read_link(app.join("whole")).unwrap(), lib.join("lib"));
    let own = fs::read_link(app.join("own")).unwrap();
    assert!(own.is_relative());
    assert_eq!(app.join(own).canonicalize().unwrap(), app.join("app"));
    assert_eq!(
        text(tool.join("tool")),
        format!("self {} uses {}/lib\n", tool.display(), lib.display())
    );
    assert!(fs::read_link(tool.join("near")).unwrap().is_relative());
    assert_eq!(text(tool.join("near")), text(lib.join("lib")));

    assert_eq!(shared.verify_trees(&root.own(), &prefix).unwrap(), report);
    shared.verify_at(&report, &prefix).unwrap();
    // It does not pass for a prefix that holds its whole closure.
    let all: Vec<_> = [APP, TOOL, LIB]
        .map(|path| (object(path), root.tree(path)))
        .into();
    assert!(crate::verify_relocated_trees(&all, &prefix).is_err());
    let whole = root.private("w");
    relocate_trees(&all, &whole, &whole).unwrap();
    assert!(shared.verify_trees(&root.own(), &whole).is_err());

    let file = app.join("app");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&file, text(file.clone()).replace("self", "SELF")).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
    assert!(shared.verify_trees(&root.own(), &prefix).is_err());
    assert!(shared.verify_at(&report, &prefix).is_err());
}

/// Two projects can get the same library with a different build of what it uses, one of
/// them from a cache that the other doesn't trust.
#[test]
fn an_object_with_another_dependency_is_another_shared_object() {
    let root = Root::new();
    if !supports_reuse(&root.at("share")) {
        return;
    }
    let shared = |lib: &StoreObject, tree: PathBuf| {
        let tool = SharedObject::new(object(TOOL), root.tree(TOOL), [LIB.to_owned()].into());
        let lib = SharedObject::new(lib.clone(), tree, BTreeSet::new());
        SharedObjects::by_closure(&root.at("share"), vec![tool, lib]).unwrap()
    };
    let ours = shared(&object(LIB), root.tree(LIB));
    let mut other = object(LIB);
    other.nar_hash = other.nar_hash.replace('0', "1");
    fs::create_dir(root.at("other")).unwrap();
    fs::write(root.at("other").join("lib"), "other").unwrap();
    let theirs = shared(&other, root.at("other"));

    let state = root.at("state");
    let wanted: BTreeSet<_> = [LIB.to_owned(), TOOL.to_owned()].into();
    for (at, shared) in [("a", &theirs), ("b", &ours)] {
        let missing = shared.check(&state, false).unwrap();
        assert_eq!(missing.keys().cloned().collect::<BTreeSet<_>>(), wanted);
        let stage = root.private(at);
        shared.relocate(&wanted, &stage).unwrap();
        for (_, path) in shared.objects() {
            let staged = stage.join(path.file_name().unwrap());
            jdix_core::sealed::rename_path_noreplace(&staged, path).unwrap();
        }
        shared.record(&wanted, &state).unwrap();
        assert!(shared.check(&state, false).unwrap().is_empty());
    }
    assert_ne!(local(&ours, TOOL), local(&theirs, TOOL));
    assert!(text(local(&ours, TOOL).join("tool")).contains(local(&ours, LIB).to_str().unwrap()));
    assert!(theirs.check(&state, true).unwrap().is_empty());

    // Even at the same place, the fingerprint of one doesn't vouch for the other.
    let (at, theirs_at) = (local(&ours, TOOL), local(&theirs, TOOL));
    let manifest = |path: &Path| state.join(path.file_name().unwrap());
    let alone = |shared: &SharedObjects| {
        let mut alone = shared.alone(&shared.objects[TOOL].object, &state);
        (alone.path, alone.manifest) = (at.clone(), manifest(&at));
        alone.unchanged()
    };
    assert!(alone(&ours) && !alone(&theirs));
    assert_ne!(at, theirs_at);
}

#[test]
fn a_closure_that_refers_to_itself_in_a_circle_is_refused() {
    let root = Root::new();
    let shared = |path: &str, of: &[&str]| {
        let of = of.iter().map(|path| (*path).to_owned()).collect();
        SharedObject::new(object(path), root.tree(path), of)
    };
    let dir = root.at("share");
    // An object may name itself.
    let own = vec![shared(TOOL, &[LIB, TOOL]), shared(LIB, &[LIB])];
    assert!(SharedObjects::by_closure(&dir, own).is_ok());
    let circle = vec![shared(TOOL, &[LIB]), shared(LIB, &[TOOL])];
    assert!(SharedObjects::by_closure(&dir, circle).is_err());
}

#[test]
fn an_unchanged_prefix_beside_shared_objects_is_not_read_again() {
    let root = Root::new();
    if !supports_reuse(&root.at("share")) {
        return;
    }
    root.publish(&[LIB, TOOL]);
    let shared = root.shared();
    let prefix = root.private("p");
    let manifest = root.at("state").join("own");
    let report = shared.relocate_trees(&root.own(), &prefix).unwrap();
    shared.record_trees(&report, &prefix, &manifest).unwrap();
    let full = || crate::fingerprint::FULL_CHECKS.get();
    let check = |shared: &SharedObjects| {
        let check = crate::Check::Fingerprint(&manifest);
        shared.verify_trees_with(&root.own(), &prefix, check)
    };
    let before = full();
    assert_eq!(check(&shared).unwrap(), report);
    assert_eq!(full(), before);
    // The same own objects beside other shared ones need another look.
    let mut lib = object(LIB);
    lib.nar_hash = lib.nar_hash.replace('0', "1");
    let tool = SharedObject::new(object(TOOL), root.tree(TOOL), [LIB.to_owned()].into());
    let lib = SharedObject::new(lib, root.tree(LIB), BTreeSet::new());
    let other = SharedObjects::new(&root.at("share"), vec![tool, lib]).unwrap();
    assert!(check(&other).is_err());
    assert_eq!(full(), before + 1);
    // Without a fingerprint every byte is read, and a change is found.
    assert_eq!(check(&shared).unwrap(), report);
    let file = report.objects[0].path.join("app");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&file, text(file.clone()).replace("self", "SELF")).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
    assert!(check(&shared).is_err());
}

// The library names the tool, which it has no reference to. Whoever needs it
// first must not decide where that leads.
#[test]
fn a_shared_object_depends_on_its_own_closure_only() {
    let root = Root::new();
    if !supports_reuse(&root.at("share")) {
        return;
    }
    root.publish(&[LIB, TOOL]);
    let (lib, tool) = (local(&root.shared(), LIB), local(&root.shared(), TOOL));
    let both = text(lib.join("lib"));
    assert!(
        both.contains("/_") && !both.contains(tool.to_str().unwrap()),
        "{both}"
    );
    let time = lib.metadata().unwrap().modified().unwrap();
    assert_eq!(
        time,
        std::time::UNIX_EPOCH + std::time::Duration::from_secs(1)
    );

    crate::remove_tree(&lib).unwrap();
    let alone = SharedObject::new(object(LIB), root.tree(LIB), BTreeSet::new());
    let shared = SharedObjects::new(&root.at("share"), vec![alone]).unwrap();
    let stage = root.private("alone");
    shared.relocate(&[LIB.to_owned()].into(), &stage).unwrap();
    let staged = stage.join(lib.file_name().unwrap());
    assert_eq!(text(staged.join("lib")), both);
    assert_eq!(staged.metadata().unwrap().modified().unwrap(), time);
}

#[test]
fn a_check_finds_missing_and_changed_objects() {
    let root = Root::new();
    if !supports_reuse(&root.at("share")) {
        return;
    }
    assert_eq!(root.different(false), [TOOL, LIB]);
    root.publish(&[LIB]);
    assert_eq!(root.different(false), [TOOL]);
    root.publish(&[TOOL]);
    for every_byte in [true, false] {
        assert!(root.different(every_byte).is_empty());
    }

    // Same length, mode and time.
    let file = local(&root.shared(), LIB).join("lib");
    let time = file.metadata().unwrap().modified().unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&file, text(file.clone()).replace("self", "SELF")).unwrap();
    let opened = fs::File::options().write(true).open(&file).unwrap();
    opened.set_modified(time).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
    for every_byte in [true, false, false] {
        assert_eq!(root.different(every_byte), [LIB], "{every_byte}");
    }

    // An extra file, too, and a manifest vouches only for its own object.
    let tool = local(&root.shared(), TOOL);
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(tool.join("extra"), "").unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o555)).unwrap();
    assert_eq!(root.different(false), [TOOL, LIB]);
}

#[test]
fn an_unchanged_object_is_not_read_again() {
    let root = Root::new();
    if !supports_reuse(&root.at("share")) {
        return;
    }
    root.publish(&[LIB, TOOL]);
    let lib = root.tree(LIB).join("lib");
    // The comparison would fail with another source.
    fs::write(&lib, "other").unwrap();
    assert!(root.different(false).is_empty());
    assert_eq!(root.different(true), [LIB]);
    // Every manifest is of the version, path and contents.
    for entry in root.at("state").read_dir().unwrap() {
        fs::remove_file(entry.unwrap().path()).unwrap();
    }
    assert_eq!(root.different(false), [LIB]);
    fs::write(&lib, format!("self {LIB} not {TOOL}\n")).unwrap();
    assert!(root.different(false).is_empty());
    assert_eq!(root.at("state").read_dir().unwrap().count(), 2);
}

#[test]
fn a_quick_look_finds_what_is_not_in_its_place() {
    let root = Root::new();
    if !supports_reuse(&root.at("share")) {
        return;
    }
    let (lib, tool) = (local(&root.shared(), LIB), local(&root.shared(), TOOL));
    let state = root.at("state");
    let look_for = |object: &StoreObject, at: &Path| {
        SharedObjects::are_in_place(&state, [(object, at.to_owned())])
    };
    let look = |path: &str, at: &Path| look_for(&object(path), at);
    assert!(!look(LIB, &lib));
    root.publish(&[LIB, TOOL]);
    assert!(look(LIB, &lib) && look(TOOL, &tool));
    // Not the same object, or not with these contents.
    assert!(!look(LIB, &tool));
    let mut other = object(LIB);
    other.nar_hash = other.nar_hash.replacen('0', "1", 1);
    assert!(!look_for(&other, &lib));
    let both = [object(TOOL), object(LIB)];
    let all = |second: &Path| {
        let at = [tool.clone(), second.to_owned()];
        SharedObjects::are_in_place(&state, both.iter().zip(at))
    };
    assert!(all(&lib) && !all(&tool));

    // A changed mode shows, even once it is what it was.
    fs::set_permissions(&lib, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(!look(LIB, &lib));
    fs::set_permissions(&lib, fs::Permissions::from_mode(0o555)).unwrap();
    assert!(!look(LIB, &lib));
    // The next check finds nothing wrong and leaves a new fingerprint.
    assert!(root.different(false).is_empty());
    assert!(look(LIB, &lib));

    // A damaged fingerprint vouches for nothing. A missing one says nothing.
    let manifest = state.join(lib.file_name().unwrap());
    let whole = fs::read(&manifest).unwrap();
    fs::write(&manifest, &whole[..200]).unwrap();
    assert!(!look(LIB, &lib));
    fs::remove_file(&manifest).unwrap();
    assert!(look(LIB, &lib));
    remove_tree(&lib).unwrap();
    assert!(!look(LIB, &lib));
    // Nor does one that others could have written.
    fs::set_permissions(&state, fs::Permissions::from_mode(0o777)).unwrap();
    assert!(!look(TOOL, &tool));
}

/// Until somebody repairs it, and whatever its fingerprint said before.
#[test]
fn a_quick_look_refuses_what_a_check_found_different() {
    let root = Root::new();
    if !supports_reuse(&root.at("share")) {
        return;
    }
    let lib = local(&root.shared(), LIB);
    let state = root.at("state");
    let manifest = state.join(lib.file_name().unwrap());
    let wanted = object(LIB);
    let look = || SharedObjects::are_in_place(&state, [(&wanted, lib.clone())]);
    root.publish(&[LIB, TOOL]);
    for lost in [false, true] {
        fs::set_permissions(&lib, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(lib.join("extra"), "").unwrap();
        fs::set_permissions(&lib, fs::Permissions::from_mode(0o555)).unwrap();
        if lost {
            fs::remove_file(&manifest).unwrap();
        }
        assert_eq!(root.different(false).len(), 1);
        assert!(!look());
        // It still is, and no check takes the word of its fingerprint.
        assert_eq!(root.different(false).len(), 1);
        assert!(!look());

        fs::set_permissions(&lib, fs::Permissions::from_mode(0o755)).unwrap();
        fs::remove_file(lib.join("extra")).unwrap();
        fs::set_permissions(&lib, fs::Permissions::from_mode(0o555)).unwrap();
        assert!(!look());
        // One that is good again but can't be recorded has no fingerprint.
        let alone = || crate::fingerprint::Alone {
            closure: None,
            object: &wanted,
            path: lib.clone(),
            held: None,
            manifest: manifest.clone(),
        };
        let touch = || fs::set_permissions(&lib, fs::Permissions::from_mode(0o555));
        crate::fingerprint::recording(&state, &[alone()], touch, |(), _| Some(true)).unwrap();
        assert!(!manifest.exists() && look());
        assert!(root.different(false).is_empty());
        assert!(manifest.exists() && look());
    }
}

#[test]
fn a_long_shared_directory_is_unsupported() {
    let root = Root::new();
    for (len, fits) in [(34, true), (35, false)] {
        let rest = len - root.0.path().as_os_str().len() - 1;
        let dir = root.private(&"d".repeat(rest));
        let shared = SharedObject::new(object(LIB), root.tree(LIB), BTreeSet::new());
        match SharedObjects::new(&dir, vec![shared]) {
            Ok(_) => assert!(fits),
            Err(error) => {
                assert!(!fits);
                assert_eq!(error.kind(), ErrorKind::Unsupported);
            }
        }
    }
}

// They are compared at the same time, but what is reported doesn't show it.
#[test]
fn each_of_many_objects_reports_its_first_difference() {
    let root = Root::new();
    if !supports_reuse(&root.at("share")) {
        return;
    }
    let path = |at: usize| format!("/nix/store/{:0>32}-many", at + 100);
    let objects = (0..40).map(|at| {
        let tree = root.tree(&path(at));
        fs::create_dir(&tree).unwrap();
        for file in 0..20 {
            let text = format!("{} in {}\n", path(at), file).repeat(500);
            fs::write(tree.join(format!("{file:02}")), text).unwrap();
        }
        SharedObject::new(object(&path(at)), tree, BTreeSet::new())
    });
    let shared = SharedObjects::new(&root.at("share"), objects.collect()).unwrap();
    let state = root.at("state");
    let stage = root.private("stage");
    let missing = shared.check(&state, true).unwrap();
    assert_eq!(missing.len(), 40);
    shared
        .relocate(&missing.into_keys().collect(), &stage)
        .unwrap();
    for (_, to) in shared.objects() {
        jdix_core::sealed::rename(&stage.join(to.file_name().unwrap()), to).unwrap();
    }
    assert!(shared.check(&state, true).unwrap().is_empty());

    // The last byte of the first one, so that later files fail earlier.
    for (at, file) in [(7, "03"), (7, "04"), (7, "19"), (21, "00"), (39, "19")] {
        let file = local(&shared, &path(at)).join(file);
        let mut bytes = fs::read(&file).unwrap();
        *bytes.last_mut().unwrap() = b'x';
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        fs::write(&file, bytes).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
    }
    crate::remove_tree(&local(&shared, &path(30))).unwrap();
    for _ in 0..5 {
        for every_byte in [true, false] {
            let different = shared.check(&state, every_byte).unwrap();
            let expected = [7, 21, 30, 39].map(path);
            assert_eq!(different.keys().cloned().collect::<Vec<_>>(), expected);
            for (at, file) in [(7, "03"), (21, "00"), (39, "19")] {
                let error = different[&path(at)].to_string();
                let file = local(&shared, &path(at)).join(file);
                let tree = root.tree(&path(at));
                assert!(error.starts_with(tree.to_str().unwrap()), "{error}");
                assert!(error.ends_with(file.to_str().unwrap()), "{error}");
            }
            assert_eq!(different[&path(30)].kind(), ErrorKind::NotFound);
        }
    }
}

// What is read whole is the original, whatever is left of the installed file.
#[test]
fn the_originals_decide_how_much_memory_a_comparison_may_take() {
    let root = Root::new();
    let shared = root.shared();
    let needed = |path: &str| crate::shared::needed(&shared, path);
    let small = needed(LIB);
    assert_eq!(small, 3 * text(root.tree(LIB).join("lib")).len());
    let large = root.tree(LIB).join("sub");
    fs::create_dir(&large).unwrap();
    let large = fs::File::create(large.join("large")).unwrap();
    large.set_len(200 << 20).unwrap();
    // The installed object is missing here, and would say nothing.
    assert!(!local(&shared, LIB).exists());
    assert_eq!(needed(LIB), 600 << 20);
    // Nobody knows: no other comparison beside it.
    crate::remove_tree(&root.tree(LIB)).unwrap();
    assert!(needed(LIB) > 1 << 40);
}

#[test]
fn a_check_reports_a_task_only_when_it_compares() {
    use jdix_core::progress::{Outcome, Recorder, outcomes};
    let root = Root::new();
    if !supports_reuse(&root.at("share")) {
        return;
    }
    let tasks = |every_byte: bool| {
        let (different, events) = Recorder::record(|| root.different(every_byte));
        (different.len(), outcomes(&events))
    };
    // Both are missing, so there is nothing to compare.
    assert_eq!(tasks(true), (2, vec![]));
    root.publish(&[LIB, TOOL]);
    assert_eq!(tasks(false), (0, vec![]));
    let compared = ("verifying store paths".to_owned(), Outcome::Done);
    assert_eq!(tasks(true), (0, vec![compared]));
}

#[test]
fn every_dependency_of_a_shared_object_is_shared() {
    let root = Root::new();
    let shared = SharedObject::new(object(TOOL), root.tree(TOOL), [LIB.to_owned()].into());
    assert!(SharedObjects::new(&root.at("share"), vec![shared]).is_err());
}

#[cfg(target_os = "linux")]
#[test]
fn a_host_that_labels_files_shares_nothing() {
    let root = Root::new();
    if !supports_reuse(&root.at("share")) {
        return;
    }
    root.publish(&[LIB, TOOL]);
    let stage = root.private("stage");
    crate::tree::LABELED.set(true);
    let relocated = root.shared().relocate(&[LIB.to_owned()].into(), &stage);
    let checked = root.shared().check(&root.at("state"), true);
    crate::tree::LABELED.set(false);
    assert_eq!(relocated.unwrap_err().kind(), ErrorKind::Unsupported);
    assert_eq!(checked.unwrap_err().kind(), ErrorKind::Unsupported);
}

/// What this version wrote, as only a look at every byte shows.
#[test]
fn a_shared_object_with_other_contents_is_a_failed_check() {
    let root = Root::new();
    if !supports_reuse(&root.at("share")) {
        return;
    }
    root.publish(&[LIB]);
    let checked = || jdix_core::checks::watch(|| root.different(true));
    // One that is only missing is none.
    assert_eq!(checked(), (vec![TOOL.to_owned()], None));
    fs::write(root.tree(LIB).join("lib"), "other").unwrap();
    let (different, refused) = checked();
    assert_eq!(different, [TOOL, LIB]);
    assert!(refused.unwrap().contains(LIB));
}

/// Without a source, and whichever version left the fingerprint.
#[test]
fn a_fingerprint_of_another_version_vouches_for_every_file() {
    let root = Root::new();
    if !supports_reuse(&root.at("share")) {
        return;
    }
    root.publish(&[LIB, TOOL]);
    let (share, state) = (root.at("share"), root.at("state"));
    let lib = local(&root.shared(), LIB);
    let wanted = object(LIB);
    let look_for = |object: &StoreObject, at: &Path| {
        SharedObjects::are_unchanged(&share, &state, [(object, at.to_owned())])
    };
    let look = || look_for(&wanted, &lib);
    assert!(look());

    let manifest = state.join(lib.file_name().unwrap());
    let written = fs::read(&manifest).unwrap();
    let version = crate::fingerprint::MAGIC.len() + 4;
    let counted = version + 4;
    let names = u64::from_le_bytes(written[counted..counted + 8].try_into().unwrap());
    let bound = counted + 8 + names as usize;
    let counts = written[counted + 8..bound].iter();
    let counts = counts.filter(|&&byte| byte == b',').count();
    let kinds = |names: &str, count: usize| {
        let object = lib.as_os_str().len() + wanted.store_path.len() + wanted.nar_hash.len();
        let report = bound + 8 + 8 + 8 + 8 + object;
        let entries = report + 4 + (counts + 2) * 8;
        let mut bytes = written[..version].to_vec();
        bytes.extend((TRANSFORM_VERSION - 1).to_le_bytes());
        bytes.extend((names.len() as u64).to_le_bytes());
        bytes.extend(names.as_bytes());
        bytes.extend(&written[bound..report]);
        bytes.extend(vec![0; 4 + (count + 2) * 8]);
        bytes.extend(&written[entries..]);
        fs::write(&manifest, bytes).unwrap();
    };
    // That version can count other files.
    kinds("one,two,", 2);
    assert!(look());
    assert!(!SharedObjects::are_in_place(
        &state,
        [(&wanted, lib.clone())]
    ));
    kinds("one,two,", 1);
    assert!(!look());
    kinds("one,two,", 2);

    // Not another object, other contents, or a place elsewhere.
    let mut other = object(LIB);
    other.nar_hash = other.nar_hash.replacen('0', "1", 1);
    assert!(!look_for(&other, &lib));
    assert!(!look_for(&object(TOOL), &lib));
    assert!(!look_for(&wanted, &root.tree(LIB)));
    let bytes = fs::read(&manifest).unwrap();
    for wrong in [&bytes[..bytes.len() - 1], &[&bytes[..], b"x"].concat()] {
        fs::write(&manifest, wrong).unwrap();
        assert!(!look());
    }
    fs::write(&manifest, &bytes).unwrap();
    assert!(look());
    for (path, insecure) in [(&manifest, 0o644), (&state, 0o777), (&share, 0o755)] {
        let mode = fs::metadata(path).unwrap().permissions();
        fs::set_permissions(path, fs::Permissions::from_mode(insecure)).unwrap();
        assert!(!look(), "{}", path.display());
        fs::set_permissions(path, mode).unwrap();
        assert!(look());
    }

    // This version would write it differently, which is no failed check. If it then
    // fails before it has, for example without space, nothing vouches for the object
    // any more.
    let checked = |every_byte| jdix_core::checks::watch(|| root.different(every_byte));
    let source = root.tree(LIB).join("lib");
    let original = fs::read(&source).unwrap();
    fs::write(&source, "other").unwrap();
    for every_byte in [false, true] {
        fs::write(&manifest, &bytes).unwrap();
        assert_eq!(checked(every_byte), (vec![LIB.to_owned()], None));
    }
    assert!(!look());
    fs::write(&source, original).unwrap();
    fs::write(&manifest, &bytes).unwrap();
    assert!(look());

    // The same size and time, where a quick look sees nothing.
    let file = lib.join("lib");
    let modified = file.metadata().unwrap().modified().unwrap();
    let changed = text(file.clone()).replacen("not", "NOT", 1);
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&file, changed).unwrap();
    let opened = fs::File::options().write(true).open(&file).unwrap();
    opened.set_modified(modified).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
    assert!(!look());
    // The check of this version finds it, and leaves nothing that vouches for it.
    let (different, refused) = checked(false);
    assert_eq!(different, [LIB]);
    assert!(refused.unwrap().contains(LIB));
    assert!(!look());
    fs::remove_file(&manifest).unwrap();
    assert!(!look());
}

/// Then no new one can be made, so the shells that an earlier version made have to stay.
/// It is the same wherever the difference and what is refused are in the package.
#[test]
fn a_refused_object_keeps_its_fingerprint_whatever_else_differs() {
    let root = Root::new();
    if !supports_reuse(&root.at("share")) {
        return;
    }
    let (share, state) = (root.at("share"), root.at("state"));
    let source = root.tree(LIB);
    for n in 0..200 {
        fs::write(source.join(format!("m{n:03}")), "same").unwrap();
    }
    fs::create_dir(source.join("dir")).unwrap();
    symlink("lib", source.join("link")).unwrap();
    root.publish(&[LIB, TOOL]);
    let shared = root.shared();
    let lib = local(&shared, LIB);
    let manifest = state.join(lib.file_name().unwrap());
    // As an earlier version recorded it.
    let mut bytes = fs::read(&manifest).unwrap();
    let version = crate::fingerprint::MAGIC.len() + 4;
    bytes[version..version + 4].copy_from_slice(&(TRANSFORM_VERSION - 1).to_le_bytes());
    let wanted = object(LIB);
    let unchanged = || SharedObjects::are_unchanged(&share, &state, [(&wanted, lib.clone())]);
    let check = || jdix_core::checks::watch(|| shared.check(&state, false));
    let refused = source.join("zz");
    type Change = fn(&Path);
    let changes: [(&str, Change); 4] = [
        ("a file", |lib| fs::write(lib.join("lib"), "other").unwrap()),
        ("an entry", |lib| {
            fs::write(lib.join("dir/new"), "").unwrap()
        }),
        ("a link", |lib| {
            fs::remove_file(lib.join("link")).unwrap();
            symlink("m000", lib.join("link")).unwrap();
        }),
        ("a longer file", |lib| {
            fs::write(lib.join("m001"), "larger").unwrap()
        }),
    ];
    for (what, change) in changes {
        let restore = || {
            for (name, text) in [
                ("lib", format!("self {LIB} not {TOOL}\n")),
                ("m001", "same".into()),
            ] {
                fs::write(source.join(name), text).unwrap();
            }
            let _ = fs::remove_file(source.join("dir/new"));
            fs::remove_file(source.join("link")).unwrap();
            symlink("lib", source.join("link")).unwrap();
        };
        change(&source);
        // This version would write it differently, and can.
        fs::write(&manifest, &bytes).unwrap();
        let (different, noted) = check();
        let different: Vec<_> = different.unwrap().into_keys().collect();
        assert_eq!((different, noted), (vec![LIB.to_owned()], None), "{what}");
        assert!(!unchanged(), "{what}");
        // It refuses something after it.
        fs::write(&manifest, &bytes).unwrap();
        symlink("../../../outside", &refused).unwrap();
        for _ in 0..3 {
            let (checked, noted) = check();
            let error = checked.unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Unsupported, "{what}: {error}");
            assert_eq!(noted, None, "{what}");
            assert!(unchanged(), "{what}");
        }
        fs::remove_file(&refused).unwrap();
        restore();
    }

    // Somebody altered it. That is a failed check, whatever is refused.
    symlink("../../../outside", &refused).unwrap();
    let file = lib.join("lib");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&file, "altered").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
    fs::write(&manifest, &bytes).unwrap();
    let (checked, noted) = check();
    assert_eq!(checked.unwrap_err().kind(), ErrorKind::Unsupported);
    assert!(noted.unwrap().contains(LIB));
    assert!(!unchanged() && !SharedObjects::are_in_place(&state, [(&wanted, lib.clone())]));
    // Nothing else tells whoever may not write.
    let error = shared.check_only().unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unsupported, "{error}");
}

/// Nothing in it differs as far as it was compared, but that isn't all of it. So it keeps
/// the fingerprint that it had, and gets no new one.
#[test]
fn a_partly_compared_object_gets_no_new_fingerprint() {
    for by_host in [false, true] {
        let root = Root::new();
        if !supports_reuse(&root.at("share")) {
            return;
        }
        let source = root.tree(LIB);
        let link = source.join("zz");
        match by_host {
            true => fs::write(source.join(crate::tree::REFUSED_BY_HOST), "same").unwrap(),
            false => symlink("lib", &link).unwrap(),
        }
        root.publish(&[LIB, TOOL]);
        let (shared, state) = (root.shared(), root.at("state"));
        let lib = local(&shared, LIB);
        let manifest = state.join(lib.file_name().unwrap());
        let mut bytes = fs::read(&manifest).unwrap();
        let version = crate::fingerprint::MAGIC.len() + 4;
        bytes[version..version + 4].copy_from_slice(&(TRANSFORM_VERSION - 1).to_le_bytes());
        fs::write(&manifest, &bytes).unwrap();
        crate::tree::HOST_REFUSES.store(by_host, std::sync::atomic::Ordering::SeqCst);
        if !by_host {
            // This version refuses it, and the link that is there isn't compared.
            fs::remove_file(&link).unwrap();
            symlink("../../../outside", &link).unwrap();
        }
        for every_byte in [false, true] {
            let (checked, noted) = jdix_core::checks::watch(|| shared.check(&state, every_byte));
            let error = checked.unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Unsupported, "{by_host}: {error}");
            assert_eq!(noted, None, "{by_host}");
            assert_eq!(fs::read(&manifest).unwrap(), bytes, "{by_host}");
        }
    }
}

/// What is only refused after the walk comes before a difference, too.
#[test]
fn a_refused_link_to_a_font_cache_keeps_the_fingerprint() {
    let root = Root::new();
    if !supports_reuse(&root.at("share")) {
        return;
    }
    root.publish(&[LIB, TOOL]);
    let (shared, state) = (root.shared(), root.at("state"));
    let cache = "dir/0123456789abcdef0123456789abcdef-le64.cache-9";
    symlink(cache, root.tree(LIB).join("zz")).unwrap();
    let manifest = state.join(local(&shared, LIB).file_name().unwrap());
    let mut bytes = fs::read(&manifest).unwrap();
    let version = crate::fingerprint::MAGIC.len() + 4;
    bytes[version..version + 4].copy_from_slice(&(TRANSFORM_VERSION - 1).to_le_bytes());
    fs::write(&manifest, &bytes).unwrap();
    let (checked, noted) = jdix_core::checks::watch(|| shared.check(&state, true));
    assert_eq!(checked.unwrap_err().kind(), ErrorKind::Unsupported);
    assert_eq!(noted, None);
    assert_eq!(fs::read(&manifest).unwrap(), bytes);
}

/// They are all compared, however early the refused one is.
#[test]
fn an_altered_object_is_reported_beside_a_refused_one() {
    let root = Root::new();
    if !supports_reuse(&root.at("share")) {
        return;
    }
    let (share, state) = (root.at("share"), root.at("state"));
    let path = |at: usize| format!("/nix/store/{at:0>32}-many");
    let objects = (0..200).map(|at| {
        let tree = root.tree(&path(at));
        fs::create_dir(&tree).unwrap();
        fs::write(tree.join("f"), "text").unwrap();
        SharedObject::new(object(&path(at)), tree, BTreeSet::new())
    });
    let shared = SharedObjects::new(&share, objects.collect()).unwrap();
    let all: BTreeSet<_> = (0..200).map(path).collect();
    let stage = root.private("stage");
    shared.relocate(&all, &stage).unwrap();
    for (_, to) in shared.objects() {
        jdix_core::sealed::rename(&stage.join(to.file_name().unwrap()), to).unwrap();
    }
    shared.record(&all, &state).unwrap();
    symlink("../../../outside", root.tree(&path(0)).join("zz")).unwrap();
    // The link is new in the original, so an earlier version made this one.
    let manifest = state.join(local(&shared, &path(0)).file_name().unwrap());
    let mut bytes = fs::read(&manifest).unwrap();
    let version = crate::fingerprint::MAGIC.len() + 4;
    bytes[version..version + 4].copy_from_slice(&(TRANSFORM_VERSION - 1).to_le_bytes());
    fs::write(&manifest, bytes).unwrap();
    let file = local(&shared, &path(199)).join("f");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&file, "evil").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
    let (checked, noted) = jdix_core::checks::watch(|| shared.check(&state, true));
    assert_eq!(checked.unwrap_err().kind(), ErrorKind::Unsupported);
    assert!(noted.unwrap().contains(&path(199)));
    for at in 0..200 {
        let (wanted, there) = (object(&path(at)), local(&shared, &path(at)));
        let unchanged = SharedObjects::are_unchanged(&share, &state, [(&wanted, there.clone())]);
        assert_eq!(unchanged, at != 199, "{at}");
        let in_place = SharedObjects::are_in_place(&state, [(&wanted, there)]);
        assert_eq!(in_place, at != 199 && at != 0, "{at}");
    }
}

/// Nothing but the two lines may differ from what this version writes.
#[test]
fn only_an_undamaged_old_start_script_is_no_failed_check() {
    const GLIBC: &str = "/nix/store/44444444444444444444444444444444-glibc-1";
    const DEMO: &str = "/nix/store/55555555555555555555555555555555-demo-bwrap";
    const START: &str = include_str!("../../../jdix/tests/fhs/start.sh");
    let root = Root::new();
    let (share, state) = (root.at("share"), root.at("state"));
    if !supports_reuse(&share) {
        return;
    }
    fs::create_dir(root.tree(GLIBC)).unwrap();
    fs::write(root.tree(DEMO), START.replace("@libc@", GLIBC)).unwrap();
    let glibc = SharedObject::new(object(GLIBC), root.tree(GLIBC), BTreeSet::new());
    let demo = SharedObject::new(object(DEMO), root.tree(DEMO), [GLIBC.to_owned()].into());
    let shared = SharedObjects::new(&share, vec![glibc, demo]).unwrap();
    let all: BTreeSet<_> = [GLIBC.to_owned(), DEMO.to_owned()].into();
    let stage = root.private("stage");
    shared.relocate(&all, &stage).unwrap();
    for (_, path) in shared.objects() {
        let from = stage.join(path.file_name().unwrap());
        jdix_core::sealed::rename(&from, path).unwrap();
    }
    shared.record(&all, &state).unwrap();
    let (demo, glibc) = (local(&shared, DEMO), local(&shared, GLIBC));
    let checked = || {
        let checked = || shared.check_some(all.clone(), &state, true).unwrap();
        let (different, refused) = jdix_core::checks::watch(checked);
        let different: Vec<_> = different.into_keys().collect();
        (different, refused.is_some())
    };
    assert_eq!(checked(), (vec![], false));
    let mode = fs::metadata(&demo).unwrap().permissions();
    let write = |text: &str| {
        fs::set_permissions(&demo, fs::Permissions::from_mode(0o644)).unwrap();
        fs::write(&demo, text).unwrap();
        fs::set_permissions(&demo, mode.clone()).unwrap();
    };
    let old = START.replace("@libc@", glibc.to_str().unwrap());
    let is_object = |path: &str| glibc == Path::new(path);
    assert_eq!(
        crate::adapted_fhs_start(&old, &is_object).unwrap(),
        text(demo.clone())
    );
    let different = vec![DEMO.to_owned()];
    write(&old);
    shared.record(&all, &state).unwrap();
    // An overlay can give files another device than directories. No object that is a file
    // is recorded there, so nothing shows that nobody changed this one.
    let device = |path: &Path| std::os::unix::fs::MetadataExt::dev(&fs::metadata(path).unwrap());
    let recorded = device(&demo) == device(&share);
    assert_eq!(state.join(demo.file_name().unwrap()).exists(), recorded);
    for _ in 0..2 {
        assert_eq!(checked(), (different.clone(), !recorded));
    }
    // It is one for the matcher too, but not the one that belongs here.
    let damaged = old.replacen("in /etc/static ", "in /etc/statix ", 1);
    assert!(crate::adapted_fhs_start(&damaged, &is_object).is_some());
    write(&damaged);
    shared.record(&all, &state).unwrap();
    assert_eq!(checked(), (different.clone(), true));
    // Somebody changed it since it was recorded, also if it looks right.
    write(&old);
    assert_eq!(checked(), (different, true));
}

/// What a relocation into the same prefix refuses, and nothing else, without writing.
#[test]
fn finds_what_a_relocation_would_refuse() {
    let root = Root::new();
    if !supports_reuse(&root.at("share")) {
        return;
    }
    let trees = || [APP, TOOL, LIB].map(|path| (object(path), root.tree(path)));
    let prefix = root.private("p");
    let refused = || refused_trees(&trees(), &prefix).unwrap();
    assert!(refused().is_empty());
    let rom = root.tree(TOOL).join("rom");
    fs::write(
        &rom,
        [b"\x01\x00\xff", LIB.as_bytes(), b"\x00\xff"].concat(),
    )
    .unwrap();
    fs::write(root.tree(LIB).join("rom"), b"\x01\x00\xff").unwrap();
    let found = refused();
    assert_eq!(found.keys().collect::<Vec<_>>(), [TOOL]);
    assert_eq!(fs::read_dir(&prefix).unwrap().count(), 0);
    let error = relocate_trees(&trees(), &prefix, &prefix).unwrap_err();
    assert_eq!(error.to_string(), found[TOOL].to_string());
    assert_eq!(error.kind(), found[TOOL].kind());
}
