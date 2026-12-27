use super::{Dirs, FakeCache, Node, no_upstream};
use jdix_nix_build::{
    BuildCache, DerivationImports, EvaluationStep, FetchedSources, FlakeClosure, ImportedOutput,
    Installable, LocalFlake, PlanOptions,
};
use std::{fs, io};

const DEFAULT: Installable<'static> = Installable::Package("");

/// A flake whose default package's name comes from reading `generated`,
/// which no builder in this test can produce: only the cache has it.
fn substituted(read: &str) -> (LocalFlake, FetchedSources, String) {
    let system = format!("{}-linux", std::env::consts::ARCH);
    let flake = r#"{
      outputs = { self }: let
        system = "SYSTEM";
        generated = derivation { name = "generated"; inherit system; builder = "/never"; };
        package = name: derivation { inherit name system; builder = "/never"; };
      in {
        packages.SYSTEM.default = package (READ);
        packages.SYSTEM.expected = package "answer";
      };
    }"#
    .replace("SYSTEM", &system)
    .replace("READ", read);
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("flake.nix"), flake).unwrap();
    let snapshot = LocalFlake::snapshot(root.path(), |_| true).unwrap();
    let sources = snapshot
        .fetch::<io::Empty>(|_| panic!("no inputs"))
        .unwrap();
    (snapshot, sources, system)
}

fn producer(root: &LocalFlake, sources: &FetchedSources, system: &str) -> FlakeClosure {
    let step = root.plan_evaluation(sources, system, DEFAULT, &[], &[]);
    let Ok(EvaluationStep::NeedsOutput { producer, .. }) = step else {
        panic!("expected an import")
    };
    producer
}

fn nix_disabled_error(producer: &FlakeClosure) -> String {
    format!(
        "cannot build '{}^out' during evaluation because the option \
         'allow-import-from-derivation' is disabled",
        producer.drv_path
    )
}

