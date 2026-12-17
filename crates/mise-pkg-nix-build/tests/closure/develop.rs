use super::*;
use mise_pkg_nix_build::{Installable, dev_shell_inputs};
use mise_pkg_nix_eval::verified::installable_closure;
use mise_pkg_store::source::{LargeSource, nar_hash};

#[test]
fn selects_and_stages_a_shell_with_a_local_source() {
    let (_, cache, path, nar) = local_app(b"not executable shell code");
    let snapshot = LargeSource::verify(&nar, &nar_hash(&nar)).unwrap();
    let system = format!("{}-linux", std::env::consts::ARCH);
    let shell = installable_closure(
        r#"{"version":7,"root":"root","nodes":{"root":{"inputs":{}}}}"#,
        &snapshot,
        &BTreeMap::new(),
        &system,
        Installable::DevShell(None),
    )
    .unwrap();
    assert_eq!(shell.attribute, format!("devShells.{system}.default"));
    let dirs = Dirs::new();
    let plan = |source: &str, bytes: &[u8]| {
        dev_shell_inputs(
            &shell,
            &cache.client(),
            &dirs.store,
            &BTreeMap::from([(source.to_owned(), bytes)]),
            |key| cache.fetch(key),
        )
    };
    assert!(matches!(
        plan(&shell.outputs()["out"], &nar),
        Err(BuildError::Invalid(_))
    ));
    assert!(cache.requests.borrow().is_empty());
    let staged = plan(&path, &nar).unwrap();
    assert_eq!(staged.len(), 3);
    let src = staged.iter().find(|o| o.store_path == path).unwrap();
    assert_eq!(
        fs::read(src.path.join("message")).unwrap(),
        b"from-snapshot\n"
    );
    assert!(!cache.requested(&shell.outputs()["out"]));
    assert!(matches!(
        plan(&path, b"bad archive"),
        Err(BuildError::Invalid(_))
    ));
    assert!(!cache.requested(&path));
}

#[test]
fn skips_the_shell_output_and_build_only_inputs_even_on_a_root_cache_hit() {
    let mut cache = FakeCache::new();
    populate(
        &mut cache,
        b"not executed",
        &[OUT, BUSYBOX, TOOL, STDENV, BUILDER, src()],
    );
    let dirs = Dirs::new();
    let staged = dev_shell_inputs(
        &closure(),
        &cache.client(),
        &dirs.store,
        &BTreeMap::new(),
        |key| cache.fetch(key),
    )
    .unwrap();
    assert_eq!(
        store_paths(staged.iter().map(|object| object.store_path.as_str())),
        store_paths([BUSYBOX, TOOL, STDENV, BUILDER, src()])
    );
    assert!(!cache.requested(OUT));
    assert!(!cache.requested(BOOT));
    let requests = cache.requests.borrow();
    assert_eq!(
        requests
            .iter()
            .filter(|key| **key == narinfo_key(BUSYBOX))
            .count(),
        1
    );
}

#[test]
fn misses_and_corrupt_inputs_never_fall_back_to_a_build() {
    let mut cache = FakeCache::new();
    populate(
        &mut cache,
        b"not executed",
        &[BUSYBOX, STDENV, BUILDER, src()],
    );
    let dirs = Dirs::new();
    let stage = |cache: &FakeCache| {
        dev_shell_inputs(
            &closure(),
            &cache.client(),
            &dirs.store,
            &BTreeMap::new(),
            |key| cache.fetch(key),
        )
    };
    assert!(
        matches!(stage(&cache), Err(BuildError::Unsupported(msg)) if msg.contains(TOOL_DRV) && msg.contains(TOOL))
    );
    populate(&mut cache, b"", &[TOOL]);
    cache.files.insert(narinfo_key(TOOL), b"malformed".to_vec());
    assert!(matches!(stage(&cache), Err(BuildError::Cache(_))));
    assert!(!cache.requested(OUT));
    assert!(!cache.requested(BOOT));
}

#[test]
fn local_sources_cannot_satisfy_signed_runtime_references() {
    let (app, mut cache, path, nar) = local_app(b"not executed");
    let dirs = Dirs::new();
    let stdenv = app.derivations[&app.drv_path].json["env"]["stdenv"]
        .as_str()
        .unwrap();
    cache.add(stdenv, Node::Dir(vec![]), &[&path]);
    let result = dev_shell_inputs(
        &app,
        &cache.client(),
        &dirs.store,
        &BTreeMap::from([(path.clone(), nar.as_slice())]),
        |key| cache.fetch(key),
    );
    assert!(matches!(result, Err(BuildError::Cache(_))));
    assert!(cache.requested(&path));
    assert!(!dirs.store.join(base(&path)).exists());
}

