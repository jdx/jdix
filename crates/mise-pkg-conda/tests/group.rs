use mise_pkg_conda::{Error, GroupLock, solve_group};
use mise_pkg_core::{Availability, PackageRequest};
use rattler_conda_types::{GenericVirtualPackage, RepoDataRecord, Subdir};

const CHANNEL: &str = "https://conda.example.org/test";
const PLATFORM: Subdir = Subdir::Linux64;

fn request(name: &str, version: &str) -> PackageRequest {
    PackageRequest {
        name: name.into(),
        version: version.into(),
        outputs: vec![],
    }
}

fn record(
    name: &str,
    version: &str,
    build: &str,
    subdir: &str,
    depends: &[&str],
) -> RepoDataRecord {
    let filename = format!("{name}-{version}-{build}.conda");
    let json = serde_json::json!({
        "name": name,
        "version": version,
        "build": build,
        "build_number": 0,
        "depends": depends,
        "subdir": subdir,
        "fn": filename,
        "url": format!("{CHANNEL}/{subdir}/{filename}"),
        "channel": CHANNEL,
        "sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
    });
    serde_json::from_value(json).unwrap()
}

fn solve(
    requests: &[PackageRequest],
    records: &[RepoDataRecord],
    virtual_packages: &[GenericVirtualPackage],
) -> Availability<GroupLock> {
    solve_group(requests, PLATFORM, virtual_packages, records).unwrap()
}

fn available(result: Availability<GroupLock>) -> GroupLock {
    match result {
        Availability::Available(lock) => lock,
        Availability::Unsupported(reason) => panic!("{reason}"),
    }
}

#[test]
fn jointly_solves_roots_with_one_compatible_shared_dependency() {
    let records = [
        record("app-a", "1", "0", "linux-64", &["shared >=1"]),
        record("app-b", "1", "0", "linux-64", &["shared <2"]),
        record("shared", "1", "0", "linux-64", &[]),
        record("shared", "2", "0", "linux-64", &[]),
    ];
    let lock = available(solve(
        &[request("app-a", "*"), request("app-b", "*")],
        &records,
        &[],
    ));
    assert_eq!(
        lock.packages
            .iter()
            .find(|p| p.name == "shared")
            .unwrap()
            .version,
        "1"
    );
}

#[test]
fn incompatible_roots_are_unsupported_as_a_group() {
    let records = [
        record("app-a", "1", "0", "linux-64", &["shared <2"]),
        record("app-b", "1", "0", "linux-64", &["shared >=2"]),
        record("shared", "1", "0", "linux-64", &[]),
        record("shared", "2", "0", "linux-64", &[]),
    ];
    assert!(matches!(
        solve(
            &[request("app-a", "*"), request("app-b", "*")],
            &records,
            &[]
        ),
        Availability::Unsupported(_)
    ));
}

#[test]
fn output_is_order_independent_and_sorted_by_name() {
    let mut records = [
        record("zeta", "1", "0", "linux-64", &[]),
        record("alpha", "1", "0", "linux-64", &[]),
    ];
    let forward = solve(
        &[request("zeta", "*"), request("alpha", "*")],
        &records,
        &[],
    );
    records.reverse();
    let reversed = solve(
        &[request("alpha", "*"), request("zeta", "*")],
        &records,
        &[],
    );
    assert_eq!(forward, reversed);
    let lock = available(forward);
    assert_eq!(
        lock.packages
            .iter()
            .map(|p| p.name.as_str())
            .collect::<Vec<_>>(),
        ["alpha", "zeta"]
    );
}

#[test]
fn platform_records_and_noarch_records_are_both_eligible() {
    let records = [
        record("native", "1", "0", "linux-64", &[]),
        record("portable", "1", "0", "noarch", &[]),
        record("native", "2", "0", "osx-64", &[]),
    ];
    let lock = available(solve(
        &[request("native", "*"), request("portable", "*")],
        &records,
        &[],
    ));
    assert_eq!(lock.packages.len(), 2);
    assert!(
        lock.packages
            .iter()
            .any(|p| p.name == "portable" && p.subdir == "noarch")
    );
    assert_eq!(lock.packages[0].version, "1");
}

