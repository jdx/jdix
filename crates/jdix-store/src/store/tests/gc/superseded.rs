//! Local outputs at the path of a signed object that was removed before.
use super::*;

const LONE: &str = "/nix/store/22222222222222222222222222222222-lone";
const TOP: &str = "/nix/store/33333333333333333333333333333333-top";
const REGISTRY: &str = ".mise-pkg-roots-v1";

struct Fixture {
    temp: tempfile::TempDir,
    registry: Registry,
    caches: Vec<(&'static str, Cache)>,
}

impl Fixture {
    /// [ROOT] refers to [DEP], and nothing to [LONE].
    fn new() -> Self {
        let bytes = nar(&["(", "type", "regular", "contents", "data", ")"]);
        let temp = tempfile::tempdir().unwrap();
        let registry = Registry::initialize(&temp.path().join("store")).unwrap();
        let fixture = Self {
            temp,
            registry,
            caches: vec![
                (ROOT, Cache::signed(ROOT, DEP, &bytes, &bytes)),
                (DEP, Cache::signed(DEP, "", &bytes, &bytes)),
                (LONE, Cache::signed(LONE, "", &bytes, &bytes)),
            ],
        };
        fixture.install(ROOT);
        fixture.install(LONE);
        fixture
    }

    fn install(&self, path: &str) -> Object {
        let fetch = |key: &str| {
            let info = |path: &str| key.starts_with(&path[PREFIX.len()..][..32]);
            let found = self.caches.iter().find(|(path, _)| info(path));
            Ok(found.unwrap_or(&self.caches[0]).1.fetch(key))
        };
        let client = &self.caches[0].1.client;
        let guard = self.registry.install(client, path, fetch).unwrap();
        guard.root().clone()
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
            // Where nothing keeps the output, its own check fails, as before.
            let _ = f.reclaim(now, grace, limit);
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
    let _ = f.reclaim(101, 0, 10);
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
