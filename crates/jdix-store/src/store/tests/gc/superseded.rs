//! Local outputs at the path of a signed object that was removed before.
use super::*;
use crate::gc::INODE;

const LONE: &str = "/nix/store/22222222222222222222222222222222-lone";
const TOP: &str = "/nix/store/33333333333333333333333333333333-top";
const REGISTRY: &str = ".mise-pkg-roots-v1";

struct Fixture {
    temp: crate::temp::TempDir,
    registry: Registry,
    caches: Vec<(&'static str, Cache)>,
}

impl Fixture {
    /// [ROOT] refers to [DEP], and nothing to [LONE].
    fn new() -> Self {
        Self::with(&nar(&["(", "type", "regular", "contents", "data", ")"]))
    }

    /// With `bytes` as the archive of each object.
    fn with(bytes: &[u8]) -> Self {
        Self::referring(bytes, "")
    }

    /// Whose [DEP] refers to `reference`.
    fn referring(bytes: &[u8], reference: &str) -> Self {
        let temp = crate::temp::tempdir().unwrap();
        let registry = Registry::initialize(&temp.path().join("store")).unwrap();
        let fixture = Self {
            temp,
            registry,
            caches: vec![
                (ROOT, Cache::signed(ROOT, DEP, bytes, bytes)),
                (DEP, Cache::signed(DEP, reference, bytes, bytes)),
                (LONE, Cache::signed(LONE, "", bytes, bytes)),
            ],
        };
        fixture.install(ROOT);
        fixture.install(LONE);
        fixture
    }

    fn fetch(&self, key: &str) -> &[u8] {
        let info = |path: &str| key.starts_with(&path[PREFIX.len()..][..32]);
        let found = self.caches.iter().find(|(path, _)| info(path));
        found.unwrap_or(&self.caches[0]).1.fetch(key)
    }

    fn try_install(&self, path: &str) -> Result<Object, Error> {
        let client = &self.caches[0].1.client;
        let guard = (self.registry).install(client, path, |key| Ok(self.fetch(key)))?;
        Ok(guard.root().clone())
    }

    fn install(&self, path: &str) -> Object {
        self.try_install(path).unwrap()
    }

    fn store(&self) -> std::path::PathBuf {
        self.temp.path().join("store")
    }

    fn proof(&self, path: &str) -> std::path::PathBuf {
        let hash = &path[PREFIX.len()..][..32];
        let proofs = self.store().join(REGISTRY).join("narinfo-v1");
        proofs.join(format!("{hash}.narinfo"))
    }

    fn build(&self, path: &str, contents: &str) -> String {
        let bytes = nar(&["(", "type", "regular", "contents", contents, ")"]);
        let hash = nix_hash(&Sha256::digest(&bytes).into());
        let expected = (bytes.len() as u64, hash.as_str());
        import_verbatim(&self.store(), || Ok(()), path, expected, &[], &bytes[..]).unwrap();
        hash
    }

    /// Build as up to 1.7.0, which kept the old proof and recorded nothing.
    fn build_before(&self, path: &str, contents: &str) -> String {
        let proof = fs::read(self.proof(path)).unwrap();
        let hash = self.build(path, contents);
        assert!(!self.proof(path).exists());
        fs::write(self.proof(path), proof).unwrap();
        fs::set_permissions(self.proof(path), fs::Permissions::from_mode(0o600)).unwrap();
        let records = self.store().join(REGISTRY).join("local-v1");
        let hash_part = &path[PREFIX.len()..][..32];
        fs::remove_file(records.join(format!("{hash_part}.local"))).unwrap();
        hash
    }

    fn reclaim(&self, now: u64, grace: u64, limit: usize) -> io::Result<usize> {
        let client = &self.caches[0].1.client;
        let done = self
            .registry
            .reclaim(client, now, grace, limit, || Ok(vec![]))?;
        Ok(done.objects)
    }

    fn there(&self) -> Vec<&'static str> {
        let all = [ROOT, DEP, LONE, TOP].into_iter();
        all.filter(|path| self.store().join(&path[PREFIX.len()..]).exists())
            .collect()
    }