#[test]
fn explicit_virtual_package_satisfies_dependency() {
    let records = [record("gpu-app", "1", "0", "linux-64", &["__cuda >=12"])];
    assert!(matches!(
        solve(&[request("gpu-app", "*")], &records, &[]),
        Availability::Unsupported(_)
    ));
    let virtual_packages = [serde_json::from_str("\"__cuda=12.0=0\"").unwrap()];
    let lock = available(solve(
        &[request("gpu-app", "*")],
        &records,
        &virtual_packages,
    ));
    assert_eq!(lock.packages.len(), 1);
    assert_eq!(lock.packages[0].name, "gpu-app");
}

#[test]
fn replay_keeps_older_archive_and_rejects_changed_or_missing_dependencies() {
    let requests = [request("app", ">=1,<2")];
    let mut records = vec![
        record("app", "1", "0", "linux-64", &["dep >=1"]),
        record("dep", "1", "h123_0", "noarch", &[]),
    ];
    records[0].url = "file:///private/cache/app-1-0.conda".parse().unwrap();
    for record in &mut records {
        record.channel = Some("https://user:secret@conda.example.org/t/private".into());
    }
    let lock = available(solve(&requests, &records, &[]));
    let json = serde_json::to_string(&lock).unwrap();
    assert!(!json.contains("private"));
    assert!(!json.contains("secret"));
    let lock: GroupLock = serde_json::from_str(&json).unwrap();
    assert_eq!(lock.packages[1].filename, "dep-1-h123_0.conda");
    assert_eq!(lock.packages[1].sha256, "0123456789abcdef".repeat(4));
    records.push(record("dep", "2", "0", "noarch", &[]));
    lock.verify(&requests, PLATFORM, &[], &records).unwrap();
    assert!(
        lock.verify(&requests, Subdir::Osx64, &[], &records)
            .is_err()
    );
    assert!(
        lock.verify(&[request("app", ">=2")], PLATFORM, &[], &records)
            .is_err()
    );
    records[1].package_record.sha256 = Some(Default::default());
    assert!(matches!(
        lock.verify(&requests, PLATFORM, &[], &records),
        Err(Error::LockMismatch)
    ));
    records.remove(1);
    assert!(matches!(
        lock.verify(&requests, PLATFORM, &[], &records),
        Err(Error::LockMismatch)
    ));
}

#[test]
fn invalid_or_ambiguous_metadata_is_a_hard_error() {
    let requests = [request("app", "*")];
    let mut records = [record("app", "1", "0", "linux-64", &[])];
    let mut conflict = records[0].clone();
    conflict.package_record.sha256 = Some(Default::default());
    assert!(matches!(
        solve_group(&requests, PLATFORM, &[], &[records[0].clone(), conflict]),
        Err(Error::InvalidSnapshot)
    ));
    records[0].package_record.sha256 = None;
    assert!(matches!(
        solve_group(&requests, PLATFORM, &[], &records),
        Err(Error::InvalidArchive)
    ));
}

#[test]
fn requests_cannot_inject_match_spec_fields_or_override_virtual_packages() {
    for root in [
        request("", "*"),
        request("__cuda", "*"),
        request("channel::app", "*"),
        request("app", "1[url=file:///private/archive]"),
    ] {
        assert!(matches!(
            solve_group(&[root], PLATFORM, &[], &[]),
            Err(Error::InvalidRequest)
        ));
    }
    let mut root = request("app", "*");
    root.outputs.push("dev".into());
    assert!(matches!(
        solve(&[root], &[], &[]),
        Availability::Unsupported(_)
    ));
}

#[test]
fn broken_dependencies_do_not_permit_fallback() {
    let records = [record("app", "1", "0", "linux-64", &["dep ["])];
    assert!(matches!(
        solve_group(&[request("app", "*")], PLATFORM, &[], &records),
        Err(Error::InvalidDependency)
    ));
}

