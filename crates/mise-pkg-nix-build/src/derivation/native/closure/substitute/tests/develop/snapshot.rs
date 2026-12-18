use super::*;
use mise_pkg_store::source::{LargeSource, nar_hash};
use std::os::unix::fs::symlink;
use std::path::Path;

fn plan(fixture: &Fixture) -> DevShellPlan {
    let objects = dev_shell_inputs(
        &fixture.closure,
        &fixture.client,
        &fixture.store,
        &BTreeMap::new(),
        |key| fixture.fetch(key),
    )
    .unwrap();
    DevShellPlan::new(&fixture.closure, &objects).unwrap()
}

#[test]
fn selected_git_snapshot_is_private_writable_and_disposable() {
    let (fixture, _) = stage(
        r#"
set -eu
[[ -z ${shellHook+x} && $PWD == "$NIX_BUILD_TOP" && $TMPDIR == "$PWD" ]]
[[ $out == "$PWD/out" && $IN_NIX_SHELL == pure ]]
if [[ -d ../workspace ]]; then
    [[ ! -e ../workspace/from-setup ]]
    echo setup > ../workspace/from-setup
fi
export PATH=@bash@
set -- discarded
cd "$stdenv"
"#,
    );
    let host = fixture._tmp.path().canonicalize().unwrap().join("project");
    let sub = "a $(exit 98)";
    let selected = host.join(sub);
    fs::create_dir_all(&selected).unwrap();
    fs::copy(
        fixture._tmp.path().join("flake.nix"),
        host.join("flake.nix"),
    )
    .unwrap();
    fs::write(host.join(".git"), "gitdir: ignored").unwrap();
    fs::write(host.join("untracked"), "private").unwrap();
    fs::write(selected.join("file"), "original").unwrap();
    fs::write(selected.join("executable"), "data").unwrap();
    fs::set_permissions(
        selected.join("executable"),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    symlink("file", selected.join("link")).unwrap();
    symlink("untracked", host.join("submodule")).unwrap();
    let local = LocalFlake::snapshot_at_with_gitlinks(
        &host,
        "",
        |p| !matches!(p.to_str(), Some(".git" | "untracked")),
        &[PathBuf::from("submodule")].into(),
    )
    .unwrap();
    let inputs = local.fetch::<io::Empty>(|_| panic!("no inputs")).unwrap();
    let closure = local
        .resolve_installable(&inputs, &host_system(), Installable::DevShell(None))
        .unwrap()
        .closure;
    let (plan, _) = local
        .dev_shell_recorded(&closure, &fixture.client, &fixture.store, |key| {
            fixture.fetch(key)
        })
        .unwrap();
    let source = local.source().unwrap();
    fs::write(selected.join("file"), "host edit").unwrap();

    let command = r#"
set -eu
[[ $2 == '$(exit 97)' && -z ${shellHook+x} && $HOME == "$NIX_BUILD_TOP" && $PWD != "$HOME" ]]
[[ ${PWD##*/} == 'a $(exit 98)' && $(<../from-setup) == setup ]]
[[ ! -e ../.git && ! -e ../untracked && -d ../submodule && ! -L ../submodule ]]
[[ -x executable && ! -x file && -L link && $(<link) == original && ! -e created ]]
[[ ! -r "$1/file" && ! -r /etc/hosts && ! -x /bin/sh ]]
if (echo escape > "$1/escaped") 2>/dev/null; then exit 91; fi
if (echo change > "$stdenv/setup") 2>/dev/null; then exit 92; fi
if read -r unexpected; then exit 93; fi
echo changed > link
echo new > created
[[ $(<file) == changed ]]
chmod 0555 .
echo 42
exit "$3"
"#;
    for code in ["0", "17"] {
        let args = [
            "bash",
            "--noprofile",
            "--norc",
            "-c",
            command,
            "snapshot",
            selected.to_str().unwrap(),
            "$(exit 97)",
            code,
        ];
        let output = plan
            .run_relocated_trusted_in_snapshot(&fixture.prefix, &args, &source, Path::new(sub))
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(code.parse().unwrap()),
            "{output:?}"
        );
        assert_eq!(output.stdout, b"42\n");
        assert_eq!(fixture.prefix.read_dir().unwrap().count(), 0);
        assert_eq!(fs::read(selected.join("file")).unwrap(), b"host edit");
        assert!(!selected.join("escaped").exists() && !selected.join("created").exists());
        assert!(!host.join("from-setup").exists());
    }

    let output = plan
        .run_relocated_trusted_in_snapshot(
            &fixture.prefix,
            &["bash", "-ec", "test -f flake.nix && test -f from-setup"],
            &source,
            Path::new("."),
        )
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let output = plan
        .run_relocated_trusted(
            &fixture.prefix,
            &[
                "bash",
                "-ec",
                r#"[[ $HOME == "$PWD" && ! -e ../workspace ]]"#,
            ],
        )
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fixture.prefix.read_dir().unwrap().count(), 0);
}

#[test]
fn invalid_snapshots_fail_before_setup() {
    let (fixture, _) = stage("exit 77");
    let plan = plan(&fixture);
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fs::write(root.join("flake.nix"), SHELL).unwrap();
    fs::create_dir(root.join("src")).unwrap();
    symlink("src", root.join("alias")).unwrap();
    let local = LocalFlake::snapshot(root, |_| true).unwrap();
    let source = local.source().unwrap();
    let run = |source: &LargeSource<'_>, cwd: &str| {
        plan.run_relocated_trusted_in_snapshot(&fixture.prefix, &["tool"], source, Path::new(cwd))
    };
    for cwd in ["/", "..", "src/..", "flake.nix", "alias", "missing"] {
        assert!(
            matches!(run(&source, cwd), Err(BuildError::Invalid(_))),
            "{cwd}"
        );
    }
    for target in ["../outside", "/etc/hosts", "bad", "missing"] {
        symlink(target, root.join("bad")).unwrap();
        let bad = LocalFlake::snapshot(root, |_| true).unwrap();
        assert!(run(&bad.source().unwrap(), ".").is_err(), "{target}");
        fs::remove_file(root.join("bad")).unwrap();
    }
    let names: Vec<_> = (0..=DevShellPlan::MAX_SNAPSHOT_ENTRIES)
        .map(|i| format!("f{i}"))
        .collect();
    let nar = nar_from_files(names.iter().map(|s| (s.as_str(), b"".as_slice(), false))).unwrap();
    let large = LargeSource::verify(&nar, &nar_hash(&nar)).unwrap();
    assert!(matches!(run(&large, "."), Err(BuildError::Unsupported(_))));
    assert_eq!(run(&source, "src").unwrap().status.code(), Some(77));
    assert_eq!(fixture.prefix.read_dir().unwrap().count(), 0);
}