    fn remove_root(&self) {
        assert_eq!(self.reclaim(100, 0, 1).unwrap(), 1);
        assert_eq!(self.there(), [DEP, LONE]);
        assert!(self.proof(ROOT).exists());
    }
}

#[test]
fn an_output_at_the_path_of_a_removed_object_keeps_what_it_needs() {
    let f = Fixture::new();
    f.remove_root();
    let hash = f.build(ROOT, LONE);
    // The old proof is gone, and what it refers to doesn't count.
    assert!(!f.proof(ROOT).exists());
    let object = f.registry.local(ROOT).unwrap().unwrap();
    assert_eq!(
        (&object.nar_hash, &object.references[..]),
        (&hash, &[LONE.to_owned()][..])
    );
    let lease = f.registry.lease(&object).unwrap();
    assert_eq!(f.reclaim(101, 0, 10).unwrap(), 1);
    assert_eq!(f.there(), [ROOT, LONE]);
    // Nothing needs them any more.
    drop(lease);
    assert_eq!(f.reclaim(102, 0, 10).unwrap(), 2);
    assert!(f.there().is_empty());
    // The signed object can come back, and counts again.
    f.install(ROOT);
    assert!(f.proof(ROOT).exists());
    let _lease = f.registry.lease(&f.install(ROOT)).unwrap();
    assert_eq!(f.reclaim(103, 0, 10).unwrap(), 0);
    assert_eq!(f.there(), [ROOT, DEP]);
}

#[test]
fn an_output_from_before_keeps_what_it_needs() {
    for how in ["pin", "lease", "grace", "limit"] {
        let f = Fixture::new();
        let signed = f.install(ROOT);
        let grace = if how == "grace" { 10 } else { 0 };
        if how == "grace" {
            // The others are old enough to go, the new output isn't.
            assert_eq!(f.reclaim(90, grace, 10).unwrap(), 0);
        }
        assert_eq!(f.reclaim(100, grace, 1).unwrap(), 1);
        assert_eq!(f.there(), [DEP, LONE], "{how}");
        f.build_before(ROOT, LONE);
        let mut lease = None;
        match how {
            "pin" => {
                f.build(TOP, ROOT);
                let top = f.registry.local(TOP).unwrap().unwrap();
                f.registry.pin(&top).unwrap();
            }
            "lease" => lease = Some(f.registry.lease(&signed).unwrap()),
            _ => {}
        }
        for now in [101, 102, 103] {
            let limit = if how == "limit" { 1 } else { 10 };
            let done = f.reclaim(now, grace, limit);
            if how == "limit" {
                // Nothing keeps the output, so its own check fails, as before.
                let error = done.unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
            } else {
                assert_eq!(done.unwrap(), 0, "{how}");
            }
            let there = f.there();
            assert!(there.contains(&ROOT), "{how}");
            assert!(there.contains(&LONE), "{how}");
        }
        drop(lease);
    }
}

#[test]
fn another_import_of_an_output_from_before_records_it() {
    let f = Fixture::new();
    f.remove_root();
    f.build_before(ROOT, LONE);
    assert!(f.registry.local(ROOT).unwrap().is_none());
    f.build(ROOT, LONE);
    assert!(!f.proof(ROOT).exists());
    let object = f.registry.local(ROOT).unwrap().unwrap();
    let _lease = f.registry.lease(&object).unwrap();
    assert_eq!(f.reclaim(101, 0, 10).unwrap(), 1);
    assert_eq!(f.there(), [ROOT, LONE]);
}

#[test]
fn a_proof_of_the_same_contents_stays() {
    let f = Fixture::new();
    f.remove_root();
    f.build(ROOT, "data");
    assert!(f.proof(ROOT).exists());
    let _lease = f.registry.lease(&f.install(ROOT)).unwrap();
    assert_eq!(f.reclaim(101, 0, 10).unwrap(), 1);
    assert_eq!(f.there(), [ROOT, DEP]);
}

