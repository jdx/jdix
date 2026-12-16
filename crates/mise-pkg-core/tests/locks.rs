use mise_pkg_core::{
    Availability::{Available, Unsupported},
    GroupPolicy, PackageRequest,
    Provider::{Brew, Conda, Nix},
    SelectionReason,
};

fn group() -> [PackageRequest; 2] {
    ["sqlite", "readline"].map(|name| PackageRequest {
        name: name.into(),
        version: "lts/edge".into(),
        outputs: vec!["dev".into(), "out".into()],
    })
}

#[test]
fn compatible_pins_survive_preference_changes_and_matching_explicit_requests() {
    let requests = group();
    for explicit in [None, Some(Nix)] {
        let policy = GroupPolicy {
            explicit,
            preference: &[Brew, Conda],
        };
        let mut verified = false;
        let (reason, result) = policy
            .select(
                &requests,
                Some((Nix, ["sqlite-pin", "readline-pin"])),
                |provider, group, _| Ok(provider == Nix && group == requests),
                |provider, group, pins| {
                    assert_eq!(provider, Nix);
                    assert_eq!(group, requests);
                    assert_eq!(pins, &["sqlite-pin", "readline-pin"]);
                    verified = true;
                    Ok::<_, ()>(())
                },
                |_| panic!("no fresh candidates"),
                |_, _| panic!("cannot replace pins"),
            )
            .unwrap();
        assert!(verified);
        assert_eq!(reason, SelectionReason::Locked);
        assert_eq!(result.selected, Some((Nix, ["sqlite-pin", "readline-pin"])));
        assert!(result.skipped.is_empty());
    }
}

#[test]
fn conflicting_explicit_provider_excludes_the_lock_and_all_fallbacks() {
    let policy = GroupPolicy {
        explicit: Some(Brew),
        preference: &[Nix, Conda],
    };
    let (reason, result) = policy
        .select(
            &group(),
            Some((Nix, ())),
            |_, _, _| panic!("different provider"),
            |_, _, _| panic!("different provider"),
            |_| Ok::<_, ()>(Available(())),
            |provider, _| {
                assert_eq!(provider, Brew);
                Ok(Unsupported("missing bottle".into()))
            },
        )
        .unwrap();
    assert_eq!(reason, SelectionReason::Explicit);
    assert_eq!(result.selected, None);
    assert_eq!(result.skipped, [(Brew, "missing bottle".into())]);
}

#[test]
fn incompatible_lock_allows_a_fresh_solve_within_the_requested_sources() {
    for (explicit, expected, reason) in [
        (None, Brew, SelectionReason::Preference),
        (Some(Conda), Conda, SelectionReason::Explicit),
    ] {
        let policy = GroupPolicy {
            explicit,
            preference: &[Brew, Conda],
        };
        let (why, result) = policy
            .select(
                &group(),
                Some((Conda, "old target")),
                |_, _, _| Ok::<_, ()>(false),
                |_, _, _| panic!("not a lock for this target"),
                |_| Ok(Available(())),
                |_, _| Ok(Available("new target")),
            )
            .unwrap();
        assert_eq!(why, reason);
        assert_eq!(result.selected, Some((expected, "new target")));
    }
}

#[test]
fn compatibility_errors_and_failed_replay_are_terminal() {
    let policy = GroupPolicy {
        explicit: None,
        preference: &[Brew, Conda],
    };
    for compatibility in [Err("unreadable lock"), Ok(true)] {
        let result = policy.select(
            &group(),
            Some((Conda, "pinned artifact")),
            |_, _, _| compatibility,
            |_, _, _| Err("missing pinned artifact"),
            |_| panic!("cannot fall back"),
            |_, _| panic!("cannot solve again"),
        );
        assert_eq!(
            result,
            Err(compatibility.err().unwrap_or("missing pinned artifact"))
        );
    }
}
