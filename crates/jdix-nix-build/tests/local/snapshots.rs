//! Stock Nix 2.36.0 with lock updates disabled produced the expected
//! NAR and derivation paths. The tests never invoke Git or a builder.
use super::{LocalFlake, fs, no_network};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

const DIR: &str = "benches/pg18_io";
const REV: &str = "2f3c7dacece3e42035fc69c1215f758c783ada72";
const TIME: u64 = 1727825735;
const EXPANDED: &str = "sha256-aHqEZ5Iu73xL+RsBjgyflTD7iJCYG8K64D/ssEJXhMA=";
const LOCK: &str = r#"{"version":7,"root":"root","nodes":{"root":{"inputs":{"nucleus":"child"}},"child":{"original":{"type":"path","path":"../.."},"locked":{"type":"path","path":"../.."},"parent":[]}}}"#;
const NESTED: &str = r#"{ inputs.nucleus.url = "path:../.."; outputs = {self,nucleus}: { probe = { parent = nucleus.sourceInfo.outPath; name = nucleus.name; sub = self.outPath; data = builtins.readFile (nucleus + "/hello"); }; packages.x86_64-linux.default = derivation {name="probe";system="x86_64-linux";builder="/bin/sh"; data = builtins.readFile (nucleus + "/hello"); src = nucleus; root = nucleus.sourceInfo.outPath; }; }; }"#;
const GIT: &str = r#"{ inputs.self.submodules = true; outputs = {self}: { packages.x86_64-linux.default = derivation { name="probe"; system="x86_64-linux"; builder="/bin/sh"; metadata=builtins.toJSON (builtins.removeAttrs self.sourceInfo ["outPath"]); files = builtins.toJSON (builtins.readDir ./lib); src = self; }; }; }"#;

fn project(lock: &str, flake: &str) -> LocalFlake {
    with_ancestor(
        lock,
        flake,
        "{ outputs = {self}: { name = self.outPath; }; }",
    )
}

fn with_ancestor(lock: &str, flake: &str, parent: &str) -> LocalFlake {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let nested = root.join(DIR);
    fs::create_dir_all(&nested).unwrap();
    fs::write(nested.join("flake.nix"), flake).unwrap();
    fs::write(nested.join("flake.lock"), lock).unwrap();
    fs::write(root.join("flake.nix"), parent).unwrap();
    fs::write(root.join("hello"), "ping").unwrap();
    LocalFlake::snapshot_at(root, DIR, |_| true).unwrap()
}

fn selected(source: &LocalFlake) -> Result<String, jdix_nix_build::BuildError> {
    let inputs = source.fetch(no_network)?;
    Ok(source.closure(&inputs, "x86_64-linux", "default")?.drv_path)
}

#[test]
fn ancestor_binds_the_root_nar_and_preserves_the_literal_out_path() {
    let source = project(LOCK, NESTED);
    assert_eq!(
        source.nar_hash(),
        "sha256-CqCZ1/AUniKT6e5lHEXlHseCiHAuRIrY6qun/HMOotQ="
    );
    assert_eq!(
        selected(&source).unwrap(),
        "/nix/store/q5q49sv3blz78zm0gfydxr2802f9i4ij-probe.drv"
    );
}

