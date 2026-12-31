use super::*;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, symlink};

const FLAKE: &str = r#"{ outputs = { self }: {
  packages.x86_64-linux.default = derivation {
    name = "large";
    system = "x86_64-linux";
    builder = "/bin/sh";
    src = ./.;
    named = builtins.path { path = ./.; name = "named"; };
    text = builtins.readFile ./sub/text;
  };
}; }"#;

fn evaluated(flake: &LocalFlake) -> FlakeClosure {
    let none = |_: &str| -> io::Result<io::Empty> { panic!("asked the network") };
    let inputs = flake.fetch(none).unwrap();
    flake.closure(&inputs, "x86_64-linux", "default").unwrap()
}

// Evaluating and installing a project never needs all of it in memory.
#[test]
fn a_large_project_stays_in_its_file() {
    let tmp = crate::test_support::temp_dir();
    let tmp = tmp.path().canonicalize().unwrap();
    let project = tmp.join("project");
    fs::create_dir_all(project.join("sub")).unwrap();
    fs::write(project.join("flake.nix"), FLAKE).unwrap();
    fs::write(project.join("sub/text"), "captured").unwrap();
    fs::write(project.join("large"), vec![7; 9 << 20]).unwrap();
    symlink("sub/text", project.join("link")).unwrap();

    let in_memory = LocalFlake::snapshot(&project, |_| true).unwrap();
    let spool = Spool::new(&tmp);
    let spooled =
        LocalFlake::snapshot_spooled(&project, "", |_| true, &BTreeSet::new(), Some(&spool))
            .unwrap();
    // Both are what they were when they were taken.
    fs::remove_dir_all(&project).unwrap();
    assert_eq!(spooled.nar_hash(), in_memory.nar_hash());
    assert!(!spooled.is_detached());

    let closure = evaluated(&spooled);
    assert_eq!(closure, evaluated(&in_memory));
    let sources = spooled.source_nars(&closure).unwrap();
    assert_eq!(sources.len(), 2);
    let store = tmp.join("store");
    fs::DirBuilder::new().mode(0o700).create(&store).unwrap();
    for (path, nar) in sources {
        assert!(matches!(nar, SourceNar::Archive(_)), "{path}");
        let installed = nar.install(&store, &path, false).unwrap();
        assert_eq!(fs::read(installed.path.join("link")).unwrap(), b"captured");
        assert_eq!(
            fs::read(installed.path.join("large")).unwrap(),
            [7; 9 << 20]
        );
    }
    // Only the functions that return all of it load it, once.
    let whole = spooled.plan_sources(&closure).unwrap();
    assert_eq!(whole, in_memory.plan_sources(&closure).unwrap());
    let nar = spooled.try_nar().unwrap();
    assert!(whole.values().all(|found| std::ptr::eq(*found, nar)));
}
