use super::*;
use jdix_nix_build::{Installable, dev_shell_inputs};
use jdix_nix_eval::verified::installable_closure;
use jdix_store::source::{LargeSource, nar_hash};
#[allow(unused_imports)]
use std::os::unix::fs::PermissionsExt as _;

#[test]
fn selects_and_stages_a_shell_with_a_local_source() {
    let (_, cache, path, nar) = local_app(b"not executable shell code");
    let snapshot = LargeSource::verify(&nar, &nar_hash(&nar)).unwrap();
    let system = format!("{}-{}", std::env::consts::ARCH, super::OS);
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
        Err(BuildError::Cache(jdix_store::Error::Limit))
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
        Err(BuildError::Cache(jdix_store::Error::Limit))
    ));
    assert!(cache.requests.borrow().is_empty());
}

fn plan_shell(
    dirs: &Dirs,
    cache: &FakeCache,
    shell: &FlakeClosure,
) -> Result<ClosurePlan, BuildError> {
    ClosurePlan::for_dev_shell(
        shell,
        &cache.client(),
        dirs.build_dirs(),
        ClosureOptions::new(),
        |key| cache.fetch(key),
    )
}

#[test]
fn a_shell_plan_never_builds_without_a_sandbox() {
    let mut cache = FakeCache::new();
    populate(
        &mut cache,
        b"not executed",
        &[BUSYBOX, BUILDER, STDENV, src()],
    );
    let dirs = Dirs::new();
    let plan = plan_shell(&dirs, &cache, &closure()).unwrap();
    let Err(error) = plan.without_sandbox() else {
        panic!("a shell plan built its inputs without a sandbox");
    };
    let error = error.to_string();
    let expected = match cfg!(target_os = "linux") {
        true => "a development shell's inputs always build in the sandbox",
        false => "only on Linux",
    };
    assert!(error.contains(expected), "{error}");
}

#[test]
fn a_shell_plan_builds_only_uncached_inputs_and_never_the_shell() {
    let mut cache = FakeCache::new();
    populate(
        &mut cache,
        b"not executed",
        &[BUSYBOX, BUILDER, STDENV, src()],
    );
    let dirs = Dirs::new();
    let plan = plan_shell(&dirs, &cache, &closure()).unwrap();
    assert_eq!(plan.builds(), [TOOL_DRV]);
    assert!(plan.fetches().is_empty());
    assert_eq!((plan.output(), plan.store_path()), ("", ""));
    let cached: BTreeMap<_, _> = plan
        .cached()
        .iter()
        .map(|c| (c.drv.as_str(), c.store_path.as_str()))
        .collect();
    assert_eq!(
        cached,
        BTreeMap::from([
            (BUSYBOX_DRV, BUSYBOX),
            (STDENV_DRV, STDENV),
            (SRC_DRV, src())
        ])
    );
    // Neither the shell's own output nor a cached input's build inputs.
    assert!(!cache.requested(OUT));
    assert!(!cache.requested(BOOT));
    // A shell plan has no package output to relocate or capture.
    let relocated = plan.execute_trusted(
        &mut BuildCache::default(),
        no_upstream,
        &dirs.prefix,
        &dirs.prefix,
    );
    assert!(matches!(relocated, Err(BuildError::Invalid(_))));
    let captured = plan.execute_source_trusted(&mut BuildCache::default(), no_upstream);
    assert!(matches!(captured, Err(BuildError::Invalid(_))));
    assert_eq!(dirs.builds.read_dir().unwrap().count(), 0);

    // Several uncached inputs are independent roots of one graph.
    let mut cache = FakeCache::new();
    populate(&mut cache, b"not executed", &[BUSYBOX, BUILDER]);
    let dirs = Dirs::new();
    let plan = plan_shell(&dirs, &cache, &closure()).unwrap();
    assert_eq!(plan.fetches(), [SRC_DRV]);
    assert_eq!(
        store_paths(plan.builds().iter().map(String::as_str)),
        store_paths([STDENV_DRV, TOOL_DRV])
    );
    assert!(!cache.requested(OUT));
}

