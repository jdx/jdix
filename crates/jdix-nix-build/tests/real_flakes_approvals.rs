//! Check the reviewed Go approvals the real-flake tool reads. The tool itself
//! is built outside the workspace, so its table reader is tested here.
#[path = "real-flakes/go_approvals.rs"]
mod go_approvals;

use go_approvals::{Approval, GO_MODULES, GO_SUMS, approval};

const FIRST: &str = "1111111111111111111111111111111111111111";
const SECOND: &str = "2222222222222222222222222222222222222222";

fn sums(rows: &[(&str, &str, &str)]) -> String {
    rows.iter()
        .map(|(id, project, commit)| format!("{id}\t{project}\t{commit}\t{}\n", "ab".repeat(32)))
        .collect()
}

fn two() -> String {
    sums(&[("01", "example/one", FIRST), ("02", "example/two", SECOND)])
}

#[test]
fn module_rows_extend_only_their_own_project() {
    let modules = format!(
        "# comment\n\n01\texample/one\t{FIRST}\texample.org/a\tv1.0.0\n01\texample/one\t{FIRST}\texample.org/a\tv1.1.0\n"
    );
    assert_eq!(
        approval(&two(), &modules, FIRST).unwrap(),
        Some(Approval {
            go_sum: [0xab; 32],
            modules: vec![("example.org/a", "v1.0.0"), ("example.org/a", "v1.1.0")],
        })
    );
    assert_eq!(
        approval(&two(), &modules, SECOND).unwrap(),
        Some(Approval {
            go_sum: [0xab; 32],
            modules: Vec::new(),
        })
    );
    // Another commit of an approved project has no approval.
    assert_eq!(approval(&two(), &modules, &"3".repeat(40)).unwrap(), None);
    assert_eq!(approval(&two(), &modules, &FIRST[..39]).unwrap(), None);
}

#[test]
fn a_module_row_needs_the_same_id_project_and_commit() {
    for row in [
        format!("02\texample/one\t{FIRST}"),
        format!("01\texample/two\t{FIRST}"),
        format!("01\texample/one\t{SECOND}"),
        format!("03\texample/three\t{}", "3".repeat(40)),
    ] {
        let modules = format!("{row}\texample.org/a\tv1.0.0\n");
        let error = approval(&two(), &modules, FIRST).unwrap_err();
        assert_eq!(
            error,
            "go-modules.tsv line 1: no go-sums.tsv row has this id, project and commit"
        );
    }
}

#[test]
fn a_bad_or_duplicate_row_is_an_error_for_every_project() {
    let row = format!("01\texample/one\t{FIRST}\texample.org/a\tv1.0.0\n");
    for (modules, reason) in [
        (row.repeat(2), "line 2: duplicate module"),
        (row.replace("\tv1.0.0", ""), "line 1: expected 5 tab"),
        (row.replace("v1.0.0", ""), "line 1: expected 5 tab"),
        (row.replace("v1.0.0", "v1.0.0 "), "line 1: expected 5 tab"),
        (row.replace("v1.0.0", "v1.0.0\tx"), "line 1: expected 5 tab"),
        (row.replace('\t', " "), "line 1: expected 5 tab"),
        (
            row.replace("example.org/a", "/"),
            "line 1: invalid module or version",
        ),
        (
            row.replace("v1.0.0", "main"),
            "line 1: invalid module or version",
        ),
    ] {
        let error = approval(&two(), &modules, SECOND).unwrap_err();
        assert!(error.contains(reason), "{modules:?}: {error}");
    }

    let first = ("01", "example/one", FIRST);
    for (table, reason) in [
        (sums(&[first, first]), "line 2: duplicate project or commit"),
        (
            sums(&[first, ("01", "example/two", SECOND)]),
            "line 2: duplicate project or commit",
        ),
        (
            sums(&[first, ("02", "example/two", FIRST)]),
            "line 2: duplicate project or commit",
        ),
        (
            sums(&[("01", "example/one", &FIRST[..12])]),
            "line 1: expected a full lowercase commit",
        ),
        (
            sums(&[first]).replace("ab", "AB"),
            "line 1: expected a lowercase SHA-256 digest",
        ),
        (
            sums(&[first]).replace("abab\n", "ab\n"),
            "line 1: expected a lowercase SHA-256 digest",
        ),
        (
            sums(&[first]).replace("\texample/one", ""),
            "line 1: expected 4 tab-separated fields",
        ),
    ] {
        let error = approval(&table, "", SECOND).unwrap_err();
        assert!(error.contains(reason), "{table:?}: {error}");
    }
}

#[test]
fn the_committed_tables_are_valid() {
    assert_eq!(
        approval(GO_SUMS, GO_MODULES, &"0".repeat(40)).unwrap(),
        None
    );
    let commits = |table: &'static str| {
        table
            .lines()
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(|line| line.split('\t').take(3).collect::<Vec<_>>())
    };
    let cohort: Vec<_> = commits(include_str!("real-flakes/cohort.tsv")).collect();
    for row in commits(GO_SUMS) {
        // Other ids are discovery projects, which cohort.tsv does not list.
        if row[0].bytes().all(|byte| byte.is_ascii_digit()) {
            assert!(cohort.contains(&row), "{row:?} is not in cohort.tsv");
        }
        assert!(approval(GO_SUMS, GO_MODULES, row[2]).unwrap().is_some());
    }
}