#[test]
fn only_an_exact_ancestor_in_the_selected_snapshot_is_authorized() {
    for path in ["..", "../../..", "../../hello", "/etc", "../%2e%2e"] {
        assert!(
            selected(&project(
                &LOCK.replace("../..", path),
                &NESTED.replace("../..", path)
            ))
            .is_err(),
            "{path}"
        );
    }
    // Nix reads the same tree through any spelling of its directory.
    for (path, locked) in [
        ("../../.", "../../."),
        ("./../..", "./../.."),
        ("../../", "../../"),
        ("../..//", "../../"),
        ("..//..", "../.."),
        ("../extension/../..", "../extension/../.."),
    ] {
        let (lock, flake) = (LOCK.replace("../..", locked), NESTED.replace("../..", path));
        for option in ["", "inputs.self.submodules = false;"] {
            let parent = format!("{{ {option} outputs = {{self}}: {{ name = self.outPath; }}; }}");
            let project = with_ancestor(&lock, &flake, &parent);
            assert!(selected(&project).is_ok(), "{path}: {option}");
        }
    }
    // Nix locks a run of slashes in a URL as one slash.
    for path in ["../..//", "..//.."] {
        let project = project(&LOCK.replace("../..", path), &NESTED.replace("../..", path));
        assert!(selected(&project).is_err(), "{path}");
    }
    for lock in [
        LOCK.replace("[]", r#"["other"]"#),
        LOCK.replace("[]", "null"),
        LOCK.replace(r#","parent":[]"#, ""),
        LOCK.replacen("../..", "..", 1),
        LOCK.replace(r#""type":"path""#, r#""type":"path","dir":"sub""#),
    ] {
        assert!(selected(&project(&lock, NESTED)).is_err(), "{lock}");
    }
    for flake in [
        NESTED.replace("path:../..", "path:.."),
        NESTED.replace("/hello", "/../hello"),
        NESTED.replace("/hello", "/../etc/passwd"),
    ] {
        assert!(selected(&project(LOCK, &flake)).is_err(), "{flake}");
    }
    // Like Nix, path addition resolves `..` lexically within the tree.
    // Only the flake's own text, and so the root NAR, differs.
    assert_eq!(
        selected(&project(LOCK, &NESTED.replace("/hello", "/bad/../hello"))).unwrap(),
        "/nix/store/q360maiw446a1vqrrpb10vfaqv05g978-probe.drv"
    );
}

fn checkout(flake: &str) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir(root.join("lib")).unwrap();
    fs::write(
        root.join(".gitmodules"),
        "[submodule \"lib\"]\n\tpath = lib\n\turl = ../child\n",
    )
    .unwrap();
    fs::write(root.join("flake.nix"), flake).unwrap();
    fs::write(
        root.join("lib/flake.nix"),
        r#"{ outputs = {self}: { name = self.rev or "no-rev"; }; }"#,
    )
    .unwrap();
    fs::write(root.join("lib/.git"), "gitdir: ../.git/modules/lib").unwrap();
    tmp
}

fn tracked(path: &Path) -> bool {
    path != Path::new("lib/.git")
}

#[test]
fn submodules_require_the_independently_authenticated_expanded_git_tree() {
    let root = checkout(GIT);
    let snapshot = || LocalFlake::snapshot(root.path(), tracked).unwrap();
    assert!(selected(&snapshot()).is_err());
    assert!(selected(&snapshot().with_git_revision(REV, TIME, Some(1)).unwrap()).is_err());
    let gitlinks = BTreeSet::from([PathBuf::from("lib")]);
    let omitted =
        LocalFlake::snapshot_at_with_gitlinks(root.path(), "", tracked, &gitlinks).unwrap();
    let hash = omitted.nar_hash().to_owned();
    assert!(
        omitted
            .with_git_submodules(REV, TIME, Some(1), &hash)
            .is_err()
    );
    let verified = snapshot()
        .with_git_submodules(REV, TIME, Some(1), EXPANDED)
        .unwrap();
    fs::write(root.path().join("lib/flake.nix"), "changed").unwrap();
    assert!(
        snapshot()
            .with_git_submodules(REV, TIME, Some(1), EXPANDED)
            .is_err()
    );
    root.close().unwrap();
    assert_eq!(
        selected(&verified).unwrap(),
        "/nix/store/2159c3a2ri610r5kgv81dh4ahh8py7j2-probe.drv"
    );
}

#[test]
fn mismatched_submodule_mode_and_dynamic_options_fail_closed() {
    for option in [
        "false",
        "(true) && true",
        "true; self.lfs = true",
        "\"true\"",
    ] {
        let root = checkout(&GIT.replace("= true;", &format!("= {option};")));
        let snapshot = LocalFlake::snapshot(root.path(), tracked).unwrap();
        let hash = snapshot.nar_hash().to_owned();
        let source = snapshot
            .with_git_submodules(REV, TIME, Some(1), &hash)
            .unwrap();
        assert!(selected(&source).is_err(), "{option}");
    }
}

#[test]
fn a_git_tree_without_requested_submodule_files_names_the_option() {
    let root = checkout(GIT);
    let snapshot = LocalFlake::snapshot(root.path(), tracked).unwrap();
    let git = snapshot.with_git_revision(REV, TIME, Some(1)).unwrap();
    let error = selected(&git).unwrap_err().to_string();
    assert!(
        error.contains("inputs.self.submodules = true, but its source has no submodule files"),
        "{error}"
    );
    let lfs = checkout(&GIT.replace("submodules = true", "lfs = true"));
    let snapshot = LocalFlake::snapshot(lfs.path(), tracked).unwrap();
    let error = selected(&snapshot).unwrap_err().to_string();
    assert!(error.contains("inputs.self.lfs = true"), "{error}");
}

// Nix 2.36.0 ignores both options for a GitHub archive and a `path:` flake,
// and `self` has no `submodules` attribute there.
#[test]
fn an_archive_ignores_the_self_options() {
    let probe = r#"{ inputs.self = { OPTIONS }; outputs = {self}: { packages.x86_64-linux.default = derivation { name = if self ? submodules || self.sourceInfo ? submodules then "git" else "archive"; system = "x86_64-linux"; builder = "/bin/sh"; }; }; }"#;
    for options in [
        "",
        "submodules = true;",
        "submodules = false;",
        "submodules = true; lfs = true;",
    ] {
        let root = checkout(&probe.replace("OPTIONS", options));
        let snapshot = || {
            LocalFlake::snapshot(root.path(), tracked)
                .unwrap()
                .with_archive_source()
        };
        let revision = snapshot().with_git_revision(REV, TIME, None).unwrap();
        for source in [snapshot(), revision] {
            assert!(!source.requests_submodules().unwrap(), "{options}");
            let drv = selected(&source).unwrap();
            assert!(drv.ends_with("-archive.drv"), "{options}: {drv}");
        }
        let hash = snapshot().nar_hash().to_owned();
        let expanded = snapshot().with_git_submodules(REV, TIME, None, &hash);
        assert!(selected(&expanded.unwrap()).is_err(), "{options}");
    }
    // Ignoring an option is not a reason to accept one that Nix refuses.
    for options in ["shallow = true;", "submodules = null;", "submodules = 1;"] {
        let root = checkout(&probe.replace("OPTIONS", options));
        let source = LocalFlake::snapshot(root.path(), tracked)
            .unwrap()
            .with_archive_source();
        assert!(selected(&source).is_err(), "{options}");
    }
}

#[test]
fn ancestor_cannot_be_substituted_by_an_independent_input() {
    use jdix_nix_eval::locked_inputs::{fetch_pins, resolve};
    use jdix_nix_eval::verified::{Installable, resolve_installable_at};
    use std::collections::BTreeMap;
    let source = project(LOCK, NESTED);
    let root = source.source().unwrap();
    assert!(fetch_pins(LOCK).unwrap().is_empty());
    assert!(resolve(LOCK).unwrap().has_relative_inputs());
    let inputs = BTreeMap::from([("child".into(), &root)]);
    assert!(
        resolve_installable_at(
            LOCK,
            &root,
            DIR,
            &inputs,
            "x86_64-linux",
            Installable::Package("default")
        )
        .is_err()
    );
}

#[test]
fn verified_git_metadata_cannot_move_to_another_snapshot() {
    use jdix_nix_eval::verified::{Installable, LocalGitRevision, resolve_installable_at_with_git};
    use std::collections::BTreeMap;
    let git = LocalGitRevision::clean_with_submodules(REV, TIME, Some(1), EXPANDED).unwrap();
    let root = checkout(GIT);
    fs::write(root.path().join("lib/flake.nix"), "changed").unwrap();
    let source = LocalFlake::snapshot(root.path(), tracked).unwrap();
    let index = source.source().unwrap();
    let inputs = source.fetch(no_network).unwrap();
    let result = resolve_installable_at_with_git(
        inputs.lock(),
        &index,
        "",
        &BTreeMap::new(),
        "x86_64-linux",
        Installable::Package("default"),
        Some(&git),
    );
    assert!(result.is_err());
}

#[test]
fn query_reads_the_selected_manifest_without_forcing_outputs_or_opening_the_checkout() {
    for (declaration, expected) in [
        ("", false),
        ("# inputs.self.submodules = true;\n", false),
        ("inputs.self = {};", false),
        ("inputs.self.lfs = false;", false),
        ("inputs.self = { submodules = true; lfs = false; };", true),
        ("inputs.self.submodules = false;", false),
        ("inputs.self.submodules = true;", true),
        ("inputs = rec { self.submodules = true; };", true),
        (r#"inputs = { "self" = { submodules = true; }; };"#, true),
    ] {
        let flake = format!(r#"{{ {declaration} outputs = _: throw "never evaluate"; }}"#);
        let nested = project("not a lock", &flake);
        assert_eq!(nested.requests_submodules().unwrap(), expected);
    }
    let root = checkout(GIT);
    let links = BTreeSet::from([PathBuf::from("lib")]);
    let initial = LocalFlake::snapshot_at_with_gitlinks(root.path(), "", tracked, &links).unwrap();
    root.close().unwrap();
    assert!(initial.requests_submodules().unwrap());
}

#[test]
fn query_rejects_unsupported_self_options_and_nonliteral_values() {
    for declaration in [
        "inputs.self.submodules = !false;",
        "inputs.self.submodules = throw \"unsupported\";",
        "inputs.self.submodules = true; inputs.self.lfs = true;",
        "inputs.self.submodules = \"true\";",
        "inputs = rec { self.submodules = true; true = false; };",
        "inputs.self.submodules = true; inputs.self.submodules = false;",
        "inputs.self.submodules = ;",
    ] {
        let flake = format!("{{ {declaration} outputs = _: {{}}; }}");
        assert!(
            project(LOCK, &flake).requests_submodules().is_err(),
            "{declaration}"
        );
    }
}

// Nix 2.36.0 gives the same path for this tree as a `path:` flake, as a Git
// flake, and as a Git flake whose URL has `submodules=1`.
#[test]
fn only_the_root_flake_sets_the_options_of_its_tree() {
    for (option, expected) in [
        (
            "submodules = false",
            "/nix/store/pb9ws4z7fhp1plapjggciq2zfvbrfad8-probe.drv",
        ),
        (
            "submodules = true",
            "/nix/store/57pjbwc366y4sbjc86lb68123851bppq-probe.drv",
        ),
        (
            "lfs = true",
            "/nix/store/6p6rmlvamvlykdal9d0h5l7j8hmr1zcj-probe.drv",
        ),
    ] {
        let parent =
            format!("{{ inputs.self.{option}; outputs = {{self}}: {{ name = self.outPath; }}; }}");
        let snapshot = with_ancestor(LOCK, NESTED, &parent);
        assert!(!snapshot.requests_submodules().unwrap());
        assert_eq!(selected(&snapshot).unwrap(), expected, "{option}");
        let hash = snapshot.nar_hash().to_owned();
        let expanded = snapshot
            .with_git_submodules(REV, TIME, Some(1), &hash)
            .unwrap();
        assert!(!expanded.requests_submodules().unwrap());
        assert_eq!(selected(&expanded).unwrap(), expected, "{option}");
    }
}

#[test]
fn submodule_query_uses_the_closure_manifest_limits() {
    // More than 1 MiB and 131,072 tokens, both within the default
    // verified module profile. The outputs body is never forced.
    let mut flake = format!("#{}\n", "x".repeat(1 << 20));
    flake.push_str("{ inputs.self.submodules = true; outputs = _: [ ");
    flake.push_str(&"null ".repeat(131_073));
    flake.push_str("]; }");
    assert!(project(LOCK, &flake).requests_submodules().unwrap());
    let oversized = format!("#{}\n{GIT}", "x".repeat(3 << 20));
    assert!(project(LOCK, &oversized).requests_submodules().is_err());
}