#[test]
fn a_cached_shell_realizes_what_staging_installs_without_a_sandbox() {
    let mut cache = FakeCache::new();
    populate(
        &mut cache,
        b"not executed",
        &[BUSYBOX, TOOL, STDENV, BUILDER, src()],
    );
    let dirs = Dirs::new();
    let plan = plan_shell(&dirs, &cache, &closure()).unwrap();
    assert!(plan.builds().is_empty() && plan.fetches().is_empty());
    let inputs = plan
        .execute_dev_shell_trusted(&mut BuildCache::default(), no_upstream)
        .unwrap();
    assert_eq!(
        store_paths(inputs.objects.iter().map(|o| o.store_path.as_str())),
        store_paths([BUSYBOX, TOOL, STDENV, BUILDER, src()])
    );
    assert!(inputs.built.is_empty() && inputs.fetched.is_empty());
    assert_eq!(inputs.cached.len(), 4);
    assert!(!cache.requested(OUT));
    assert!(!cache.requested(BOOT));

    // A package plan is not a shell plan.
    let other = Dirs::new();
    let package = other.plan(&cache).unwrap();
    assert!(matches!(
        package.execute_dev_shell_trusted(&mut BuildCache::default(), no_upstream),
        Err(BuildError::Invalid(_))
    ));
}

#[test]
fn a_shell_plan_rejects_what_it_cannot_build_before_anything_runs() {
    let dirs = Dirs::new();
    // Missing inputs with their sources cached are built, but the stdenv
    // shell the builds and the command need must come from the cache.
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUILDER, BOOT, src()]);
    let error = plan_shell(&dirs, &cache, &closure()).err().unwrap();
    assert!(
        matches!(&error, BuildError::Unsupported(m) if m.contains("/bin/sh") && m.contains(BUSYBOX)),
        "{error}"
    );
    // A missing source of a local build names the build.
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUSYBOX, STDENV, src()]);
    let error = plan_shell(&dirs, &cache, &closure()).err().unwrap();
    assert!(
        matches!(&error, BuildError::Unsupported(m) if m.contains(BUILDER) && m.contains("binary cache")),
        "{error}"
    );
    // A configuration the shell command would refuse fails before any
    // request, so nothing is built for a shell that can never run.
    let cache = FakeCache::new();
    for (key, value, expected) in [
        ("BASH_ENV", "/tmp/rc", "shell startup variable BASH_ENV"),
        (
            "BASH_FUNC_x%%",
            "() { :; }",
            "shell startup variable BASH_FUNC_x%%",
        ),
        // macOS development commands stage no attribute files at all.
        (
            "passAsFile",
            "shellHook",
            if cfg!(target_os = "macos") {
                "passAsFile"
            } else {
                "passAsFile for shellHook"
            },
        ),
    ] {
        let mut shell = closure();
        let env = &mut shell.derivations.get_mut(ROOT_DRV).unwrap().json["env"];
        env[key] = json!(value);
        env["shellHook"] = json!("echo hook");
        let error = plan_shell(&dirs, &cache, &shell).err().unwrap();
        assert!(
            matches!(&error, BuildError::Unsupported(m) if m == expected),
            "{error}"
        );
    }
    // So does a stdenv that only reaches the shell through another input.
    let mut shell = closure();
    let stdenv = shell.derivations.get_mut(ROOT_DRV).unwrap().json["inputs"]["drvs"]
        .as_object_mut()
        .unwrap()
        .remove(base(STDENV_DRV))
        .unwrap();
    shell.derivations.get_mut(TOOL_DRV).unwrap().json["inputs"]["drvs"][base(STDENV_DRV)] = stdenv;
    let error = plan_shell(&dirs, &cache, &shell).err().unwrap();
    assert!(
        matches!(&error, BuildError::Invalid(m) if m == "stdenv is not a direct input"),
        "{error}"
    );
    // So does a stdenv shell path that leaves its store object or holds NUL.
    for suffix in ["/../../x", "\0x"] {
        let mut shell = closure();
        let stdenv = &mut shell.derivations.get_mut(STDENV_DRV).unwrap().json;
        let path = format!("{}{suffix}", stdenv["env"]["shell"].as_str().unwrap());
        stdenv["env"]["shell"] = json!(path);
        let error = plan_shell(&dirs, &cache, &shell).err().unwrap();
        assert!(
            matches!(&error, BuildError::Invalid(m) if m.starts_with("unsupported sandbox path source")),
            "{error}"
        );
    }
    // So do a builder the graph does not declare and a NUL in a value.
    let mut shell = closure();
    let root = &mut shell.derivations.get_mut(ROOT_DRV).unwrap().json;
    root["builder"] = json!("/nix/store/00000000000000000000000000000000-other/bin/sh");
    root["env"]["builder"] = root["builder"].clone();
    let error = plan_shell(&dirs, &cache, &shell).err().unwrap();
    assert!(
        matches!(&error, BuildError::Invalid(m) if m.starts_with("builder outside the closure")),
        "{error}"
    );
    let mut shell = closure();
    shell.derivations.get_mut(ROOT_DRV).unwrap().json["env"]["note"] = json!("a\0b");
    let error = plan_shell(&dirs, &cache, &shell).err().unwrap();
    assert!(
        matches!(&error, BuildError::Invalid(m) if m == "NUL in argument or environment"),
        "{error}"
    );
    // Dynamic outputs fail before any request.
    let mut shell = closure();
    shell.derivations.get_mut(ROOT_DRV).unwrap().json["inputs"]["drvs"][base(TOOL_DRV)]["dynamicOutputs"] =
        json!({"out":{}});
    let error = plan_shell(&dirs, &cache, &shell).err().unwrap();
    assert!(
        matches!(&error, BuildError::Unsupported(m) if m.contains("dynamic outputs")),
        "{error}"
    );
    assert!(cache.requests.borrow().is_empty());
    assert_eq!(dirs.builds.read_dir().unwrap().count(), 0);
}