#[test]
fn a_proof_stays_while_a_removal_is_unfinished() {
    let f = Fixture::new();
    f.remove_root();
    let journal = f.store().join(REGISTRY).join("reclaim-v1");
    fs::DirBuilder::new().mode(0o700).create(&journal).unwrap();
    f.build(ROOT, LONE);
    assert!(f.proof(ROOT).exists());
    // The output isn't recorded, but its contents tell.
    f.build(TOP, ROOT);
    let _lease = f.registry.lease(&f.registry.local(TOP).unwrap().unwrap());
    assert_eq!(f.reclaim(101, 0, 10).unwrap(), 0);
    assert_eq!(f.there(), [ROOT, DEP, LONE, TOP]);
}

#[test]
fn only_stores_with_local_outputs_check_what_is_kept_and_only_once() {
    use crate::store::fingerprint::FULL;
    let f = Fixture::new();
    let _lease = f.registry.lease(&f.install(ROOT)).unwrap();
    FULL.set(0);
    f.registry
        .reclaim(&f.caches[0].1.client, 1, 10, 10, || Ok(vec![]))
        .unwrap();
    assert_eq!(FULL.get(), 0);
    f.build(TOP, "top");
    FULL.set(0);
    assert_eq!(f.reclaim(2, 10, 10).unwrap(), 0);
    assert_eq!(FULL.get(), 3);
    assert_eq!(f.reclaim(3, 10, 10).unwrap(), 0);
    assert_eq!(FULL.get(), 3);
}

#[test]
fn a_root_for_the_old_contents_is_named() {
    let f = Fixture::new();
    let signed = f.install(ROOT);
    f.remove_root();
    let lease = f.registry.lease(&signed).err();
    assert_eq!(lease.map(|e| e.kind()), Some(io::ErrorKind::NotFound));

    // A lease that started while the old proof was still there.
    let f = Fixture::new();
    f.remove_root();
    f.build_before(ROOT, LONE);
    let lease = f.registry.lease(&signed).unwrap();
    f.build(ROOT, LONE);
    let error = f.reclaim(101, 0, 10).unwrap_err().to_string();
    assert!(error.contains(&format!("a lease holds {ROOT} ")), "{error}");
    assert!(error.contains("End the program"), "{error}");
    assert_eq!(f.there(), [ROOT, DEP, LONE]);
    drop(lease);
    assert_eq!(f.reclaim(102, 0, 10).unwrap(), 3);

    // A pinned object that was deleted by hand.
    let f = Fixture::new();
    f.registry.pin(&signed).unwrap();
    let entry = f.store().join(NAME);
    fs::remove_file(&entry).unwrap();
    f.build(ROOT, LONE);
    let error = f.reclaim(101, 0, 10).unwrap_err().to_string();
    assert!(error.contains(&format!("a pin holds {ROOT} ")), "{error}");
    let fix = format!("delete {} and install", entry.display());
    assert!(error.contains(&fix), "{error}");
    assert_eq!(f.there(), [ROOT, DEP, LONE]);
    // What it says helps.
    fs::remove_file(&entry).unwrap();
    f.install(ROOT);
    assert_eq!(f.reclaim(102, 0, 10).unwrap(), 1);
    assert_eq!(f.there(), [ROOT, DEP]);
}

#[test]
fn a_kept_file_that_cannot_be_read_is_named() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    let f = Fixture::with(&tree("bin", "bin"));
    f.build(TOP, "top");
    let _lease = f.registry.lease(&f.install(ROOT)).unwrap();
    // Not the link to it, which a directory can list first.
    let file = f.store().join(NAME).join("bin");
    let mode = fs::metadata(&file).unwrap().permissions();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
    let error = f.reclaim(101, 0, 10).unwrap_err().to_string();
    assert!(error.contains(&file.display().to_string()), "{error}");
    assert!(error.contains("Make it readable"), "{error}");
    assert_eq!(f.there(), [ROOT, DEP, LONE, TOP]);
    fs::set_permissions(&file, mode).unwrap();
    assert_eq!(f.reclaim(102, 0, 10).unwrap(), 2);
    assert_eq!(f.there(), [ROOT, DEP]);
}

