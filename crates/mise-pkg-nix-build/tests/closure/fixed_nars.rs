use super::*;
use mise_pkg_nix_build::FixedOutputNars;
use sha2::Sha512;

fn fixture(sha512: bool) -> (FlakeClosure, String, Vec<u8>) {
    let mut nar = Vec::new();
    token(&mut nar, b"nix-archive-1");
    encode(&mut nar, &Node::File(SRC_TEXT.to_vec(), false));
    let hash = if sha512 {
        FixedHash::NarSha512(Sha512::digest(&nar).into())
    } else {
        FixedHash::Nar(Sha256::digest(&nar).into())
    };
    let path = FixedOutput::from_hash("src.txt", hash).unwrap().path;
    let mut closure = with_source(|drv| {
        drv["outputs"]["out"] = json!({"hash": hash.sri(), "method": hash.method()});
        drv["env"]["out"] = json!(path);
        drv.as_object_mut().unwrap().remove("structuredAttrs");
    });
    closure
        .derivations
        .get_mut(SRC_DRV)
        .unwrap()
        .outputs
        .insert("out".into(), path.clone());
    closure.derivations.get_mut(ROOT_DRV).unwrap().json["env"]["src"] = json!(path);
    (closure, path, nar)
}

fn supplied<'a>(path: &str, nar: &'a [u8]) -> FixedOutputNars<'a> {
    FixedOutputNars::new(BTreeMap::from([(path.to_owned(), nar)]), nar.len()).unwrap()
}

fn plan(
    dirs: &Dirs,
    closure: &FlakeClosure,
    cache: &FakeCache,
    fixed_nars: &FixedOutputNars<'_>,
) -> Result<ClosurePlan, BuildError> {
    ClosurePlan::with_fixed_nars(
        closure,
        Some("out"),
        &cache.client(),
        (&dirs.store, &dirs.builds),
        &BTreeMap::new(),
        fixed_nars,
        |key| cache.fetch(key),
    )
}

#[test]
fn recursive_fixed_outputs_stage_at_their_pinned_paths() {
    for sha512 in [false, true] {
        let (mut closure, path, nar) = fixture(sha512);
        let mut cache = FakeCache::new();
        populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV, TOOL]);
        let fixed_nars = supplied(&path, &nar);
        let dirs = Dirs::new();
        assert!(matches!(
            dirs.plan_closure(&closure, &cache),
            Err(BuildError::Unsupported(reason)) if reason.contains("unsupported fetcher")
        ));
        let package = plan(&dirs, &closure, &cache, &fixed_nars).unwrap();
        assert_eq!(package.builds(), [ROOT_DRV]);
        assert!(package.fetches().is_empty());
        assert!(cache.requested(&path));
        assert!(!cache.requested(BOOT));
        assert!(
            !package
                .cached()
                .iter()
                .any(|entry| entry.store_path == path)
        );
        let object = package
            .objects()
            .find(|object| object.store_path == path)
            .unwrap();
        assert_eq!(fs::read(&object.path).unwrap(), SRC_TEXT);

        closure.drv_path = SRC_DRV.into();
        let root = plan(&dirs, &closure, &cache, &fixed_nars).unwrap();
        assert!(root.builds().is_empty());
        assert!(root.fetches().is_empty());
        let report = root
            .execute_trusted(
                &mut BuildCache::default(),
                no_upstream,
                &dirs.prefix,
                &dirs.prefix,
            )
            .unwrap();
        assert_eq!(report.origins[&path], Origin::LocalSource);
        assert_eq!(
            fs::read(&report.relocation.objects[0].path).unwrap(),
            SRC_TEXT
        );
    }
}

#[test]
fn invalid_supplied_nars_fail_after_a_definite_cache_miss() {
    let (mut closure, path, mut nar) = fixture(false);
    closure.drv_path = SRC_DRV.into();
    nar.push(0);
    let cache = FakeCache::new();
    let dirs = Dirs::new();
    assert!(matches!(
        plan(&dirs, &closure, &cache, &supplied(&path, &nar)),
        Err(BuildError::Invalid(reason)) if reason.contains("NAR digest mismatch")
    ));
    assert!(cache.requested(&path));
    assert!(!dirs.store.join(base(&path)).exists());
    let different = FixedOutput::nar("different", Sha256::digest(&nar).into())
        .unwrap()
        .path;
    assert!(matches!(
        plan(&dirs, &closure, &cache, &supplied(&different, &nar)),
        Err(BuildError::Invalid(reason)) if reason.contains("undeclared fixed output")
    ));
    assert!(matches!(
        FixedOutputNars::new(
            BTreeMap::from([(path, nar.as_slice()), (different, nar.as_slice())]),
            nar.len(),
        ),
        Err(BuildError::Invalid(reason)) if reason.contains("byte budget")
    ));
}

#[test]
fn a_supplied_nar_never_bypasses_cache_authentication() {
    let (mut closure, path, nar) = fixture(false);
    closure.drv_path = SRC_DRV.into();
    let mut cache = FakeCache::new();
    cache.add_nar(&path, nar.clone(), &[]);
    let dirs = Dirs::new();
    let fixed_nars = supplied(&path, &nar);
    let from_cache = plan(&dirs, &closure, &cache, &fixed_nars).unwrap();
    assert_eq!(from_cache.cached()[0].store_path, path);
    let key = narinfo_key(&path);
    let mut malformed = cache.files[&key].clone();
    malformed.push(0);
    let valid = str::from_utf8(&cache.files[&key]).unwrap();
    let signature = valid
        .lines()
        .find_map(|line| line.strip_prefix("Sig: test:"))
        .unwrap();
    let forged = valid.replace(signature, &BASE64_STANDARD.encode([0; 64]));
    for (metadata, expected) in [
        (malformed, "malformed narinfo"),
        (forged.into_bytes(), "no valid trusted signature"),
    ] {
        cache.files.insert(key.clone(), metadata);
        assert!(matches!(
            plan(&dirs, &closure, &cache, &fixed_nars),
            Err(BuildError::Cache(mise_pkg_store::Error::Metadata { reason, .. })) if reason == expected
        ));
    }
}