#[test]
fn staging_needs_known_inputs_but_never_builds_the_shell_itself() {
    let mut cache = FakeCache::new();
    populate(
        &mut cache,
        b"not executed",
        &[BUSYBOX, TOOL, STDENV, BUILDER, src()],
    );
    let dirs = Dirs::new();
    let stage = |shell: &FlakeClosure| {
        dev_shell_inputs(
            shell,
            &cache.client(),
            &dirs.store,
            &BTreeMap::new(),
            |key| cache.fetch(key),
        )
    };
    let mut shell = closure();
    for name in [ROOT_DRV, STDENV_DRV] {
        let drv = &mut shell.derivations.get_mut(name).unwrap().json;
        let attrs = drv["env"].take();
        drv["env"] = json!({"out": attrs["out"]});
        drv["structuredAttrs"] = attrs;
    }
    assert_eq!(stage(&shell).unwrap().len(), 5);
    let mut fixed = closure();
    fixed.derivations.get_mut(ROOT_DRV).unwrap().json["outputs"]["out"] =
        json!({"hash":"sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=", "method":"flat"});
    assert_eq!(stage(&fixed).unwrap().len(), 5);
    assert!(!cache.requested(OUT));

    cache.requests.borrow_mut().clear();
    shell.derivations.get_mut(ROOT_DRV).unwrap().json["inputs"]["drvs"][base(TOOL_DRV)]["dynamicOutputs"] =
        json!({"out":{}});
    assert!(
        matches!(stage(&shell), Err(BuildError::Unsupported(msg)) if msg.contains("dynamic outputs") && !msg.contains("cache"))
    );
    assert!(cache.requests.borrow().is_empty());
}

#[test]
fn verifies_all_shell_metadata_before_publication_and_rechecks_shared_files() {
    let mut cache = FakeCache::new();
    populate(
        &mut cache,
        b"original",
        &[BUSYBOX, STDENV, BUILDER, src(), TOOL],
    );
    let dirs = Dirs::new();
    let stage = |cache: &FakeCache| {
        dev_shell_inputs(
            &closure(),
            &cache.client(),
            &dirs.store,
            &BTreeMap::new(),
            |key| cache.fetch(key),
        )
    };

    // The tool is a later root. Earlier roots must not start downloading.
    let key = narinfo_key(TOOL);
    let good = cache
        .files
        .insert(key.clone(), b"invalid".to_vec())
        .unwrap();
    assert!(matches!(stage(&cache), Err(BuildError::Cache(_))));
    assert!(
        cache
            .requests
            .borrow()
            .iter()
            .all(|k| k.ends_with(".narinfo"))
    );
    assert!(!dirs.store.join(base(BUSYBOX)).exists());
    cache.files.insert(key, good);
    let first = stage(&cache).unwrap();
    cache.requests.borrow_mut().clear();
    assert_eq!(stage(&cache).unwrap(), first);
    assert!(
        cache
            .requests
            .borrow()
            .iter()
            .all(|k| k.ends_with(".narinfo"))
    );

    // Both the tool and stdenv use this object. Preserve size and mode.
    let file = dirs.store.join(base(BUSYBOX)).join("bin/sh");
    let mode = file.metadata().unwrap().permissions();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(&file, b"tampered").unwrap();
    fs::set_permissions(file, mode).unwrap();
    assert!(matches!(stage(&cache), Err(BuildError::Cache(_))));
}

#[test]
fn bounds_the_union_before_fetching_and_stops_on_the_first_bad_response() {
    let mut shell = closure();
    let cache = FakeCache::new();
    let dirs = Dirs::new();
    let stage = |shell: &FlakeClosure| {
        dev_shell_inputs(
            shell,
            &cache.client(),
            &dirs.store,
            &BTreeMap::new(),
            |key| {
                cache.requests.borrow_mut().push(key.to_owned());
                Ok(Cursor::new(vec![0; 65_537]))
            },
        )
    };
    assert!(matches!(
        stage(&shell),
        Err(BuildError::Cache(mise_pkg_store::Error::Limit))
    ));
    assert_eq!(cache.requests.borrow().len(), 1);
    cache.requests.borrow_mut().clear();

    // Four distinct outputs (including /bin/sh) plus 4093 sources.
    let names: Vec<_> = (0..4093).map(|n| format!("{n:032}-source")).collect();
    shell
        .sources
        .extend(names.iter().map(|n| format!("/nix/store/{n}")));
    shell.derivations.get_mut(ROOT_DRV).unwrap().json["inputs"]["srcs"] = json!(names);
    assert!(matches!(
        stage(&shell),
        Err(BuildError::Cache(mise_pkg_store::Error::Limit))
    ));
    assert!(cache.requests.borrow().is_empty());
}
