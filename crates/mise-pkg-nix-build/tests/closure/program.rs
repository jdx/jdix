use super::*;
use mise_pkg_nix_build::{CachedProgram, CachedProgramReceipt, SubstitutionReceipt};

const RUNTIME_DATA: &str = "/nix/store/55555555555555555555555555555555-runtime-data";

#[test]
fn cached_program_replays_signed_metadata_and_verifies_each_object() {
    let dirs = Dirs::new();
    let mut primary = FakeCache::new();
    let mut fallback = FakeCache::new();
    fallback.key = SigningKey::from_bytes(&[8; 32]);
    primary.add(
        OUT,
        Node::Dir(vec![("hello", Node::File(b"exit 37\n".to_vec(), true))]),
        &[RUNTIME_DATA],
    );
    fallback.add(RUNTIME_DATA, Node::File(b"actual".to_vec(), false), &[]);
    let keys = [&primary.client(), &fallback.client()];
    let exe = Some(Path::new("hello"));
    let (_, receipt) = CachedProgram::stage_recorded(OUT, exe, &dirs.store, &keys, |index, key| {
        [&primary, &fallback][index].fetch(key)
    })
    .unwrap()
    .unwrap();
    let receipt: CachedProgramReceipt =
        serde_json::from_slice(&serde_json::to_vec(&receipt).unwrap()).unwrap();
    receipt.replay(OUT, exe, &dirs.store, &keys).unwrap();
    assert!(matches!(
        receipt.replay(RUNTIME_DATA, exe, &dirs.store, &keys),
        Err(BuildError::Invalid(_))
    ));
    assert!(matches!(
        receipt.replay(OUT, exe, &dirs.store, &[keys[1], keys[0]]),
        Err(BuildError::Cache(mise_pkg_store::Error::Metadata { .. }))
    ));
    let empty_store = dirs.store.join("empty");
    assert!(matches!(
        receipt.replay(OUT, exe, &empty_store, &keys),
        Err(BuildError::Cache(mise_pkg_store::Error::Store { .. }))
    ));

    let changed = dirs.store.join(base(RUNTIME_DATA));
    fs::set_permissions(&changed, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&changed, b"forged").unwrap();
    fs::set_permissions(&changed, fs::Permissions::from_mode(0o444)).unwrap();
    assert!(matches!(
        receipt.replay(OUT, exe, &dirs.store, &keys),
        Err(BuildError::Cache(mise_pkg_store::Error::Store { .. }))
    ));
    assert!(matches!(
        SubstitutionReceipt::try_from(receipt),
        Err(BuildError::Invalid(_))
    ));
}

#[test]
fn cached_program_rejects_out_of_root_paths_before_fetch() {
    let client = Client::default();
    let dirs = Dirs::new();
    for path in ["", ".", "../hello", "/bin/sh", "bin/tool/", "bin/tool/."] {
        let result = CachedProgram::stage_recorded::<io::Empty>(
            OUT,
            Some(Path::new(path)),
            &dirs.store,
            &[&client],
            |_, _| panic!("invalid executable reached the cache"),
        );
        assert!(matches!(result, Err(BuildError::Invalid(_))));
    }
}

#[test]
fn cached_program_rejects_symlink_paths_requiring_an_executable_to_be_a_directory() {
    let dirs = Dirs::new();
    let mut cache = FakeCache::new();
    cache.add(
        OUT,
        Node::Dir(vec![
            ("hello", Node::File(b"exit 37\n".to_vec(), true)),
            ("link", Node::Link("hello")),
            ("trailing", Node::Link("hello/")),
            ("dot", Node::Link("hello/.")),
            ("parent", Node::Link("hello/../hello")),
            ("chain", Node::Link("link/")),
            ("dir", Node::Dir(vec![])),
            ("valid", Node::Link("dir/../hello")),
        ]),
        &[],
    );
    let client = cache.client();
    let keys = [&client];
    let stage = |path| {
        CachedProgram::stage_recorded(OUT, Some(Path::new(path)), &dirs.store, &keys, |_, key| {
            cache.fetch(key)
        })
    };
    let (_, receipt) = stage("valid").unwrap().unwrap();
    for path in ["trailing", "dot", "parent", "chain"] {
        assert!(matches!(stage(path), Err(BuildError::Invalid(_))), "{path}");
        assert!(matches!(
            receipt.replay(OUT, Some(Path::new(path)), &dirs.store, &keys),
            Err(BuildError::Invalid(_))
        ));
    }
}

#[test]
fn cached_program_rejects_a_program_link_outside_the_signed_closure() {
    let dirs = Dirs::new();
    let mut cache = FakeCache::new();
    cache.add(
        OUT,
        Node::Dir(vec![("bin", Node::Link("/proc/self/fd"))]),
        &[],
    );
    let result = CachedProgram::stage_recorded(
        OUT,
        Some(Path::new("bin/0")),
        &dirs.store,
        &[&cache.client()],
        |_, key| cache.fetch(key),
    );
    assert!(matches!(result, Err(BuildError::Invalid(_))));
}