#[test]
fn reads_of_a_substituted_output_match_the_literal_and_replay_offline() {
    let file = |text: &str| Node::File(text.as_bytes().to_vec(), false);
    let cases = [
        // `import` of a generated expression that imports a sibling.
        (
            "import generated",
            Node::Dir(vec![
                ("default.nix", file("import ./name.nix")),
                ("name.nix", file(r#""answer""#)),
            ]),
        ),
        ("builtins.readFile generated", file("answer")),
        (
            r#"assert builtins.pathExists "${generated}/an";
               builtins.concatStringsSep "" (builtins.attrNames (builtins.readDir generated))"#,
            Node::Dir(vec![("an", file("")), ("swer", file(""))]),
        ),
        // Empty, `.` and `..` components are resolved before any symlink,
        // as in `"${src}/${subdir}/file"` with an empty `subdir`, or crane's
        // `cargoToml + "/../."`.
        (
            r#"let exists = path: builtins.pathExists "${generated}${path}"; in
               assert builtins.all exists
                 [ "/" "//" "//name" "/./name" "/sub/../name" "/sub//" "/link/../name" ];
               assert !(builtins.any exists
                 [ "//missing" "/name/" "/name/." "//name//x" "/link/../default.nix" ]);
               assert builtins.attrNames (builtins.readDir "${generated}//sub/") == [ "deep" ];
               assert builtins.readDir "${generated}/name/../." == builtins.readDir generated;
               assert import "${generated}/sub/deep/" == "deep";
               builtins.readFile "${generated}//name""#,
            Node::Dir(vec![
                ("link", Node::Link("sub/deep")),
                ("name", file("answer")),
                (
                    "sub",
                    Node::Dir(vec![(
                        "deep",
                        Node::Dir(vec![("default.nix", file(r#""deep""#))]),
                    )]),
                ),
            ]),
        ),
    ];
    for (read, output) in cases {
        let (root, sources, system) = substituted(read);
        let producer = producer(&root, &sources, &system);
        let mut cache = FakeCache::new();
        cache.add(&producer.outputs()["out"], output, &[]);
        let expected = root.closure(&sources, &system, "expected").unwrap();
        let dirs = Dirs::new();
        let client = cache.client();
        let directories = (dirs.store.as_path(), dirs.builds.as_path());

        // Disabled, as `allow-import-from-derivation = false`: Nix's error.
        let error = root
            .resolve_with_derivation_imports(
                &sources,
                &system,
                DEFAULT,
                &mut DerivationImports::disabled(),
            )
            .unwrap_err();
        assert!(
            error.to_string().contains(&nix_disabled_error(&producer)),
            "{error}"
        );
        assert!(cache.requests.borrow().is_empty());

        let mut imports =
            DerivationImports::realize(&client, directories, |key| cache.fetch(key), no_upstream);
        let resolved = root
            .resolve_with_derivation_imports(&sources, &system, DEFAULT, &mut imports)
            .unwrap();
        // The read output changes no derivation: the graph is exactly the
        // one written with the literal it produced.
        assert_eq!(resolved.closure.drv_path, expected.drv_path);
        assert_eq!(resolved.closure.to_json(), expected.to_json());
        assert!(
            !resolved
                .closure
                .derivations
                .contains_key(&producer.drv_path)
        );
        let receipts = imports.into_receipts();
        assert_eq!(receipts.len(), 1);
        let receipt = &receipts[0];
        assert_eq!(
            (receipt.drv_path(), receipt.output(), receipt.store_path()),
            (
                producer.drv_path.as_str(),
                "out",
                producer.outputs()["out"].as_str()
            )
        );
        assert!(receipt.built().is_empty() && receipt.fetched().is_empty());

        // Offline: the receipt alone supplies the output. No cache request.
        let requests = cache.requests.borrow().len();
        let mut replay = DerivationImports::replay(&client, directories, &receipts);
        let replayed = root
            .resolve_with_derivation_imports(&sources, &system, DEFAULT, &mut replay)
            .unwrap();
        assert_eq!(replayed.closure.to_json(), expected.to_json());
        assert_eq!(cache.requests.borrow().len(), requests);
        let error = root
            .resolve_with_derivation_imports(
                &sources,
                &system,
                DEFAULT,
                &mut DerivationImports::replay(&client, directories, &[]),
            )
            .unwrap_err();
        assert!(
            error.to_string().contains("no receipt for import"),
            "{error}"
        );

        // A selection that reads nothing realizes nothing.
        let mut unused = DerivationImports::realize(
            &client,
            directories,
            |_| -> io::Result<io::Empty> { panic!("nothing to realize") },
            no_upstream,
        );
        let plain = root
            .resolve_with_derivation_imports(
                &sources,
                &system,
                Installable::Package("expected"),
                &mut unused,
            )
            .unwrap();
        assert_eq!(plain.closure.drv_path, expected.drv_path);
        assert!(unused.receipts().is_empty());
    }
}

#[test]
fn references_mentioned_by_a_read_file_become_inputs_and_survive_replay() {
    const DEP: &str = "/nix/store/4ziy7flad8ykpi4gdf84ariarl9lp4hq-dep";
    const OTHER: &str = "/nix/store/jbpa71ri5bvh07kf2321lry9xcn6kq3w-other";
    const UNRELATED: &str = "/nix/store/00000000000000000000000000000000-unrelated";
    let system = format!("{}-linux", std::env::consts::ARCH);
    let flake = r#"{
      outputs = { self }: let
        system = "SYSTEM";
        boot = derivation { name = "boot"; inherit system; builder = "/never"; };
        shell = "${boot}/bin/sh";
        stdenv = derivation { name = "stdenv"; inherit system shell; builder = shell; };
        generated = derivation { name = "generated"; inherit system; builder = "/never"; };
      in {
        packages.SYSTEM.default = derivation {
          name = "user";
          inherit system stdenv;
          builder = shell;
          text = builtins.readFile "${generated}/f";
        };
      };
    }"#
    .replace("SYSTEM", &system);
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("flake.nix"), flake).unwrap();
    let snapshot = LocalFlake::snapshot(root.path(), |_| true).unwrap();
    let sources = snapshot
        .fetch::<io::Empty>(|_| panic!("no inputs"))
        .unwrap();
    let producer = producer(&snapshot, &sources, &system);
    let out = producer.outputs()["out"].as_str();

    let file = |text: String| Node::File(text.into_bytes(), false);
    let mut cache = FakeCache::new();
    cache.add(DEP, file("dep".into()), &[]);
    cache.add(OTHER, file("other".into()), &[]);
    // The signed record lists `DEP`, `OTHER` and the output itself, but not
    // `UNRELATED`. Another file mentions `OTHER`, and none the output.
    cache.add(
        out,
        Node::Dir(vec![
            ("f", file(format!("{DEP}/bin {UNRELATED}\n"))),
            ("g", file(OTHER.into())),
        ]),
        &[DEP, OTHER, out],
    );
    let dirs = Dirs::new();
    let client = cache.client();
    let directories = (dirs.store.as_path(), dirs.builds.as_path());
    let mut imports =
        DerivationImports::realize(&client, directories, |key| cache.fetch(key), no_upstream);
    let closure = snapshot
        .resolve_with_derivation_imports(&sources, &system, DEFAULT, &mut imports)
        .unwrap()
        .closure;
    let inputs = &closure.derivations[&closure.drv_path].json["inputs"];
    assert_eq!(
        inputs["srcs"],
        serde_json::json!([&DEP["/nix/store/".len()..]])
    );
    assert_eq!(closure.sources, [DEP.to_owned()].into());
    assert!(!closure.derivations.contains_key(&producer.drv_path));

    // Offline, the receipt supplies the same references.
    let receipts = imports.into_receipts();
    let requests = cache.requests.borrow().len();
    let mut replay = DerivationImports::replay(&client, directories, &receipts);
    let replayed = snapshot
        .resolve_with_derivation_imports(&sources, &system, DEFAULT, &mut replay)
        .unwrap()
        .closure;
    assert_eq!(replayed, closure);
    let source = receipts[0]
        .replay_source(
            &snapshot,
            &producer,
            &client,
            dirs.build_dirs(),
            PlanOptions::new(),
        )
        .unwrap();
    assert_eq!(
        source.references(),
        Some(&[DEP, OTHER, out].map(str::to_owned).into())
    );
    assert_eq!(cache.requests.borrow().len(), requests);

    // A build of the package gets the reference as an input.
    let env = &closure.derivations[&closure.drv_path].json["env"];
    let boot = env["builder"]
        .as_str()
        .unwrap()
        .strip_suffix("/bin/sh")
        .unwrap();
    let bin = Node::Dir(vec![("sh", Node::File(b"exit 1".to_vec(), true))]);
    cache.add(boot, Node::Dir(vec![("bin", bin)]), &[]);
    cache.add(
        env["stdenv"].as_str().unwrap(),
        file(String::new()),
        &[boot],
    );
    let plan = snapshot
        .plan(
            &closure,
            closure.output_name.as_deref(),
            &client,
            dirs.build_dirs(),
            PlanOptions::new(),
            |key| cache.fetch(key),
        )
        .unwrap();
    assert_eq!(plan.builds(), [closure.drv_path.as_str()]);
    let objects: Vec<_> = plan.objects().map(|o| o.store_path.as_str()).collect();
    assert!(objects.contains(&DEP));
    assert!(!objects.contains(&OTHER) && !objects.contains(&out));
}

#[test]
fn an_unverified_output_stops_evaluation() {
    let (root, sources, system) = substituted("import generated");
    let producer = producer(&root, &sources, &system);
    let mut cache = FakeCache::new();
    cache.add(
        &producer.outputs()["out"],
        Node::File(br#""answer""#.to_vec(), false),
        &[],
    );
    // The cache signs with a key the client does not trust.
    let client = {
        use base64::prelude::*;
        let key = ed25519_dalek::SigningKey::from_bytes(&[9; 32]);
        let public = BASE64_STANDARD.encode(key.verifying_key().as_bytes());
        jdix_store::Client::new(&format!("test:{public}")).unwrap()
    };
    let dirs = Dirs::new();
    let mut imports = DerivationImports::realize(
        &client,
        (&dirs.store, &dirs.builds),
        |key| cache.fetch(key),
        no_upstream,
    );
    let error = root
        .resolve_with_derivation_imports(&sources, &system, DEFAULT, &mut imports)
        .unwrap_err();
    // Fails closed: no fallback to a local build of the output.
    assert!(
        error.to_string().contains("no valid trusted signature"),
        "{error}"
    );
    assert!(imports.receipts().is_empty());
    assert!(
        !dirs
            .store
            .join(&producer.outputs()["out"]["/nix/store/".len()..])
            .exists()
    );
}

#[test]
#[ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn evaluate_build_and_import_a_generated_expression_offline() {
    check(
        r#"
            ${boot}/bin/mkdir -p "$out"
            echo 'import ./name.nix' > "$out/default.nix"
            echo '"answer"' > "$out/name.nix"
    "#,
    );
    check(r#"echo '"answer"' > "$out""#);
    // Like a patched nixpkgs: store paths without string context are text
    // to Nix when their hashes name no input, however long their names.
    // nixpkgs' wrapper tests mention one with 5000 bytes.
    check(
        r#"
            ${boot}/bin/mkdir -p "$out"
            echo 'import ./name.nix' > "$out/default.nix"
            echo '"answer"' > "$out/name.nix"
            o=o; for i in 1 2 3 4 5 6 7 8 9 10 11 12; do o=$o$o; done
            z=00000000000000000000000000000000
            echo "PATH=/nix/store/$z-l$o$o:/bin" > "$out/wrapper.env"
            echo "see /nix/store/zhl06xkpkjr8mwnzkgh5xlz0hjxcrwg6-hello-2.12.1" > "$out/README.md"
    "#,
    );
}

fn check(generator: &str) {
    let shell = fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap();
    let system = format!("{}-linux", std::env::consts::ARCH);
    let flake = r#"{
      outputs = { self }: let
        system = "SYSTEM";
        boot = derivation { name = "boot"; inherit system; builder = "/never"; };
        shell = "${boot}/bin/sh";
        stdenv = derivation { name = "stdenv"; inherit system shell; builder = shell; };
        generated = derivation {
          name = "generator";
          inherit system stdenv;
          builder = shell;
          args = [ "-ec" ''
            GENERATE
          '' ];
        };
        package = name: derivation { inherit name system stdenv; builder = shell; };
      in {
        packages.SYSTEM.default = package (import generated);
        packages.SYSTEM.expected = package "answer";
      };
    }"#
    .replace("SYSTEM", &system)
    .replace("GENERATE", generator);
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("flake.nix"), flake).unwrap();
    let snapshot = LocalFlake::snapshot(root.path(), |_| true).unwrap();
    root.close().unwrap();
    let sources = snapshot
        .fetch::<io::Empty>(|_| panic!("no inputs"))
        .unwrap();
    let plan = |imports: &[ImportedOutput<'_>]| {
        snapshot
            .plan_evaluation(&sources, &system, Installable::Package(""), &[], imports)
            .unwrap()
    };
    let EvaluationStep::NeedsOutput { producer, .. } = plan(&[]) else {
        panic!()
    };
    let env = &producer.derivations[&producer.drv_path].json["env"];
    let boot = env["builder"]
        .as_str()
        .unwrap()
        .strip_suffix("/bin/sh")
        .unwrap();
    let mut cache = FakeCache::new();
    let bin = Node::Dir(vec![
        ("mkdir", Node::Link("sh")),
        ("sh", Node::File(shell, true)),
    ]);
    cache.add(boot, Node::Dir(vec![("bin", bin)]), &[]);
    cache.add(
        env["stdenv"].as_str().unwrap(),
        Node::Dir(vec![("setup", Node::File(b"exit 1".to_vec(), false))]),
        &[boot],
    );
    let dirs = Dirs::new();
    let build = snapshot
        .plan(
            &producer,
            producer.output_name.as_deref(),
            &cache.client(),
            dirs.build_dirs(),
            PlanOptions::new(),
            |key| cache.fetch(key),
        )
        .unwrap();
    assert_eq!(build.builds(), [producer.drv_path.as_str()]);
    assert!(build.fetches().is_empty());
    let result = build
        .execute_source_trusted(&mut BuildCache::default(), no_upstream)
        .unwrap();
    let source = result.index().unwrap();
    let output = ImportedOutput::from_trusted_output(&producer, build.store_path(), &source)
        .unwrap()
        .with_references(result.references().unwrap())
        .unwrap();
    let EvaluationStep::Resolved(actual) = plan(&[output]) else {
        panic!()
    };
    let expected = snapshot.closure(&sources, &system, "expected").unwrap();
    assert_eq!(actual.closure.drv_path, expected.drv_path);
    assert_eq!(actual.closure.to_json(), expected.to_json());
    assert!(matches!(plan(&[]), EvaluationStep::NeedsOutput { .. }));

    // The same through DerivationImports in fresh directories: the cache
    // misses the output, so the producer builds in the sandbox.
    let dirs = Dirs::new();
    let client = cache.client();
    let directories = (dirs.store.as_path(), dirs.builds.as_path());
    let mut imports =
        DerivationImports::realize(&client, directories, |key| cache.fetch(key), no_upstream);
    let resolved = snapshot
        .resolve_with_derivation_imports(&sources, &system, DEFAULT, &mut imports)
        .unwrap();
    assert_eq!(resolved.closure.to_json(), expected.to_json());
    let receipts = imports.into_receipts();
    let built: Vec<_> = receipts[0].built().iter().map(|b| b.drv.as_str()).collect();
    assert_eq!(built, [producer.drv_path.as_str()]);
    // Offline replay reverifies the built output without a builder or cache.
    let requests = cache.requests.borrow().len();
    let mut replay = DerivationImports::replay(&client, directories, &receipts);
    let replayed = snapshot
        .resolve_with_derivation_imports(&sources, &system, DEFAULT, &mut replay)
        .unwrap();
    assert_eq!(replayed.closure.to_json(), expected.to_json());
    assert_eq!(cache.requests.borrow().len(), requests);
}

#[test]
fn replay_picks_the_receipt_of_its_own_snapshot() {
    // Two snapshots read the same producer's output.
    let first = substituted("import generated");
    let second = substituted(r#"import generated + """#);
    let producer = producer(&first.0, &first.1, &first.2);
    assert_eq!(
        producer.drv_path,
        self::producer(&second.0, &second.1, &second.2).drv_path
    );
    let mut cache = FakeCache::new();
    cache.add(
        &producer.outputs()["out"],
        Node::File(br#""answer""#.to_vec(), false),
        &[],
    );
    let dirs = Dirs::new();
    let client = cache.client();
    let directories = (dirs.store.as_path(), dirs.builds.as_path());
    let mut imports =
        DerivationImports::realize(&client, directories, |key| cache.fetch(key), no_upstream);
    for (root, sources, system) in [&first, &second] {
        root.resolve_with_derivation_imports(sources, system, DEFAULT, &mut imports)
            .unwrap();
    }
    let receipts = imports.into_receipts();
    assert_eq!(receipts.len(), 2);
    for (root, sources, system) in [&first, &second] {
        let mut replay = DerivationImports::replay(&client, directories, &receipts);
        root.resolve_with_derivation_imports(sources, system, DEFAULT, &mut replay)
            .unwrap();
    }
}

#[test]
#[ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn two_producers_reuse_one_local_build_and_replay_offline() {
    let shell = fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap();
    let system = format!("{}-linux", std::env::consts::ARCH);
    // Neither the tool nor the generators are cached. Both generators
    // need the tool, so the second must reuse the first's build of it.
    let flake = r#"{
      outputs = { self }: let
        system = "SYSTEM";
        boot = derivation { name = "boot"; inherit system; builder = "/never"; };
        shell = "${boot}/bin/sh";
        stdenv = derivation { name = "stdenv"; inherit system shell; builder = shell; };
        tool = derivation {
          name = "tool"; inherit system stdenv; builder = shell;
          args = [ "-ec" ''echo '"ans"' > "$out"'' ];
        };
        generate = name: script: derivation {
          inherit name system stdenv tool; builder = shell; args = [ "-ec" script ];
        };
        first = generate "first" ''read -r x < "$tool"; echo "$x" > "$out"'';
        second = generate "second" ''read -r x < "$tool"; echo '"wer"' > "$out"'';
        package = name: derivation { inherit name system stdenv; builder = shell; };
      in {
        packages.SYSTEM.default = package (import first + import second);
        packages.SYSTEM.expected = package "answer";
      };
    }"#
    .replace("SYSTEM", &system);
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("flake.nix"), flake).unwrap();
    let snapshot = LocalFlake::snapshot(root.path(), |_| true).unwrap();
    let sources = snapshot
        .fetch::<io::Empty>(|_| panic!("no inputs"))
        .unwrap();
    let first = producer(&snapshot, &sources, &system);
    let env = &first.derivations[&first.drv_path].json["env"];
    let boot = env["builder"]
        .as_str()
        .unwrap()
        .strip_suffix("/bin/sh")
        .unwrap();
    let tool = env["tool"].as_str().unwrap().to_owned();
    let mut cache = FakeCache::new();
    let bin = Node::Dir(vec![("sh", Node::File(shell, true))]);
    cache.add(boot, Node::Dir(vec![("bin", bin)]), &[]);
    cache.add(
        env["stdenv"].as_str().unwrap(),
        Node::Dir(vec![("setup", Node::File(b"exit 1".to_vec(), false))]),
        &[boot],
    );
    let dirs = Dirs::new();
    let client = cache.client();
    let directories = (dirs.store.as_path(), dirs.builds.as_path());
    let mut imports =
        DerivationImports::realize(&client, directories, |key| cache.fetch(key), no_upstream);
    let resolved = snapshot
        .resolve_with_derivation_imports(&sources, &system, DEFAULT, &mut imports)
        .unwrap();
    let expected = snapshot.closure(&sources, &system, "expected").unwrap();
    assert_eq!(resolved.closure.to_json(), expected.to_json());
    let receipts = imports.into_receipts();
    // Each receipt lists the tool, which was built once and then reused.
    let built: Vec<Vec<_>> = receipts
        .iter()
        .map(|r| r.built().iter().map(|b| b.store_path.as_str()).collect())
        .collect();
    assert_eq!(built.len(), 2);
    assert!(
        built
            .iter()
            .all(|paths| paths.len() == 2 && paths[0] == tool)
    );
    let mut replay = DerivationImports::replay(&client, directories, &receipts);
    let replayed = snapshot
        .resolve_with_derivation_imports(&sources, &system, DEFAULT, &mut replay)
        .unwrap();
    assert_eq!(replayed.closure.to_json(), expected.to_json());
}

#[test]
fn replay_uses_the_first_receipt_that_still_verifies() {
    let (root, sources, system) = substituted("import generated");
    let producer = producer(&root, &sources, &system);
    let output = || Node::File(br#""answer""#.to_vec(), false);
    // The same output, recorded before and after a signing key rotation.
    let mut retired = FakeCache::new();
    retired.key = ed25519_dalek::SigningKey::from_bytes(&[9; 32]);
    retired.add(&producer.outputs()["out"], output(), &[]);
    let mut current = FakeCache::new();
    current.add(&producer.outputs()["out"], output(), &[]);
    let dirs = Dirs::new();
    let directories = (dirs.store.as_path(), dirs.builds.as_path());
    let mut receipts = Vec::new();
    for cache in [&retired, &current] {
        let client = cache.client();
        let mut imports =
            DerivationImports::realize(&client, directories, |key| cache.fetch(key), no_upstream);
        root.resolve_with_derivation_imports(&sources, &system, DEFAULT, &mut imports)
            .unwrap();
        receipts.extend(imports.into_receipts());
    }
    let client = current.client();
    let mut replay = DerivationImports::replay(&client, directories, &receipts);
    root.resolve_with_derivation_imports(&sources, &system, DEFAULT, &mut replay)
        .unwrap();
    // With only the retired receipt, replay fails closed.
    let mut replay = DerivationImports::replay(&client, directories, &receipts[..1]);
    let error = root
        .resolve_with_derivation_imports(&sources, &system, DEFAULT, &mut replay)
        .unwrap_err();
    assert!(error.to_string().contains("signature"), "{error}");
}

#[test]
fn a_build_cannot_choose_another_realization_of_an_import() {
    use super::{
        BOOT, BUILDER, BUSYBOX, SRC_TEXT, SRC_URL, STDENV, Upstream, base, node_nar_hash, populate,
        src,
    };
    use jdix_nix_build::{BuildError, ClosureOptions, ClosurePlan, dev_shell_inputs};
    use std::collections::BTreeMap;

    let system = format!("{}-linux", std::env::consts::ARCH);
    let flake = r#"{
      outputs = { self }: let
        system = "SYSTEM";
        boot = derivation { name = "boot"; inherit system; builder = "/never"; };
        shell = "${boot}/bin/sh";
        stdenv = derivation { name = "stdenv"; inherit system shell; builder = shell; };
        generated = derivation { name = "generated"; inherit system; builder = "/never"; };
      in {
        packages.SYSTEM.default = derivation {
          name = import generated;
          src = generated;
          inherit system stdenv;
          builder = shell;
        };
        devShells.SYSTEM.default = derivation {
          name = "nix-shell";
          src = generated;
          imported = import generated;
          inherit system stdenv;
          builder = shell;
        };
      };
    }"#
    .replace("SYSTEM", &system);
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("flake.nix"), flake).unwrap();
    let root = LocalFlake::snapshot(tmp.path(), |_| true).unwrap();
    let sources = root.fetch::<io::Empty>(|_| panic!("no inputs")).unwrap();
    let producer = producer(&root, &sources, &system);
    let generated_out = producer.outputs()["out"].clone();
    let evaluated_node = || Node::File(br#""answer""#.to_vec(), false);
    let evaluated_hash = node_nar_hash(&evaluated_node());

    let mut cache = FakeCache::new();
    cache.add(&generated_out, evaluated_node(), &[]);
    let eval_dirs = Dirs::new();
    let client = cache.client();
    let eval_tuple = (eval_dirs.store.as_path(), eval_dirs.builds.as_path());

    let mut imports =
        DerivationImports::realize(&client, eval_tuple, |key| cache.fetch(key), no_upstream);
    let resolved = root
        .resolve_with_derivation_imports(&sources, &system, DEFAULT, &mut imports)
        .unwrap();
    assert!(
        resolved
            .closure
            .derivations
            .contains_key(&producer.drv_path)
    );
    assert_eq!(
        resolved.closure.imported_outputs,
        BTreeMap::from([(generated_out.clone(), evaluated_hash.clone())])
    );
    let receipts = imports.into_receipts();
    let mut replay = DerivationImports::replay(&client, eval_tuple, &receipts);
    let replayed = root
        .resolve_with_derivation_imports(&sources, &system, DEFAULT, &mut replay)
        .unwrap();
    assert_eq!(replayed.closure, resolved.closure);

    let mut shell_imports =
        DerivationImports::realize(&client, eval_tuple, |key| cache.fetch(key), no_upstream);
    let shell_resolved = root
        .resolve_with_derivation_imports(
            &sources,
            &system,
            Installable::DevShell(None),
            &mut shell_imports,
        )
        .unwrap();
    drop(shell_imports);
    assert_eq!(
        shell_resolved.closure.imported_outputs,
        BTreeMap::from([(generated_out.clone(), evaluated_hash.clone())])
    );

    let env = &resolved.closure.derivations[&resolved.closure.drv_path].json["env"];
    let boot = env["builder"]
        .as_str()
        .unwrap()
        .strip_suffix("/bin/sh")
        .unwrap()
        .to_owned();
    let stdenv = env["stdenv"].as_str().unwrap().to_owned();
    let consumer_out = resolved.closure.outputs()["out"].clone();
    let add_env = |target: &mut FakeCache| {
        target.add(
            &boot,
            Node::Dir(vec![(
                "bin",
                Node::Dir(vec![("sh", Node::File(b"sh".to_vec(), true))]),
            )]),
            &[],
        );
        target.add(
            &stdenv,
            Node::Dir(vec![("setup", Node::File(b"".to_vec(), false))]),
            &[&boot],
        );
    };
    add_env(&mut cache);

    // Matching NAR bytes in the cache let a local build plan, a dev shell and
    // a cached substitution reuse the imported output.
    let plan_dirs = Dirs::new();
    let planned = root
        .plan(
            &resolved.closure,
            None,
            &client,
            plan_dirs.build_dirs(),
            PlanOptions::new(),
            |key| cache.fetch(key),
        )
        .unwrap();
    assert_eq!(planned.builds(), [resolved.closure.drv_path.as_str()]);
    assert!(
        planned
            .cached()
            .iter()
            .any(|c| c.store_path == generated_out)
    );

    let shell_dirs = Dirs::new();
    let staged = dev_shell_inputs(
        &shell_resolved.closure,
        &client,
        &shell_dirs.store,
        &BTreeMap::new(),
        |key| cache.fetch(key),
    )
    .unwrap();
    assert!(staged.iter().any(|o| o.store_path == generated_out));
    ClosurePlan::for_dev_shell(
        &shell_resolved.closure,
        &client,
        shell_dirs.build_dirs(),
        ClosureOptions::new(),
        |key| cache.fetch(key),
    )
    .unwrap();

    cache.add(
        &consumer_out,
        Node::File(format!("built from {generated_out}").into_bytes(), false),
        &[&generated_out],
    );
    let sub_dirs = Dirs::new();
    let (report, sub_receipt) = ClosurePlan::substitute_recorded(
        &resolved.closure,
        "out",
        &client,
        &sub_dirs.store,
        &sub_dirs.prefix,
        &sub_dirs.prefix,
        |key| cache.fetch(key),
    )
    .unwrap()
    .unwrap();
    assert_eq!(report.objects.len(), 2);
    let replay_prefix = tempfile::Builder::new()
        .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .tempdir_in("/tmp")
        .unwrap();
    let replay_path = replay_prefix.path().canonicalize().unwrap();
    let mut sub_receipt = sub_receipt;
    sub_receipt
        .replay(
            &resolved.closure,
            "out",
            &client,
            &sub_dirs.store,
            &replay_path,
            &replay_path,
        )
        .unwrap();

    let exec_dirs = Dirs::new();
    let cached_plan = root
        .plan(
            &resolved.closure,
            None,
            &client,
            exec_dirs.build_dirs(),
            PlanOptions::new(),
            |key| cache.fetch(key),
        )
        .unwrap();
    let exec_report = cached_plan
        .execute_trusted(
            &mut BuildCache::default(),
            no_upstream,
            &exec_dirs.prefix,
            &exec_dirs.prefix,
        )
        .unwrap();
    assert_eq!(exec_report.relocation.objects.len(), 2);

    // A binary cache serving different bytes at the same input-addressed path
    // fails closed across build planning, substitution, offline receipt replay
    // and development shell staging before installing archives.
    let mut different = FakeCache::new();
    add_env(&mut different);
    different.add(
        &generated_out,
        Node::File(br#""different""#.to_vec(), false),
        &[],
    );
    let bad_dirs = Dirs::new();
    let err = root
        .plan(
            &resolved.closure,
            None,
            &different.client(),
            bad_dirs.build_dirs(),
            PlanOptions::new(),
            |key| different.fetch(key),
        )
        .err()
        .unwrap();
    assert!(
        matches!(&err, BuildError::Invalid(msg) if msg.contains(&generated_out)),
        "{err}"
    );
    assert!(!bad_dirs.store.join(base(&generated_out)).exists());

    let bad_shell_dirs = Dirs::new();
    let err = dev_shell_inputs(
        &shell_resolved.closure,
        &different.client(),
        &bad_shell_dirs.store,
        &BTreeMap::new(),
        |key| different.fetch(key),
    )
    .unwrap_err();
    assert!(
        matches!(&err, BuildError::Invalid(msg) if msg.contains(&generated_out)),
        "{err}"
    );
    assert!(matches!(
        ClosurePlan::for_dev_shell(
            &shell_resolved.closure,
            &different.client(),
            bad_shell_dirs.build_dirs(),
            ClosureOptions::new(),
            |key| different.fetch(key),
        ),
        Err(BuildError::Invalid(msg)) if msg.contains(&generated_out)
    ));

    different.add(
        &consumer_out,
        Node::File(format!("built from {generated_out}").into_bytes(), false),
        &[&generated_out],
    );
    let bad_sub = Dirs::new();
    let err = ClosurePlan::substitute(
        &resolved.closure,
        "out",
        &different.client(),
        &bad_sub.store,
        &bad_sub.prefix,
        &bad_sub.prefix,
        |key| different.fetch(key),
    )
    .unwrap_err();
    assert!(
        matches!(&err, BuildError::Invalid(msg) if msg.contains(&generated_out)),
        "{err}"
    );
    assert!(!bad_sub.store.join(base(&generated_out)).exists());

    // Replaying an authenticated receipt under a closure that bound a
    // different evaluated digest for that path also fails closed.
    let mut mismatched_closure = resolved.closure.clone();
    mismatched_closure.imported_outputs.insert(
        generated_out.clone(),
        node_nar_hash(&Node::File(br#""other""#.to_vec(), false)),
    );
    let replay_mismatch = tempfile::Builder::new()
        .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .tempdir_in("/tmp")
        .unwrap();
    let replay_mismatch_path = replay_mismatch.path().canonicalize().unwrap();
    assert!(matches!(
        sub_receipt.replay(
            &mismatched_closure,
            "out",
            &client,
            &sub_dirs.store,
            &replay_mismatch_path,
            &replay_mismatch_path,
        ),
        Err(BuildError::Invalid(msg)) if msg.contains(&generated_out)
    ));

    // Malformed digests in FlakeClosure.imported_outputs fail closed up front.
    let mut malformed = resolved.closure.clone();
    malformed
        .imported_outputs
        .insert(generated_out.clone(), "sha256:not-a-valid-nix32".into());
    let malformed_dirs = Dirs::new();
    assert!(matches!(
        ClosurePlan::new(
            &malformed,
            None,
            &client,
            malformed_dirs.build_dirs(),
            ClosureOptions::new(),
            |key| cache.fetch(key),
        ),
        Err(BuildError::Invalid(_))
    ));

    // BuildGraph execution checks non-substituted realizations against
    // imported_outputs too, failing closed on any digest mismatch.
    let mut fetch_shell = super::closure();
    let mut fetch_cache = FakeCache::new();
    populate(
        &mut fetch_cache,
        b"sh",
        &[BUSYBOX, BUILDER, BOOT, STDENV, super::TOOL],
    );
    let src_hash = node_nar_hash(&Node::File(SRC_TEXT.to_vec(), false));
    fetch_shell
        .imported_outputs
        .insert(src().to_owned(), src_hash);
    let ok_fetch_dirs = Dirs::new();
    let ok_fetch_plan = ClosurePlan::for_dev_shell(
        &fetch_shell,
        &fetch_cache.client(),
        ok_fetch_dirs.build_dirs(),
        ClosureOptions::new(),
        |key| fetch_cache.fetch(key),
    )
    .unwrap();
    let upstream = Upstream::new(SRC_URL, SRC_TEXT);
    let realized = ok_fetch_plan
        .execute_dev_shell_trusted(&mut BuildCache::default(), |url| upstream.get(url))
        .unwrap();
    assert!(realized.objects.iter().any(|o| o.store_path == src()));

    fetch_shell.imported_outputs.insert(
        src().to_owned(),
        node_nar_hash(&Node::File(b"other-evaluated-bytes".to_vec(), false)),
    );
    let bad_fetch_dirs = Dirs::new();
    let bad_fetch_plan = ClosurePlan::for_dev_shell(
        &fetch_shell,
        &fetch_cache.client(),
        bad_fetch_dirs.build_dirs(),
        ClosureOptions::new(),
        |key| fetch_cache.fetch(key),
    )
    .unwrap();
    let upstream = Upstream::new(SRC_URL, SRC_TEXT);
    let err = bad_fetch_plan
        .execute_dev_shell_trusted(&mut BuildCache::default(), |url| upstream.get(url))
        .unwrap_err();
    assert!(
        matches!(&err, BuildError::Invalid(msg) if msg.contains(src())),
        "{err}"
    );
}

#[test]
#[ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn a_plan_takes_only_the_unchanged_build_that_evaluation_read() {
    use jdix_nix_build::{FinishedBuilds, RecordedPlan};

    let shell = fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap();
    let system = format!("{}-linux", std::env::consts::ARCH);
    let flake = r#"{
      outputs = { self }: let
        system = "SYSTEM";
        boot = derivation { name = "boot"; inherit system; builder = "/never"; };
        shell = "${boot}/bin/sh";
        stdenv = derivation { name = "stdenv"; inherit system shell; builder = shell; };
        generated = derivation {
          name = "generated";
          inherit system stdenv;
          builder = shell;
          args = [ "-ec" ''echo '"answer"' > "$out"'' ];
        };
      in {
        packages.SYSTEM.default = derivation {
          name = import generated;
          src = generated;
          inherit system stdenv;
          builder = shell;
          args = [ "-ec" ''read -r line < "$src"; echo "$line" > "$out"'' ];
        };
      };
    }"#
    .replace("SYSTEM", &system);
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("flake.nix"), flake).unwrap();
    let snapshot = LocalFlake::snapshot(tmp.path(), |_| true).unwrap();
    let sources = snapshot
        .fetch::<io::Empty>(|_| panic!("no inputs"))
        .unwrap();
    let producer = producer(&snapshot, &sources, &system);
    let generated_out = producer.outputs()["out"].clone();
    let env = &producer.derivations[&producer.drv_path].json["env"];
    let boot = env["builder"]
        .as_str()
        .unwrap()
        .strip_suffix("/bin/sh")
        .unwrap();
    let mut cache = FakeCache::new();
    cache.add(
        boot,
        Node::Dir(vec![(
            "bin",
            Node::Dir(vec![("sh", Node::File(shell, true))]),
        )]),
        &[],
    );
    cache.add(
        env["stdenv"].as_str().unwrap(),
        Node::Dir(vec![("setup", Node::File(b"exit 1".to_vec(), false))]),
        &[boot],
    );
    let client = cache.client();

    let eval_dirs = Dirs::new();
    let mut finished = FinishedBuilds::default();
    let fetch = |key: &str| cache.fetch(key);
    let resolved = snapshot
        .resolve_with_imports_trusted_with_env(
            &sources,
            &system,
            DEFAULT,
            (&Nothing, None),
            |producer| {
                let (dirs, options) = (eval_dirs.build_dirs(), PlanOptions::new());
                let plan =
                    RecordedPlan::for_source(&snapshot, producer, &client, dirs, options, fetch)?;
                let (output, receipt) = plan.execute_source_trusted()?;
                finished.add(&receipt, &eval_dirs.builds);
                Ok((receipt.store_path().to_owned(), output))
            },
        )
        .unwrap();
    let builds = |finished: &FinishedBuilds| {
        let dirs = Dirs::new();
        let options = PlanOptions::new();
        let mut plan = snapshot
            .plan_recorded(
                &resolved.closure,
                "out",
                &client,
                dirs.build_dirs(),
                options,
                fetch,
            )
            .unwrap();
        assert_eq!(plan.plan().builds().len(), 2);
        plan.take_finished(finished).unwrap();
        let left = plan.plan().builds().to_vec();
        let (report, receipt) = plan.execute_trusted(&dirs.prefix, &dirs.prefix).unwrap();
        let text = fs::read_to_string(&report.relocation.objects[0].path).unwrap();
        assert_eq!(text, "\"answer\"\n");
        // The receipt lists every build of the graph, also one that was taken.
        assert_eq!(receipt.built().len(), 2);
        left
    };
    let package = resolved.closure.drv_path.clone();
    let both = [producer.drv_path.clone(), package.clone()];
    assert_eq!(builds(&FinishedBuilds::default()), both);
    let (left, noted) = jdix_core::checks::watch(|| builds(&finished));
    assert_eq!((left, noted), (vec![package], None));

    // Another content under the same name is not taken, and noted: the build had finished.
    let output = fs::read_dir(&eval_dirs.builds).unwrap().next().unwrap();
    let output = output
        .unwrap()
        .path()
        .join(generated_out.rsplit('/').next().unwrap());
    fs::remove_file(&output).unwrap();
    fs::write(&output, "\"other\"\n").unwrap();
    let (left, noted) = jdix_core::checks::watch(|| builds(&finished));
    assert_eq!(left, both);
    assert!(noted.unwrap().ends_with("was altered"));
}

#[test]
#[ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn a_local_build_reuses_an_imported_output_and_rejects_a_different_realization() {
    use super::node_nar_hash;
    use jdix_nix_build::BuildError;

    let shell = fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap();
    let system = format!("{}-linux", std::env::consts::ARCH);
    let flake = r#"{
      outputs = { self }: let
        system = "SYSTEM";
        boot = derivation { name = "boot"; inherit system; builder = "/never"; };
        shell = "${boot}/bin/sh";
        stdenv = derivation { name = "stdenv"; inherit system shell; builder = shell; };
        generated = derivation {
          name = "generated";
          inherit system stdenv;
          builder = shell;
          args = [ "-ec" ''echo '"answer"' > "$out"'' ];
        };
      in {
        packages.SYSTEM.default = derivation {
          name = import generated;
          src = generated;
          inherit system stdenv;
          builder = shell;
          args = [ "-ec" ''read -r line < "$src"; echo "$line" > "$out"'' ];
        };
      };
    }"#
    .replace("SYSTEM", &system);
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("flake.nix"), flake).unwrap();
    let snapshot = LocalFlake::snapshot(tmp.path(), |_| true).unwrap();
    let sources = snapshot
        .fetch::<io::Empty>(|_| panic!("no inputs"))
        .unwrap();
    let producer = producer(&snapshot, &sources, &system);
    let generated_out = producer.outputs()["out"].clone();
    let env = &producer.derivations[&producer.drv_path].json["env"];
    let boot = env["builder"]
        .as_str()
        .unwrap()
        .strip_suffix("/bin/sh")
        .unwrap();
    let mut cache = FakeCache::new();
    cache.add(
        boot,
        Node::Dir(vec![(
            "bin",
            Node::Dir(vec![("sh", Node::File(shell, true))]),
        )]),
        &[],
    );
    cache.add(
        env["stdenv"].as_str().unwrap(),
        Node::Dir(vec![("setup", Node::File(b"exit 1".to_vec(), false))]),
        &[boot],
    );
    let client = cache.client();

    let eval_dirs = Dirs::new();
    let mut imports = DerivationImports::realize(
        &client,
        (&eval_dirs.store, &eval_dirs.builds),
        |key| cache.fetch(key),
        no_upstream,
    );
    let resolved = snapshot
        .resolve_with_derivation_imports(&sources, &system, DEFAULT, &mut imports)
        .unwrap();
    assert!(
        resolved
            .closure
            .imported_outputs
            .contains_key(&generated_out)
    );

    // Matching local build realization succeeds end-to-end and replays offline.
    let build_dirs = Dirs::new();
    let recorded = snapshot
        .plan_recorded(
            &resolved.closure,
            "out",
            &client,
            build_dirs.build_dirs(),
            PlanOptions::new(),
            |key| cache.fetch(key),
        )
        .unwrap();
    let (report, receipt) = recorded
        .execute_trusted(&build_dirs.prefix, &build_dirs.prefix)
        .unwrap();
    assert_eq!(
        fs::read_to_string(&report.relocation.objects[0].path).unwrap(),
        "\"answer\"\n"
    );
    let replay_prefix = tempfile::Builder::new()
        .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .tempdir_in("/tmp")
        .unwrap();
    let replay_path = replay_prefix.path().canonicalize().unwrap();
    receipt
        .replay(
            &snapshot,
            (&resolved.closure, "out"),
            &client,
            build_dirs.build_dirs(),
            PlanOptions::new(),
            (&replay_path, &replay_path),
        )
        .unwrap();

    // If evaluation read different bytes than the local builder produces,
    // BuildGraph fails closed before running the consumer's builder.
    let mut mismatched = resolved.closure.clone();
    mismatched.imported_outputs.insert(
        generated_out.clone(),
        node_nar_hash(&Node::File(b"\"other\"\n".to_vec(), false)),
    );
    let mismatch_dirs = Dirs::new();
    let bad_plan = snapshot
        .plan_recorded(
            &mismatched,
            "out",
            &client,
            mismatch_dirs.build_dirs(),
            PlanOptions::new(),
            |key| cache.fetch(key),
        )
        .unwrap();
    let err = bad_plan
        .execute_trusted(&mismatch_dirs.prefix, &mismatch_dirs.prefix)
        .err()
        .unwrap();
    assert!(
        matches!(&err, BuildError::Invalid(msg) if msg.contains(&generated_out)),
        "{err}"
    );
    // Only the producer's build directory was created; the consumer never ran.
    assert_eq!(mismatch_dirs.builds.read_dir().unwrap().count(), 1);
}