#[test]
fn an_interrupted_cleanup_keeps_what_it_checked() {
    use crate::store::fingerprint::FULL;
    if rustix::process::geteuid().is_root() {
        return;
    }
    let f = Fixture::with(&tree("bin", "bin"));
    f.build(TOP, "top");
    let objects = [f.install(ROOT), f.install(LONE)];
    let _leases = objects.each_ref().map(|o| f.registry.lease(o).unwrap());
    // The last of the three can't be read, which stops the first cleanup.
    let file = f.store().join(&LONE[PREFIX.len()..]).join("bin");
    let mode = fs::metadata(&file).unwrap().permissions();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
    FULL.set(0);
    f.reclaim(101, 0, 10).unwrap_err();
    assert_eq!(FULL.get(), 3);
    fs::set_permissions(&file, mode).unwrap();
    FULL.set(0);
    assert_eq!(f.reclaim(102, 0, 10).unwrap(), 1);
    assert_eq!(FULL.get(), 1);
}

#[test]
fn a_store_that_is_not_admitted_gets_no_fingerprints() {
    let f = Fixture::new();
    f.build(TOP, "top");
    let _lease = f.registry.lease(&f.install(ROOT)).unwrap();
    let client = &f.caches[0].1.client;
    let state = f.temp.path().join(".mise-pkg-state-store/fingerprints-v1");
    let saved = || fs::read_dir(&state).map_or(0, Iterator::count);
    let before = saved();
    let objects = f.registry.objects(client).unwrap();
    let entries: Vec<_> = objects
        .iter()
        .map(|object| Entry {
            object,
            unreferenced_since: None,
        })
        .collect();
    crate::system::ADMITTED.set(Some(0));
    let plan = f.registry.plan(&inventory(&entries), 1, 0);
    crate::system::ADMITTED.set(None);
    assert_eq!(plan.unwrap().candidate_order().ordered.len(), 2);
    assert_eq!(saved(), before);
    f.registry.plan(&inventory(&entries), 1, 0).unwrap();
    assert_eq!(saved(), before + 3);
}

#[test]
fn an_object_that_hides_its_files_keeps_everything_and_is_listed() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    // Another directory, so that the root itself is sound.
    let file = |name| {
        let node = ["(", "type", "regular", "contents", "data", ")"];
        [&["entry", "(", "name", name, "node"], &node[..], &[")"]].concat()
    };
    let mut tokens = vec!["(", "type", "directory", "entry", "(", "name", "d", "node"];
    tokens.extend(["(", "type", "directory"]);
    tokens.extend(file("f"));
    tokens.extend([")", ")", ")"]);
    let f = Fixture::with(&nar(&tokens));
    f.build(TOP, "top");
    let _lease = f.registry.lease(&f.install(ROOT)).unwrap();
    let hidden = f.store().join(NAME).join("d");
    let run = |now| {
        let client = &f.caches[0].1.client;
        f.registry
            .reclaim(client, now, 0, 10, || Ok(vec![]))
            .unwrap()
    };
    fs::set_permissions(&hidden, fs::Permissions::from_mode(0o000)).unwrap();
    let done = run(101);
    assert_eq!((done.objects, done.unverifiable), (0, vec![ROOT.into()]));
    assert_eq!(f.there(), [ROOT, DEP, LONE, TOP]);
    let client = &f.caches[0].1.client;
    let done = f
        .registry
        .collect(client, 101, 0, 10, || Ok(vec![]))
        .unwrap();
    assert_eq!((done.objects, done.kept.len()), (0, 1));
    assert_eq!(done.kept[0].store_path, ROOT);
    assert_eq!(f.there(), [ROOT, DEP, LONE, TOP]);
    fs::set_permissions(&hidden, fs::Permissions::from_mode(0o555)).unwrap();
    let done = run(102);
    assert_eq!((done.objects, done.unverifiable), (2, vec![]));
    assert_eq!(f.there(), [ROOT, DEP]);
}