#[test]
fn a_recorded_shell_is_restored_for_other_sources_on_request() {
    let (root, _) = super::replay::package("root\n");
    let (edited, _) = super::replay::package("edited\n");
    assert_ne!(root.nar_hash(), edited.nar_hash());
    let shell = closure();
    let mut cache = FakeCache::new();
    populate(
        &mut cache,
        b"not executed",
        &[BUSYBOX, TOOL, STDENV, BUILDER],
    );
    let client = cache.client();
    let dirs = Dirs::new();
    let options = PlanOptions::new();
    let planned = root
        .plan_dev_shell_recorded(&shell, &client, dirs.build_dirs(), options, |key| {
            cache.fetch(key)
        })
        .unwrap();
    let upstream = Upstream::new(SRC_URL, SRC_TEXT);
    let (_, receipt) = planned
        .realize_dev_shell_trusted_with_downloads(&shell, |url| upstream.get(url))
        .unwrap();
    let restore = |shell: &FlakeClosure, options| {
        receipt.restore_dev_shell(&edited, shell, &client, dirs.build_dirs(), options)
    };
    let mismatch = |result: Result<_, BuildError>| {
        let error = result
            .map(|_: jdix_nix_build::DevShellPlan| ())
            .unwrap_err();
        assert!(
            matches!(&error, BuildError::Invalid(m) if m == "local receipt selection mismatch"),
            "{error}"
        );
    };
    mismatch(restore(&shell, options));
    let options = options.with_other_sources();
    restore(&shell, options).unwrap();
    // Another selection is refused as before.
    let mut other = shell.clone();
    other.attribute.push_str(".other");
    mismatch(restore(&other, options));
    let mut other = shell.clone();
    other.drv_path = TOOL_DRV.into();
    mismatch(restore(&other, options));
    // So is a receipt with an answer of the cache that the plan doesn't ask for.
    let path = dirs.store.parent().unwrap().join("receipt");
    receipt.publish(&path).unwrap();
    let mut more: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    more["inputs"]["narinfos"][format!("{}.narinfo", "0".repeat(32))] = Value::Null;
    fs::remove_file(&path).unwrap();
    let error = super::earlier::open_receipt(&dirs, &more)
        .restore_dev_shell(&edited, &shell, &client, dirs.build_dirs(), options)
        .map(|_| ())
        .unwrap_err();
    assert!(
        matches!(&error, BuildError::Invalid(m) if m == "changed local receipt inputs"),
        "{error}"
    );
    // And a changed file.
    let output = (dirs.builds.read_dir().unwrap())
        .map(|entry| entry.unwrap().path().join(base(src())))
        .find(|path| path.is_file())
        .unwrap();
    fs::set_permissions(&output, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&output, "tampered").unwrap();
    assert!(restore(&shell, options).is_err());
}

