use super::{Dirs, FakeCache, Node, no_upstream};
use mise_pkg_nix_build::{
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
        mise_pkg_store::Client::new(&format!("test:{public}")).unwrap()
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
    let output =
        ImportedOutput::from_trusted_output(&producer, build.store_path(), &source).unwrap();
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