#[test]
fn collecting_keeps_an_output_from_before_with_what_it_needs() {
    for limit in [1, 10] {
        let f = Fixture::new();
        f.remove_root();
        f.build_before(ROOT, LONE);
        let client = &f.caches[0].1.client;
        for now in [101, 102, 103] {
            f.registry
                .collect(client, now, 0, limit, || Ok(vec![]))
                .unwrap();
        }
        // What the old proof refers to stays too: it could be an edited file.
        assert_eq!(f.there(), [ROOT, DEP, LONE]);
    }
}

#[test]
fn collecting_checks_what_a_damaged_object_in_use_needs() {
    for (how, limit) in [("lease", 1), ("lease", 10), ("grace", 1), ("grace", 10)] {
        let f = Fixture::new();
        let grace = if how == "grace" { 10 } else { 0 };
        let client = &f.caches[0].1.client;
        let collect = |now| f.registry.collect(client, now, grace, limit, || Ok(vec![]));
        let entry = |path: &str| f.store().join(&path[PREFIX.len()..]);
        let root = f.install(ROOT);
        let mut lease = Some(f.registry.lease(&root).unwrap());
        if how == "grace" {
            // LONE is old enough to go afterwards, the others aren't.
            assert_eq!(collect(100).unwrap().objects, 0);
            lease = None;
        }
        // Another output is where the dependency was, and names LONE.
        fs::remove_file(entry(DEP)).unwrap();
        f.build_before(DEP, LONE);
        fs::set_permissions(entry(ROOT), fs::Permissions::from_mode(0o644)).unwrap();
        for now in [111, 112, 113] {
            let done = collect(now).unwrap();
            assert!(done.kept.iter().any(|kept| kept.store_path == ROOT));
            assert_eq!(f.there(), [ROOT, DEP, LONE], "{how} {limit} {now}");
        }
        drop(lease);
    }
}

#[test]
fn collecting_checks_a_cycle_that_it_does_not_remove() {
    let bytes = nar(&["(", "type", "regular", "contents", "data", ")"]);
    let f = Fixture::referring(&bytes, ROOT);
    let client = &f.caches[0].1.client;
    // Another output is where one object of the cycle was, and names LONE.
    fs::remove_file(f.store().join(&DEP[PREFIX.len()..])).unwrap();
    f.build_before(DEP, LONE);
    let preview = f.registry.preview_collect(client, 101, || Ok(vec![]));
    assert_eq!(preview.unwrap().objects, 0);
    for limit in [1, 10] {
        let done = f.registry.collect(client, 101, 0, limit, || Ok(vec![]));
        assert_eq!(done.unwrap().objects, 0);
        assert_eq!(f.there(), [ROOT, DEP, LONE]);
    }
}

#[test]
fn a_preview_checks_what_collecting_checks() {
    // Without local builds, only an edit by hand changes the contents. The
    // cycle isn't removed, so neither looks at it.
    let bytes = nar(&["(", "type", "regular", "contents", "data", ")"]);
    let f = Fixture::referring(&bytes, ROOT);
    let client = &f.caches[0].1.client;
    let entry = f.store().join(&DEP[PREFIX.len()..]);
    let meta = fs::metadata(&entry).unwrap();
    fs::set_permissions(&entry, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&entry, LONE).unwrap();
    let file = fs::File::open(&entry).unwrap();
    file.set_modified(meta.modified().unwrap()).unwrap();
    fs::set_permissions(&entry, meta.permissions()).unwrap();
    let preview = f.registry.preview_collect(client, 101, || Ok(vec![]));
    let done = f.registry.collect(client, 101, 0, 10, || Ok(vec![]));
    let preview = preview.unwrap();
    assert_eq!(preview, done.unwrap());
    assert_eq!((preview.objects, preview.kept.len()), (1, 0));
    assert_eq!(f.there(), [ROOT, DEP]);
}

