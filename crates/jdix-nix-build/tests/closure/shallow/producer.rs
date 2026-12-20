use super::*;

#[test]
fn signed_generated_output_needs_its_git_binding_again_offline() {
    let (pin, pack) = fixture();
    let plain = root(&pin, "import producer");
    let cache = Cache::default();
    let pins = std::slice::from_ref(&pin);
    let dirs = Dirs::new();
    let paths = dirs.build_dirs();
    let file = dirs.store.parent().unwrap().join("producer");
    let mut digest = None;
    let mut original = None;
    let mut key = None;
    for cold in [true, false] {
        let answer = with_import(
            &plain,
            pins,
            &cache,
            cold.then_some(&pack),
            |producer, trees| {
                let output = &producer.outputs()["out"];
                let mut signed = FakeCache::new();
                let client = signed.client();
                let captured = if cold {
                    original = Some(producer.clone());
                    key = Some(trees.selection_key()?);
                    signed.add(output, Node::File(br#""grammar""#.to_vec(), false), &[]);
                    let plan = RecordedPlan::for_source(
                        &plain,
                        producer,
                        &client,
                        paths,
                        PlanOptions::new().with_shallow_git(trees),
                        |k| signed.fetch(k),
                    )?;
                    assert!(plan.plan().builds().is_empty() && plan.plan().fetches().is_empty());
                    let (snapshot, receipt) = plan.execute_source_trusted()?;
                    digest = Some(receipt.publish(&file)?);
                    snapshot
                } else {
                    assert_eq!(key, Some(trees.selection_key()?));
                    let receipt = LocalBuildReceipt::open(&file, digest.unwrap())?;
                    assert!(
                        receipt
                            .replay_source(&plain, producer, &client, paths, PlanOptions::new())
                            .is_err()
                    );
                    receipt.replay_source(
                        &plain,
                        producer,
                        &client,
                        paths,
                        PlanOptions::new().with_shallow_git(trees),
                    )?
                };
                Ok((output.clone(), captured))
            },
        )
        .unwrap();
        assert!(answer.resolved.closure.drv_path.ends_with("-grammar.drv"));
    }
    // Same snapshot bytes and same producer, even the same commit. A
    // different exact URL selected via self.rev is a different read grant.
    let other = root(&pin, "import producer")
        .with_git_revision(&"a".repeat(40), 42, None)
        .unwrap();
    assert_eq!(other.nar_hash(), plain.nar_hash());
    let mut alias = pin.clone();
    let Location::Git { url, .. } = &mut alias.location else {
        unreachable!()
    };
    *url = "https://gitlab.com/example/grammar".into();
    let mut refused = false;
    let result = with_import(&other, &[alias], &cache, None, |producer, trees| {
        assert_eq!(Some(producer), original.as_ref());
        assert_ne!(key, Some(trees.selection_key()?));
        let receipt = LocalBuildReceipt::open(&file, digest.unwrap())?;
        let result = receipt.replay_source(
            &other,
            producer,
            &FakeCache::new().client(),
            paths,
            PlanOptions::new().with_shallow_git(trees),
        );
        refused = matches!(&result,Err(BuildError::Invalid(reason)) if reason.contains("selection mismatch"));
        Ok((producer.outputs()["out"].clone(), result?))
    });
    assert!(result.is_err() && refused);
    assert!(LocalBuildReceipt::open(&file, [0; 32]).is_err());
}

#[test]
fn cached_producer_skips_staging_budget_but_a_miss_counts_aliases() {
    let (pin, pack) = pack_for(&vec![0; 1 << 20]);
    let limit_mib = jdix_store::source::LargeSource::MAX_NAR / (1 << 20);
    // The original and its copies exceed LargeSource::MAX_NAR including NAR framing.
    let attrs = format!(
        r#"copies = builtins.genList (i: builtins.path {{
        path = src; name = "copy-${{toString i}}";
    }}) {};"#,
        limit_mib - 1
    );
    let root = fixture_root(&pin, "import producer", &attrs);
    let cache = Cache::default();
    let dirs = Dirs::new();
    let paths = dirs.build_dirs();
    let mut exercised = false;
    with_import(&root, &[pin], &cache, Some(&pack), |producer, trees| {
        assert_eq!(producer.sources.len(), limit_mib);
        let output = &producer.outputs()["out"];
        let mut signed = signed(producer, b"unused".to_vec());
        let client = signed.client();
        let options = PlanOptions::new().with_shallow_git(trees);
        let miss = RecordedPlan::for_source(&root, producer, &client, paths, options, |k| {
            signed.fetch(k)
        });
        assert!(matches!(miss, Err(BuildError::Invalid(reason)) if reason.contains("shallow Git copies exceed")));
        signed.add(output, Node::File(br#""grammar""#.to_vec(), false), &[]);
        let hit = RecordedPlan::for_source(&root, producer, &client, paths, options, |k| {
            signed.fetch(k)
        })?;
        assert!(hit.plan().builds().is_empty());
        exercised = true;
        Ok((output.clone(), hit.execute_source_trusted()?.0))
    }).unwrap();
    assert!(exercised);
}

#[test]
#[ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static shell"]
fn build_generated_output_from_git_then_import_offline() {
    let (pin, pack) = fixture();
    let root = root(&pin, "import producer");
    let cache = Cache::default();
    let dirs = Dirs::new();
    let paths = dirs.build_dirs();
    let file = dirs.store.parent().unwrap().join("generated");
    let mut digest = None;
    for cold in [true, false] {
        let mut exercised = false;
        let answer = with_import(
            &root,
            std::slice::from_ref(&pin),
            &cache,
            cold.then_some(&pack),
            |producer, trees| {
                let options = PlanOptions::new().with_shallow_git(trees);
                let snapshot = if cold {
                    let shell =
                        fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap();
                    let signed = signed(producer, shell);
                    let plan = RecordedPlan::for_source(
                        &root,
                        producer,
                        &signed.client(),
                        paths,
                        options,
                        |k| signed.fetch(k),
                    )?;
                    assert_eq!(plan.plan().builds(), [producer.drv_path.as_str()]);
                    let (snapshot, receipt) = plan.execute_source_trusted()?;
                    digest = Some(receipt.publish(&file)?);
                    snapshot
                } else {
                    let receipt = LocalBuildReceipt::open(&file, digest.unwrap())?;
                    receipt.replay_source(
                        &root,
                        producer,
                        &FakeCache::new().client(),
                        paths,
                        options,
                    )?
                };
                exercised = true;
                Ok((producer.outputs()["out"].clone(), snapshot))
            },
        )
        .unwrap();
        assert!(exercised);
        assert!(answer.resolved.closure.drv_path.ends_with("-grammar.drv"));
    }
}