#[test]
fn a_recorded_shell_fetches_an_uncached_input_then_restores_offline() {
    let (root, _) = super::replay::package("root\n");
    let shell = closure();
    let mut cache = FakeCache::new();
    populate(
        &mut cache,
        b"not executed",
        &[BUSYBOX, TOOL, STDENV, BUILDER],
    );
    let client = cache.client();
    let dirs = Dirs::new();
    let planned = root
        .plan_dev_shell_recorded(
            &shell,
            &client,
            dirs.build_dirs(),
            PlanOptions::new(),
            |key| cache.fetch(key),
        )
        .unwrap();
    assert_eq!(planned.plan().fetches(), [SRC_DRV]);
    assert!(planned.plan().builds().is_empty());
    let upstream = Upstream::new(SRC_URL, SRC_TEXT);
    let (_, receipt) = planned
        .realize_dev_shell_trusted_with_downloads(&shell, |url| upstream.get(url))
        .unwrap();
    assert_eq!(upstream.requested(), [SRC_URL]);

    // Persist the receipt, then restore it with no transport at all.
    let path = dirs.store.parent().unwrap().join("receipt");
    let pin = receipt.publish(&path).unwrap();
    let receipt = jdix_nix_build::LocalBuildReceipt::open(&path, pin).unwrap();
    let restore = |shell: &FlakeClosure| {
        receipt.restore_dev_shell(&root, shell, &client, dirs.build_dirs(), PlanOptions::new())
    };
    restore(&shell).unwrap();
    // Without one of the originals, or what the receipt says of it, the error says so.
    // Neither is a failed check.
    let restore_from = |receipt: &jdix_nix_build::LocalBuildReceipt| {
        let options = PlanOptions::new();
        jdix_core::checks::watch(|| {
            let dirs = dirs.build_dirs();
            receipt.restore_dev_shell(&root, &shell, &client, dirs, options)
        })
    };
    let (place, aside) = (dirs.store.join(base(TOOL)), dirs.store.join("aside"));
    // macOS 15 moves a directory only if it is writable.
    let mode = |path, mode| fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    let sealed = fs::metadata(&place).unwrap().permissions().mode();
    mode(&place, 0o755);
    fs::rename(&place, &aside).unwrap();
    let (gone, refused) = restore_from(&receipt);
    match gone.err() {
        Some(BuildError::Cache(jdix_store::Error::Store { path, source })) => {
            assert_eq!(path, TOOL);
            assert_missing(&source, ".nar");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(refused, None);
    // A damaged one is there.
    fs::write(&place, "damaged").unwrap();
    let (damaged, refused) = restore_from(&receipt);
    let damaged = damaged.err().unwrap();
    assert!(!damaged.to_string().contains("missing"), "{damaged}");
    assert!(refused.unwrap().starts_with(TOOL));
    fs::remove_file(&place).unwrap();
    fs::rename(&aside, &place).unwrap();
    mode(&place, sealed);
    let mut less: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let narinfos = less["inputs"]["narinfos"].as_object_mut().unwrap();
    narinfos.remove(&narinfo_key(TOOL)).unwrap();
    let less = serde_json::to_vec(&less).unwrap();
    let less_path = dirs.store.parent().unwrap().join("less");
    fs::write(&less_path, &less).unwrap();
    let pin = Sha256::digest(&less).into();
    let less = jdix_nix_build::LocalBuildReceipt::open(&less_path, pin).unwrap();
    let (gone, refused) = restore_from(&less);
    match gone.err() {
        Some(BuildError::Fetch { url, source }) => {
            assert_eq!(url, narinfo_key(TOOL));
            assert_missing(&source, &url);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(refused, None);
    restore(&shell).unwrap();
    // A shell receipt is bound to its derivation and is not a package.
    let mut changed = closure();
    changed.attribute.push_str(".other");
    assert!(restore(&changed).is_err());
    assert!(
        receipt
            .restore_package(
                &root,
                &shell,
                "out",
                &client,
                dirs.build_dirs(),
                PlanOptions::new(),
            )
            .is_err()
    );
    // A damaged download fails closed instead of fetching again.
    let fetched = dirs
        .builds
        .read_dir()
        .unwrap()
        .map(|d| d.unwrap().path().join(base(src())))
        .find(|p| p.is_file())
        .unwrap();
    fs::set_permissions(&fetched, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&fetched, b"changed").unwrap();
    assert!(restore(&shell).is_err());
    assert_eq!(upstream.requested(), [SRC_URL]);
}

#[test]
fn a_structured_shell_plans_and_restores_offline_on_linux_and_refuses_on_macos() {
    let (root, _) = super::replay::package("root\n");
    let mut shell = closure();
    let drv = &mut shell.derivations.get_mut(ROOT_DRV).unwrap().json;
    let mut attrs = drv["env"].take();
    attrs.as_object_mut().unwrap().remove("out");
    attrs["outputs"] = json!(["out"]);
    attrs["arr"] = json!(["one", "two"]);
    attrs["env"] = json!({"FROM_STRUCTURED": "1"});
    drv["env"] = json!({"out": OUT});
    drv["structuredAttrs"] = attrs;

    let mut cache = FakeCache::new();
    populate(
        &mut cache,
        b"not executed",
        &[BUSYBOX, TOOL, STDENV, BUILDER],
    );
    let client = cache.client();
    let dirs = Dirs::new();
    let planned = root.plan_dev_shell_recorded(
        &shell,
        &client,
        dirs.build_dirs(),
        PlanOptions::new(),
        |key| cache.fetch(key),
    );
    if cfg!(target_os = "macos") {
        let Err(error) = planned else {
            panic!("macOS relocated dev shells must keep refusing structured attributes");
        };
        assert!(
            matches!(&error, BuildError::Unsupported(msg) if msg.contains("structured attributes")),
            "{error}"
        );
        assert!(cache.requests.borrow().is_empty());
        return;
    }

    let planned = planned.unwrap();
    let upstream = Upstream::new(SRC_URL, SRC_TEXT);
    let (plan, receipt) = planned
        .realize_dev_shell_trusted_with_downloads(&shell, |url| upstream.get(url))
        .unwrap();
    assert_eq!(plan.shell_hook(), None);
    let path = dirs.store.parent().unwrap().join("structured-receipt");
    let pin = receipt.publish(&path).unwrap();
    let receipt = jdix_nix_build::LocalBuildReceipt::open(&path, pin).unwrap();
    receipt
        .restore_dev_shell(
            &root,
            &shell,
            &client,
            dirs.build_dirs(),
            PlanOptions::new(),
        )
        .unwrap();

    // Injecting a startup variable into structuredAttrs or env.* still refuses restore.
    let mut bad = shell.clone();
    bad.derivations.get_mut(ROOT_DRV).unwrap().json["structuredAttrs"]["env"]["PROMPT_COMMAND"] =
        json!("evil");
    assert!(matches!(
        receipt.restore_dev_shell(&root, &bad, &client, dirs.build_dirs(), PlanOptions::new()),
        Err(BuildError::Unsupported(_))
    ));
}

#[test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"
)]
fn a_shell_builds_an_uncached_input_in_the_sandbox_and_replays_it() {
    let shell_bytes = super::build_shell();
    let mut cache = FakeCache::new();
    populate(&mut cache, &shell_bytes, &[BUSYBOX, BUILDER, STDENV, src()]);
    let shell = closure();
    let dirs = Dirs::new();
    let plan = plan_shell(&dirs, &cache, &shell).unwrap();
    let inputs = plan
        .execute_dev_shell_trusted(&mut BuildCache::default(), no_upstream)
        .unwrap();
    let built: Vec<_> = inputs
        .built
        .iter()
        .map(|b| (b.drv.as_str(), b.store_path.as_str()))
        .collect();
    assert_eq!(built, [(TOOL_DRV, TOOL)]);
    assert_eq!(
        store_paths(inputs.objects.iter().map(|o| o.store_path.as_str())),
        store_paths([BUSYBOX, TOOL, STDENV, BUILDER, src()])
    );
    let tool = inputs
        .objects
        .iter()
        .find(|o| o.store_path == TOOL)
        .unwrap();
    assert!(tool.path.starts_with(&dirs.builds));
    assert_eq!(tool.references, [BUSYBOX.to_owned()].into());
    let script = fs::read_to_string(tool.path.join("bin/tool")).unwrap();
    assert!(script.contains("tool says"), "{script}");

    // Recorded: build once, then restore offline from the same trees.
    let (root, _) = super::replay::package("root\n");
    let dirs = Dirs::new();
    let client = cache.client();
    let planned = root
        .plan_dev_shell_recorded(
            &shell,
            &client,
            dirs.build_dirs(),
            PlanOptions::new(),
            |key| cache.fetch(key),
        )
        .unwrap();
    assert_eq!(planned.plan().builds(), [TOOL_DRV]);
    let (_, receipt) = planned
        .realize_dev_shell_trusted_with_downloads(&shell, no_upstream)
        .unwrap();
    let restore = || {
        receipt.restore_dev_shell(
            &root,
            &shell,
            &client,
            dirs.build_dirs(),
            PlanOptions::new(),
        )
    };
    restore().unwrap();
    let local = dirs
        .builds
        .read_dir()
        .unwrap()
        .map(|d| d.unwrap().path().join(base(TOOL)).join("bin/tool"))
        .find(|p| p.is_file())
        .unwrap();
    fs::set_permissions(&local, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(&local, b"changed").unwrap();
    assert!(matches!(restore(), Err(BuildError::Output(_))));
}

/// The text was the only way to know this error before it had a type.
fn assert_missing(error: &std::io::Error, suffix: &str) {
    let missing = jdix_nix_build::MissingOfflineInput::of(error)
        .unwrap_or_else(|| panic!("another error: {error:?}"));
    assert!(missing.key.ends_with(suffix), "{missing}");
    assert_eq!(
        error.to_string(),
        format!("missing offline input {}", missing.key)
    );
    assert_eq!(error.kind(), std::io::ErrorKind::Other);
}
