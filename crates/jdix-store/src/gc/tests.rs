use super::*;
use crate::Compression;

fn path(id: u8) -> String {
    format!("/nix/store/{id:032}-demo")
}

fn object(id: u8, references: &[u8]) -> Object {
    Object {
        store_path: path(id),
        nar_hash: format!("sha256:{id:052}"),
        nar_size: u64::from(id),
        references: references.iter().copied().map(path).collect(),
        url: format!("nar/{id:052}.nar"),
        compression: Compression::None,
        file_hash: format!("sha256:{id:052}"),
        file_size: u64::from(id),
    }
}

fn entry(object: &Object, unreferenced_since: Option<u64>) -> Entry<'_> {
    Entry {
        object,
        unreferenced_since,
    }
}

fn root(object: &Object, kind: RootKind) -> Root<'_> {
    Root {
        kind,
        store_path: &object.store_path,
        nar_hash: &object.nar_hash,
    }
}

fn inventory<'a>(entries: &'a [Entry<'a>], roots: &'a [Root<'a>]) -> Inventory<'a> {
    Inventory {
        complete: true,
        entries,
        roots,
    }
}

#[test]
fn shared_cycle_has_each_root_once_and_counts_each_object_once() {
    let objects = [
        object(1, &[3]),
        object(2, &[4]),
        object(3, &[3, 4]),
        object(4, &[3]),
        object(5, &[6]),
        object(6, &[5]),
    ];
    let entries = objects.each_ref().map(|o| entry(o, Some(1)));
    let receipt = root(&objects[0], RootKind::Receipt);
    let pin = root(&objects[1], RootKind::Pin);
    let roots = [receipt, pin, receipt];
    let result = plan(&inventory(&entries, &roots), 100, 10).unwrap();
    assert_eq!(result.retained_nar_bytes, 10);
    assert_eq!(result.candidate_nar_bytes, 11);
    assert_eq!(
        result.objects[0].reasons,
        BTreeSet::from([Reason::Root(receipt)])
    );
    assert_eq!(
        result.objects[1].reasons,
        BTreeSet::from([Reason::Root(pin)])
    );
    for decision in &result.objects[2..4] {
        assert_eq!(
            decision.reasons,
            BTreeSet::from([Reason::Root(receipt), Reason::Root(pin)])
        );
    }
    assert!(result.objects[4..].iter().all(Decision::is_candidate));

    let expected = result
        .objects
        .iter()
        .map(|d| d.object.store_path.clone())
        .collect::<Vec<_>>();
    assert_eq!(expected, (1..=6).map(path).collect::<Vec<_>>());
    let mut reversed_entries = entries;
    reversed_entries.reverse();
    let mut roots = roots;
    roots.rotate_left(1);
    assert_eq!(
        result,
        plan(&inventory(&reversed_entries, &roots), 100, 10).unwrap()
    );
}

#[test]
fn active_lease_resets_old_history_and_release_starts_grace() {
    let objects = [object(1, &[2]), object(2, &[])];
    let entries = objects.each_ref().map(|o| entry(o, Some(0)));
    let leases = [root(&objects[0], RootKind::Lease)];
    let held = plan(&inventory(&entries, &leases), 100, 10).unwrap();
    for decision in &held.objects {
        assert_eq!(decision.reasons, BTreeSet::from([Reason::Root(leases[0])]));
        assert_eq!(decision.unreferenced_since, None);
    }
    let released = held
        .objects
        .iter()
        .map(|d| entry(d.object, d.unreferenced_since))
        .collect::<Vec<_>>();
    let result = plan(&inventory(&released, &[]), 101, 10).unwrap();
    assert_eq!(result.candidate_nar_bytes, 0);
    assert!(
        result
            .objects
            .iter()
            .all(|d| d.unreferenced_since == Some(101))
    );
}

#[test]
fn grace_protects_the_entire_closure_without_restarting_timers() {
    let a = object(1, &[2]);
    let b = object(2, &[3]);
    let c = object(3, &[2]);
    let entries = [entry(&a, Some(90)), entry(&b, Some(1)), entry(&c, Some(1))];
    let snapshot = inventory(&entries, &[]);
    let before = plan(&snapshot, 99, 10).unwrap();
    assert_eq!(before.retained_nar_bytes, 6);
    assert!(
        before
            .objects
            .iter()
            .all(|d| d.reasons == BTreeSet::from([Reason::Grace]))
    );
    assert_eq!(before.objects[1].unreferenced_since, Some(1));
    assert_eq!(plan(&snapshot, 100, 10).unwrap().candidate_nar_bytes, 6);
    assert_eq!(plan(&snapshot, 90, 0).unwrap().candidate_nar_bytes, 6);
    assert!(matches!(plan(&snapshot, 89, 0), Err(Error::Future(_))));
}

#[test]
fn reject_incomplete_or_conflicting_evidence_even_for_dead_objects() {
    let a = object(1, &[2]);
    let b = object(2, &[]);
    let entries = [entry(&a, None), entry(&b, None)];
    let mut snapshot = inventory(&entries, &[]);
    snapshot.complete = false;
    assert_eq!(plan(&snapshot, 0, 0), Err(Error::Incomplete));
    assert_eq!(
        plan(&inventory(&entries[..1], &[]), 0, 0),
        Err(Error::Missing(path(2)))
    );
    let lease = root(&a, RootKind::Lease);
    assert_eq!(
        plan(&inventory(&entries[1..], &[lease]), 0, 0),
        Err(Error::Missing(path(1)))
    );
    let mismatch = Root {
        nar_hash: &b.nar_hash,
        ..lease
    };
    assert_eq!(
        plan(&inventory(&entries, &[lease, mismatch]), 0, 0),
        Err(Error::RootMismatch(path(1)))
    );
}

#[test]
fn reject_invalid_identities_references_and_ambiguous_cache_keys() {
    let valid = object(1, &[]);
    for bad in [
        Object {
            store_path: "/tmp/local".into(),
            ..valid.clone()
        },
        Object {
            nar_hash: "sha256:abc".into(),
            ..valid.clone()
        },
        Object {
            nar_size: 0,
            ..valid.clone()
        },
        Object {
            nar_size: metadata::MAX_NAR_SIZE + 1,
            ..valid.clone()
        },
        object(1, &[1, 1]),
        object(1, &[2, 1]),
    ] {
        assert!(matches!(
            plan(&inventory(&[entry(&bad, None)], &[]), 0, 0),
            Err(Error::Invalid(_))
        ));
    }
    for other in [
        valid.clone(),
        Object {
            store_path: format!("{}-other", path(1)),
            ..valid.clone()
        },
    ] {
        let entries = [entry(&valid, None), entry(&other, None)];
        assert!(matches!(
            plan(&inventory(&entries, &[]), 0, 0),
            Err(Error::Ambiguous(_))
        ));
    }
}

#[test]
fn candidate_order_defers_cycles_and_their_dependencies() {
    // Both 5 and 6 reference 1. Although 1 sorts first, it cannot leave
    // until both are gone. The 3-4 cycle keeps 2, but does not block 6.
    let objects = [
        object(6, &[1, 3]),
        object(5, &[1, 5]),
        object(4, &[2, 3]),
        object(3, &[4]),
        object(2, &[]),
        object(1, &[1]),
    ];
    let entries = objects.each_ref().map(|o| entry(o, None));
    let snapshot = plan(&inventory(&entries, &[]), 10, 0).unwrap();
    let order = snapshot.candidate_order();
    assert_eq!(order.ordered, [&objects[1], &objects[0], &objects[5]]);
    assert_eq!(order.deferred, [&objects[4], &objects[3], &objects[2]]);
    assert_eq!(snapshot.candidate_nar_bytes, 21);
}

#[test]
fn every_interrupted_prefix_leaves_a_complete_graph() {
    // Exhaust all directed graphs on three objects, including self-edges.
    for edges in 0u16..512 {
        let objects = [1, 2, 3].map(|id| {
            let references = (1..=3)
                .filter(|target| edges & (1 << (3 * (id - 1) + target - 1)) != 0)
                .collect::<Vec<_>>();
            object(id, &references)
        });
        let pin = root(&objects[0], RootKind::Pin);
        for roots in [&[][..], &[pin][..]] {
            let original = objects.each_ref().map(|o| entry(o, None));
            let order = plan(&inventory(&original, roots), 10, 0)
                .unwrap()
                .candidate_order();
            let mut entries = original.to_vec();
            for next in order.ordered {
                entries.retain(|e| e.object.store_path != next.store_path);
                plan(&inventory(&entries, roots), 10, 0).unwrap();
            }
            let rest = plan(&inventory(&entries, roots), 10, 0).unwrap();
            let candidates = rest
                .objects
                .iter()
                .filter(|d| d.is_candidate())
                .map(|d| d.object)
                .collect::<Vec<_>>();
            assert_eq!(order.deferred, candidates);
            for blocked in candidates {
                assert!(
                    entries
                        .iter()
                        .any(|e| e.object.store_path != blocked.store_path
                            && e.object.references.contains(&blocked.store_path))
                );
            }
        }
    }
}