#[test]
#[ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static shell"]
fn cached_program_runs_original_paths_inside_the_sandbox() {
    const DATA: &str = "/nix/store/44444444444444444444444444444444-stdenv/file";
    const DATA_LINK: &str = "/nix/store/55555555555555555555555555555555-runtime-data/alias";
    const ABSOLUTE: &str = "/nix/store/77777777777777777777777777777777-hello/hello";
    let shell = fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap();
    let dirs = Dirs::new();
    let mut cache = FakeCache::new();
    populate(&mut cache, &shell, &[BUSYBOX]);
    cache.add(TOOL, Node::File(b"unrelated".to_vec(), false), &[]);
    cache
        .client()
        .install_verbatim(TOOL, &dirs.store, |key| cache.fetch(key))
        .unwrap();
    cache.add(
        STDENV,
        Node::Dir(vec![("file", Node::File(b"dependency\n".to_vec(), false))]),
        &[],
    );
    cache.add(
        RUNTIME_DATA,
        Node::Dir(vec![("alias", Node::Link(DATA))]),
        &[STDENV],
    );
    let script = format!(
        r#"#!{BUSYBOX}/bin/sh
set -eu
test "$1" = 'literal $(exit 99)'
test "${{0##*/}}" = "$2"
test "$PWD" = /tmp
test "$HOME" = /tmp
test -z "${{MISE_PKG_TEST_STATIC_SH+x}}"
test ! -e /usr/bin
test ! -e /etc/shadow
test ! -e /proc/self/fd/9
test ! -e /proc/self/fd/117
test ! -e {TOOL}
test ! -e /nix/store/00000000000000000000000000000000-example
IFS= read -r data < {OUT}/resource
test "$data" = dependency
if ( : > {OUT}/resource ) 2>/dev/null; then exit 25; fi
test ! -e ./marker
: > ./marker
exit 37
"#,
    );
    cache.add(
        OUT,
        Node::Dir(vec![
            ("hello", Node::File(script.into_bytes(), true)),
            ("run", Node::Link("hello")),
            ("absolute", Node::Link(ABSOLUTE)),
            ("resource", Node::Link(DATA_LINK)),
        ]),
        &[BUSYBOX, RUNTIME_DATA, OUT],
    );
    let client = cache.client();
    let exe = Some(Path::new("run"));
    let (program, receipt) =
        CachedProgram::stage_recorded(OUT, exe, &dirs.store, &[&client], |_, key| cache.fetch(key))
            .unwrap()
            .unwrap();
    let replayed = receipt
        .replay(OUT, Some(Path::new("absolute")), &dirs.store, &[&client])
        .unwrap();
    for (program, name) in [(program, "run"), (replayed, "absolute")] {
        let status = program
            .status_trusted(&["literal $(exit 99)", name])
            .unwrap();
        assert_eq!(status.code(), Some(37));

        let mut child = program
            .spawn_trusted(&["literal $(exit 99)", name])
            .unwrap();
        // Even a fast child retains its process group until reaped.
        let stat = fs::read_to_string(format!("/proc/{}/stat", child.id())).unwrap();
        let status = child.wait().unwrap();
        let (_, fields) = stat.rsplit_once(')').unwrap();
        assert_eq!(
            fields.split_whitespace().nth(2).unwrap(),
            child.id().to_string()
        );
        assert_eq!(status.code(), Some(37));
    }
    assert_eq!(
        fs::read(dirs.store.join(base(STDENV)).join("file")).unwrap(),
        b"dependency\n"
    );

    cache.add(
        BOOT,
        Node::File(format!("#!{BUSYBOX}/bin/sh\nexit 41\n").into_bytes(), true),
        &[BUSYBOX],
    );
    let (direct, _) =
        CachedProgram::stage_recorded(BOOT, None, &dirs.store, &[&client], |_, key| {
            cache.fetch(key)
        })
        .unwrap()
        .unwrap();
    let args: &[&str] = &[];
    assert_eq!(direct.status_trusted(args).unwrap().code(), Some(41));
}

#[test]
fn one_receipt_supports_both_sandboxed_and_relocated_runs() {
    let dirs = Dirs::new();
    let mut cache = FakeCache::new();
    cache.add(
        OUT,
        Node::Dir(vec![("hello", Node::File(b"exit 37\n".to_vec(), true))]),
        &[RUNTIME_DATA],
    );
    cache.add(RUNTIME_DATA, Node::File(b"actual".to_vec(), false), &[]);
    let client = cache.client();
    let exe = Some(Path::new("hello"));
    let (_, program) =
        CachedProgram::stage_recorded(OUT, exe, &dirs.store, &[&client], |_, key| cache.fetch(key))
            .unwrap()
            .unwrap();
    let mut receipt = SubstitutionReceipt::try_from(program).unwrap();
    let report = receipt
        .replay(
            &closure(),
            "out",
            &client,
            &dirs.store,
            &dirs.prefix,
            &dirs.prefix,
        )
        .unwrap();
    assert_eq!(report.objects.len(), 2);
    assert_eq!(
        fs::read(report.objects[0].path.join("hello")).unwrap(),
        b"exit 37\n"
    );

    let receipt = CachedProgramReceipt::from(receipt);
    receipt.replay(OUT, exe, &dirs.store, &[&client]).unwrap();
    assert!(
        receipt
            .replay(OUT, Some(Path::new("missing")), &dirs.store, &[&client])
            .is_err()
    );
    assert!(receipt.replay(TOOL, exe, &dirs.store, &[&client]).is_err());
    assert!(
        receipt
            .replay(OUT, exe, &dirs.store, &[&Client::default()])
            .is_err()
    );
}