#[test]
fn replay_rejects_changed_rules_even_when_the_same_archives_still_solve() {
    let requests = [request("app", "*")];
    let mut records = [
        record("app", "1", "0", "linux-64", &["dep >=1"]),
        record("dep", "1", "0", "linux-64", &[]),
    ];
    let lock = available(solve(&requests, &records, &[]));
    records[0].package_record.depends[0] = "dep >=0".into();
    assert!(matches!(
        lock.verify(&requests, PLATFORM, &[], &records),
        Err(Error::LockMismatch)
    ));
    records[0].package_record.depends[0] = "dep >=1".into();
    records[1].package_record.constrains.push("app >=1".into());
    assert!(matches!(
        lock.verify(&requests, PLATFORM, &[], &records),
        Err(Error::LockMismatch)
    ));
    records[1].package_record.constrains.clear();
    records[1]
        .package_record
        .extra_depends
        .insert("optional".into(), vec!["extra >=1".into()]);
    assert!(matches!(
        lock.verify(&requests, PLATFORM, &[], &records),
        Err(Error::LockMismatch)
    ));
}

#[test]
fn identical_filenames_in_distinct_subdirs_are_separate_candidates() {
    let requests = [request("app", "*")];
    let mut records = [
        record("app", "1", "0", "noarch", &[]),
        record("app", "1", "0", "linux-64", &["missing >=1"]),
    ];
    records[1].package_record.sha256 = Some(Default::default());
    let lock = available(solve(&requests, &records, &[]));
    assert_eq!(lock.packages[0].subdir, "noarch");
    records.reverse();
    assert_eq!(available(solve(&requests, &records, &[])), lock);
    records[0].package_record.depends.clear();
    lock.verify(&requests, PLATFORM, &[], &records).unwrap();
    assert!(
        lock.verify(&requests, PLATFORM, &[], &records[..1])
            .is_err()
    );
}

#[test]
fn prefer_a_lockable_archive_but_never_replace_a_broken_lock() {
    let requests = [request("app", "*")];
    let mut records = [
        record("app", "1", "0", "linux-64", &[]),
        record("app", "2", "0", "linux-64", &[]),
    ];
    let lock = available(solve(&requests, &records, &[]));
    assert_eq!(lock.packages[0].version, "2");
    records[1].package_record.sha256 = None;
    assert_eq!(
        available(solve(&requests, &records, &[])).packages[0].version,
        "1"
    );
    assert!(lock.verify(&requests, PLATFORM, &[], &records).is_err());
    assert!(matches!(
        solve(&[request("other", "*")], &records, &[]),
        Availability::Unsupported(_)
    ));
}

#[test]
fn legacy_virtual_packages_can_have_an_empty_build() {
    let records = [record("app", "1", "0", "linux-64", &["__linux >=5"])];
    let virtuals = [serde_json::from_str("\"__linux=6=\"").unwrap()];
    let lock = available(solve(&[request("app", "*")], &records, &virtuals));
    assert_eq!(lock.virtual_packages, virtuals);
}

#[test]
fn source_selectors_that_the_solver_ignores_are_errors() {
    for rule in ["dep[subdir=osx-64]", "other::dep", "dep[fn=dep-2-0.conda]"] {
        let records = [
            record("app", "1", "0", "linux-64", &[rule]),
            record("dep", "1", "0", "linux-64", &[]),
        ];
        assert!(
            matches!(
                solve_group(&[request("app", "*")], PLATFORM, &[], &records),
                Err(Error::InvalidDependency)
            ),
            "{rule}"
        );
    }
}

#[test]
fn conditional_constraints_only_apply_when_both_condition_and_target_are_present() {
    let mut records = [
        record("app", "1", "0", "linux-64", &[]),
        record("dep", "1", "0", "linux-64", &[]),
        record("flag", "1", "0", "linux-64", &[]),
    ];
    let roots = [
        request("app", "*"),
        request("dep", "*"),
        request("flag", "*"),
    ];
    let virtuals = [serde_json::from_str("\"__linux=6=0\"").unwrap()];
    records[0]
        .package_record
        .constrains
        .push(r#"dep >=2[when="__linux and flag"]"#.into());
    let lock = available(solve(&roots, &records, &[]));
    lock.verify(&roots, PLATFORM, &[], &records).unwrap();
    assert_eq!(
        available(solve(&roots[..2], &records, &virtuals))
            .packages
            .len(),
        2
    );
    assert!(matches!(
        solve(&roots, &records, &virtuals),
        Availability::Unsupported(_)
    ));
    assert_eq!(
        available(solve(
            &[roots[0].clone(), roots[2].clone()],
            &records,
            &virtuals
        ))
        .packages
        .len(),
        2
    );
}
