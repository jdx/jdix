use mise_pkg_core::Availability::{Available, Unsupported};
use mise_pkg_core::Provider::{Brew, Conda, Nix};
use mise_pkg_core::{GroupPolicy, PackageRequest, SelectionReason};

#[test]
fn fresh_preferences_filter_platforms_deduplicate_and_require_nix_opt_in() {
    let requests = [
        PackageRequest {
            name: "compiler".into(),
            version: "snapshot-2026/12/16".into(),
            outputs: vec!["bin".into(), "dev".into()],
        },
        PackageRequest {
            name: "runtime".into(),
            version: "=nightly+custom".into(),
            outputs: vec!["lib".into()],
        },
    ];
    let preferences = [Brew, Brew, Conda, Nix];
    for (preference, selected) in [(&preferences[..3], None), (&preferences[..], Some(Nix))] {
        let mut checked = Vec::new();
        let mut solved = Vec::new();
        let (reason, selection) = GroupPolicy {
            explicit: None,
            preference,
        }
        .select(
            &requests,
            None,
            |_, _, _| panic!("fresh selection has no lock to match"),
            |_, _, _| panic!("fresh selection has no lock to verify"),
            |provider| {
                checked.push(provider);
                Ok(match provider {
                    Brew => Unsupported("unsupported platform".into()),
                    Conda | Nix => Available(()),
                })
            },
            |provider, group| {
                assert_eq!(group, requests);
                solved.push(provider);
                match provider {
                    Brew => panic!("platform-ineligible provider must not solve"),
                    Conda => Ok(Unsupported("group conflict".into())),
                    Nix => Ok::<_, &str>(Available("joint plan")),
                }
            },
        )
        .unwrap();

        assert_eq!(reason, SelectionReason::Preference);
        assert_eq!(
            selection.selected,
            selected.map(|provider| (provider, "joint plan"))
        );
        assert_eq!(
            selection.skipped,
            [
                (Brew, "unsupported platform".into()),
                (Conda, "group conflict".into())
            ]
        );
        assert_eq!(checked, preference[1..]);
        assert_eq!(solved, preference[2..]);
    }
}

#[test]
fn eligibility_errors_are_terminal() {
    let result = GroupPolicy {
        explicit: None,
        preference: &[Brew, Conda],
    }
    .select::<(), _>(
        &[],
        None,
        |_, _, _| unreachable!(),
        |_, _, _| unreachable!(),
        |provider| {
            assert_eq!(provider, Brew);
            Err("platform probe failed")
        },
        |_, _| panic!("eligibility errors must stop selection"),
    );
    assert_eq!(result.unwrap_err(), "platform probe failed");
}

#[test]
fn an_explicit_platform_mismatch_is_terminal() {
    let (reason, selection) = GroupPolicy {
        explicit: Some(Brew),
        preference: &[Conda],
    }
    .select::<(), &str>(
        &[],
        None,
        |_, _, _| unreachable!(),
        |_, _, _| unreachable!(),
        |provider| {
            assert_eq!(provider, Brew);
            Ok(Unsupported("unsupported platform".into()))
        },
        |_, _| panic!("platform-ineligible provider must not solve"),
    )
    .unwrap();
    assert_eq!(reason, SelectionReason::Explicit);
    assert_eq!(selection.selected, None);
    assert_eq!(selection.skipped, [(Brew, "unsupported platform".into())]);
}