/// Attributes and `--impure` evaluations read outputs too, only from the callback.
/// Its refusal is the error, also inside `tryEval`.
#[test]
fn attributes_and_impure_evaluations_read_supplied_outputs() {
    use jdix_nix_build::{BuildDirs, BuildError, RecordedPlan};
    use jdix_nix_eval::{Printed, verified::Attribute, verified::AttributeRequest};
    let read = r#"import generated + builtins.getEnv "TAG""#;
    let (root, sources, system) = substituted(read);
    let producer = producer(&root, &sources, &system);
    let mut cache = FakeCache::new();
    let answer = Node::File(br#""answer""#.to_vec(), false);
    cache.add(&producer.outputs()["out"], answer, &[]);
    let (dirs, client) = (Dirs::new(), cache.client());
    let mut builds = BuildCache::default();
    let mut realize = |producer: &FlakeClosure| {
        let dirs = BuildDirs::new(&dirs.store, &dirs.builds);
        let options = PlanOptions::new();
        let fetch = |key: &str| cache.fetch(key);
        let plan = RecordedPlan::for_source(&root, producer, &client, dirs, options, fetch)?;
        let (snapshot, receipt) = plan.execute_source_trusted_choosing(
            &mut builds,
            |_| -> io::Result<io::Empty> { panic!("no downloads") },
            |_| panic!("no Go modules"),
        )?;
        Ok((receipt.store_path().to_owned(), snapshot))
    };
    let path = format!("packages.{system}.default.name");
    let mut request = AttributeRequest::new(Attribute::Fragment(&path));
    let value = root
        .evaluate_attribute_with_imports_trusted(&sources, &system, request, None, &mut realize)
        .unwrap();
    assert_eq!(value.value, Printed::String("answer".into()));

    let environment = [("TAG".to_owned(), "-x".to_owned())].into();
    let resolved = root
        .resolve_with_imports_trusted_with_env(
            &sources,
            &system,
            DEFAULT,
            (&Nothing, Some(&environment)),
            &mut realize,
        )
        .unwrap();
    assert!(resolved.closure.drv_path.ends_with("-answer-x.drv"));

    request = AttributeRequest::new(Attribute::Fragment(&path));
    request.apply = Some("x: (builtins.tryEval x).success");
    let error = root
        .evaluate_attribute_with_imports_trusted(&sources, &system, request, None, |_| {
            Err(BuildError::Invalid("not today".into()))
        })
        .unwrap_err();
    assert!(error.to_string().contains("not today"), "{error}");
}

/// A fixed output that only its own builder makes: refused, unless the caller
/// allows such builders, which have network access.
#[test]
fn producers_get_no_network_unless_the_caller_allows_it() {
    let system = format!("{}-linux", std::env::consts::ARCH);
    let (root, sources) = {
        let dir = tempfile::tempdir().unwrap();
        let flake = r#"{
          outputs = { self }: let
            system = "SYSTEM";
            mk = name: attrs: derivation ({ inherit name system; builder = "/never"; } // attrs);
            sh = mk "sh" { };
            stdenv = mk "stdenv" { shell = "${sh}/bin/sh"; };
            fetched = mk "fetched" {
              inherit stdenv;
              builder = "${sh}/bin/sh";
              outputHashMode = "flat";
              outputHashAlgo = "sha256";
              outputHash = "HASH";
            };
          in { packages.SYSTEM = { default = mk (import fetched) { }; inherit sh stdenv; }; };
        }"#
        .replace("SYSTEM", &system)
        .replace("HASH", &"0".repeat(64));
        fs::write(dir.path().join("flake.nix"), flake).unwrap();
        let root = LocalFlake::snapshot(dir.path(), |_| true).unwrap();
        let sources = root.fetch::<io::Empty>(|_| panic!("no inputs")).unwrap();
        (root, sources)
    };
    let mut cache = FakeCache::new();
    for name in ["sh", "stdenv"] {
        let closure = root.closure(&sources, &system, name).unwrap();
        // Never a program: no builder of this test can start.
        cache.add(&closure.outputs()["out"], Node::Dir(vec![]), &[]);
    }
    let client = cache.client();
    let error = |allow: bool| {
        let dirs = Dirs::new();
        let directories = (dirs.store.as_path(), dirs.builds.as_path());
        let fetch = |key: &str| cache.fetch(key);
        let mut imports = DerivationImports::realize(&client, directories, fetch, no_upstream);
        if allow {
            imports = imports.with_fixed_builders();
        }
        root.resolve_with_derivation_imports(&sources, &system, DEFAULT, &mut imports)
            .unwrap_err()
            .to_string()
    };
    let (refused, allowed) = (error(false), error(true));
    let unsupported = "unsupported fetcher";
    assert!(refused.contains(unsupported), "{refused}");
    assert!(!allowed.contains(unsupported), "{allowed}");
}

/// For evaluations that fetch nothing.
struct Nothing;
impl jdix_nix_build::LockedFetcher for Nothing {
    fn fetch(
        &self,
        _: &jdix_nix_build::LockedFetch,
    ) -> Result<jdix_nix_build::FetchedArchive<'_>, String> {
        panic!("no fetches")
    }
}