#[test]
fn a_preview_leaves_an_interrupted_removal_to_collecting() {
    let f = Fixture::new();
    let client = &f.caches[0].1.client;
    crate::gc::INTERRUPT.set(|step| match step {
        "renamed" => Err(io::Error::other("interrupted")),
        _ => Ok(()),
    });
    let done = f.registry.collect(client, 101, 0, 1, || Ok(vec![]));
    crate::gc::INTERRUPT.set(|_| Ok(()));
    done.unwrap_err();
    let preview = f.registry.preview_collect(client, 101, || Ok(vec![]));
    preview.unwrap_err();
    let done = f.registry.collect(client, 101, 0, 10, || Ok(vec![]));
    assert_eq!(done.unwrap().objects, 2);
    assert!(f.there().is_empty());
}

#[test]
fn a_preview_gets_past_what_a_killed_install_left() {
    let f = Fixture::new();
    let client = &f.caches[0].1.client;
    let stage = f.store().join(format!("{STAGE_PREFIX}{}", "a".repeat(24)));
    fs::create_dir(&stage).unwrap();
    fs::set_permissions(&stage, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(stage.join("file"), "part").unwrap();
    let preview = f.registry.preview_collect(client, 101, || Ok(vec![]));
    assert_eq!(preview.unwrap().objects, 3);
    assert!(!stage.exists());
    assert_eq!(f.there(), [ROOT, DEP, LONE]);
}

/// Until this drops, every entry has the same inode number on this thread,
/// which can run other tests later.
struct SameInode;

impl SameInode {
    fn new() -> Self {
        INODE.set(Some(7));
        Self
    }
}

impl Drop for SameInode {
    fn drop(&mut self) {
        INODE.set(None);
    }
}

/// Delete the entry of [ROOT] by hand.
fn delete(f: &Fixture) {
    fs::remove_file(f.store().join(NAME)).unwrap();
}

#[test]
fn an_object_at_the_inode_of_a_deleted_output_is_installed() {
    let _same = SameInode::new();
    let f = Fixture::new();
    f.remove_root();
    f.build(ROOT, LONE);
    // An output that is there is still refused.
    let error = f.try_install(ROOT).unwrap_err().to_string();
    assert!(error.contains("conflicting local inventory"), "{error}");
    assert!(f.registry.local(ROOT).unwrap().is_some());
    delete(&f);
    let object = f.install(ROOT);
    assert!(f.proof(ROOT).exists());
    assert_eq!(f.registry.signed(ROOT).unwrap(), Some(object));
    assert_eq!(f.registry.local(ROOT).unwrap(), None);
}

/// Without a proof, only the record could say what the new entry needs.
#[test]
fn an_unrecorded_object_at_the_inode_of_a_deleted_output_keeps_what_it_needs() {
    let _same = SameInode::new();
    let bytes = nar(&["(", "type", "regular", "contents", DEP, ")"]);
    let mut f = Fixture::with(&bytes);
    f.caches
        .push((TOP, Cache::signed(TOP, ROOT, &bytes, &bytes)));
    let lease = f
        .registry
        .install(&f.caches[0].1.client, TOP, |key| Ok(f.fetch(key)))
        .unwrap();
    delete(&f);
    f.build(ROOT, LONE);
    delete(&f);
    f.caches[0]
        .1
        .client
        .install(ROOT, &f.store(), |key| Ok(f.fetch(key)))
        .unwrap();
    assert_eq!(f.registry.local(ROOT).unwrap(), None);
    // Nobody knows what [ROOT] needs, so nothing is removed until a proof says it.
    let error = f.reclaim(101, 0, 10).unwrap_err().to_string();
    assert!(error.contains(ROOT), "{error}");
    assert_eq!(f.there(), [ROOT, DEP, LONE, TOP]);
    f.install(ROOT);
    assert_eq!(f.reclaim(102, 0, 10).unwrap(), 1);
    assert_eq!(f.there(), [ROOT, DEP, TOP]);
    drop(lease);
}

/// Each way to publish an entry in a store with a registry.
#[test]
fn every_install_drops_the_record_of_a_deleted_output() {
    let _same = SameInode::new();
    type Install = fn(&Fixture) -> bool;
    let ways: [(&str, Install); 6] = [
        ("registry", |f| f.try_install(ROOT).is_ok()),
        ("client", |f| {
            let client = &f.caches[0].1.client;
            let done = client.install(ROOT, &f.store(), |key| Ok(f.fetch(key)));
            done.is_ok()
        }),
        ("verbatim", |f| {
            let client = &f.caches[0].1.client;
            let done = client.install_verbatim(ROOT, &f.store(), |key| Ok(f.fetch(key)));
            done.is_ok()
        }),
        ("closure", |f| {
            let mut verified = VerifiedObjects::default();
            let done = f.caches[0].1.client.install_verbatim_many_checked_after(
                &[ROOT],
                &f.store(),
                &mut verified,
                |key| Ok(f.fetch(key)),
                |_: &[crate::CachedObject]| Ok::<_, Error>(()),
            );
            done.is_ok()
        }),
        ("concurrent closure", |f| {
            let mut verified = VerifiedObjects::default();
            let client = &f.caches[0].1.client;
            let done = client.install_verbatim_many_checked_after_concurrent(
                &[ROOT],
                &f.store(),
                &mut verified,
                4,
                |key: &str| Ok(f.fetch(key)),
                |_: &[crate::CachedObject]| Ok::<_, Error>(()),
            );
            done.is_ok()
        }),
        ("import", |f| {
            f.build(ROOT, DEP);
            true
        }),
    ];
    for (way, install) in ways {
        let f = Fixture::new();
        f.remove_root();
        let old = f.build(ROOT, LONE);
        delete(&f);
        assert!(install(&f), "{way}");
        let record = f.registry.local(ROOT).unwrap();
        if way == "import" {
            let record = record.unwrap();
            assert_ne!(record.nar_hash, old);
            assert_eq!(record.references, [DEP]);
        } else {
            assert_eq!(record, None, "{way}");
        }
        assert_eq!(f.proof(ROOT).exists(), way == "registry", "{way}");
    }
}

#[test]
fn an_install_leaves_the_record_of_an_output_published_meanwhile() {
    let _same = SameInode::new();
    let f = Fixture::new();
    f.remove_root();
    f.build(ROOT, LONE);
    delete(&f);
    // The output gets there after the install looked and before it publishes.
    let mut hash = None;
    let result = f.registry.install(&f.caches[0].1.client, ROOT, |key| {
        if key.starts_with("nar/") && hash.is_none() {
            hash = Some(f.build(ROOT, TOP));
        }
        Ok(f.fetch(key))
    });
    assert!(result.is_err());
    assert_eq!(
        f.registry.local(ROOT).unwrap().unwrap().nar_hash,
        hash.unwrap()
    );
}

#[test]
fn an_import_and_an_install_at_once_leave_the_record_of_what_is_there() {
    let _same = SameInode::new();
    for _ in 0..50 {
        let f = Fixture::new();
        f.remove_root();
        f.build(ROOT, LONE);
        delete(&f);
        let store = f.store();
        let client = &f.caches[0].1.client;
        let bytes = nar(&["(", "type", "regular", "contents", TOP, ")"]);
        let hash = nix_hash(&Sha256::digest(&bytes).into());
        let start = std::sync::Barrier::new(2);
        let imported = std::thread::scope(|scope| {
            let import = scope.spawn(|| {
                let _same = SameInode::new();
                start.wait();
                let expected = (bytes.len() as u64, hash.as_str());
                import_verbatim(&store, || Ok(()), ROOT, expected, &[], &bytes[..]).is_ok()
            });
            start.wait();
            let installed = client.install(ROOT, &store, |key| Ok(f.fetch(key))).is_ok();
            let imported = import.join().unwrap();
            assert_ne!(installed, imported);
            imported
        });
        let record = f.registry.local(ROOT).unwrap();
        assert_eq!(
            record.map(|object| object.nar_hash),
            imported.then_some(hash)
        );
    }
}
