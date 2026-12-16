use mise_pkg_store::{
    Client,
    gc::{Entry, Inventory, Reason, Root, RootKind, plan},
};
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

const ROOT: &str = "/nix/store/m3y7hqmy20nd1ps6qy8410a326255bf0-jq-1.8.2-bin";
const FIXTURES: &str = "tests/cache";

#[test]
fn pin_retains_the_verified_jq_closure() {
    let objects = Client::default()
        .resolve(ROOT, |key| fs::File::open(Path::new(FIXTURES).join(key)))
        .unwrap();
    assert_eq!(objects.len(), 7);

    let entries: Vec<_> = objects
        .iter()
        .map(|object| Entry {
            object,
            unreferenced_since: Some(0),
        })
        .collect();
    let roots = [Root {
        kind: RootKind::Pin,
        store_path: ROOT,
        nar_hash: &objects[0].nar_hash,
    }];
    let inventory = Inventory {
        complete: true,
        entries: &entries,
        roots: &roots,
    };

    let plan = plan(&inventory, 100, 10).unwrap();
    let total_nar_bytes: u64 = objects.iter().map(|object| object.nar_size).sum();
    assert_eq!(plan.retained_nar_bytes, total_nar_bytes);
    assert_eq!(plan.candidate_nar_bytes, 0);
    assert_eq!(plan.objects.len(), 7);
    for decision in &plan.objects {
        assert_eq!(decision.reasons, BTreeSet::from([Reason::Root(roots[0])]));
        assert_eq!(decision.unreferenced_since, None);
    }
}
