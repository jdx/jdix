#![cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]

use jdix_compat::{Case, Failure, Report, run};
use std::{fs, path::Path, process::Command};

fn compile(root: &Path, args: &[&str]) {
    let status = Command::new("cc")
        .current_dir(root)
        .args(args)
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
#[ignore = "requires bubblewrap user namespaces, strace, timeout and cc"]
fn isolated_probe() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for file in ["ld-linux-x86-64.so.2", "libc.so.6"] {
        let path = Command::new("cc")
            .arg(format!("-print-file-name={file}"))
            .output()
            .unwrap();
        fs::copy(
            String::from_utf8(path.stdout).unwrap().trim(),
            root.join(file),
        )
        .unwrap();
    }
    for dir in ["expected", "fallback", "tmp"] {
        fs::create_dir(root.join(dir)).unwrap();
    }
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    compile(
        root,
        &[
            "-shared",
            "-fPIC",
            fixtures.join("fixture.c").to_str().unwrap(),
            "-o",
            "expected/libfixture.so",
        ],
    );
    fs::copy(
        root.join("expected/libfixture.so"),
        root.join("fallback/libfixture.so"),
    )
    .unwrap();
    let library: &[&str] = &["-Lexpected", "-lfixture"];
    for (name, libraries) in [("probe", library), ("child", library), ("descriptors", &[])] {
        let source = fixtures.join(format!("{name}.c"));
        let mut args = vec![
            source.to_str().unwrap(),
            "-Wl,--dynamic-linker=/ld-linux-x86-64.so.2",
            "-Wl,-rpath,/expected:/fallback:/",
        ];
        args.extend(libraries);
        args.extend(["-o", name]);
        compile(root, &args);
    }
    let case = Case {
        program: "/probe".into(),
        args: vec![],
        stdin: vec![],
        stdout: b"value=42\nchild\n".to_vec(),
        libraries: ["/expected/libfixture.so".into(), "/libc.so.6".into()].into(),
        children: vec!["/child".into()],
    };
    let probe = |case| {
        run(
            root,
            fs::File::open(root.join("probe")).unwrap(),
            "fixture-v1",
            case,
        )
        .unwrap()
    };
    let good = probe(case.clone());
    let json = serde_json::to_string(&good).unwrap();
    println!("{json}");
    assert_eq!(serde_json::from_str::<Report>(&json).unwrap(), good);
    assert!(good.failures.is_empty());
    assert_eq!(good.key.schema, 1);
    assert_eq!(good.stdout_bytes, 15);
    assert!(good.elapsed_us > 0 && good.tree_bytes > good.artifact_bytes);
    let mut filter = case.clone();
    filter.stdin = b"hello\0world\n".to_vec();
    filter.stdout.extend_from_slice(&filter.stdin);
    let piped = probe(filter.clone());
    assert!(piped.failures.is_empty());
    assert_eq!(piped.key.schema, 2);
    filter.stdin[0] = b'H';
    let changed = probe(filter);
    assert_eq!(changed.failures, [Failure::Stdout]);
    assert_ne!(piped.key, changed.key);

    // The program finds none but its first three, whatever this process has.
    let file = fs::File::open(root.join("probe")).unwrap();
    rustix::io::fcntl_setfd(&file, rustix::io::FdFlags::empty()).unwrap();
    let descriptors = probe(Case {
        program: "/descriptors".into(),
        args: vec![],
        stdin: vec![],
        stdout: b"0\n1\n2\n".to_vec(),
        libraries: ["/libc.so.6".into()].into(),
        children: vec![],
    });
    drop(file);
    assert!(descriptors.failures.is_empty(), "{descriptors:?}");

    fs::remove_file(root.join("expected/libfixture.so")).unwrap();
    let fallback = probe(case.clone());
    assert_eq!(fallback.failures, [Failure::Libraries]);
    assert_eq!(good.key.artifact_sha256, fallback.key.artifact_sha256);
    assert_ne!(good.key.tree_sha256, fallback.key.tree_sha256);
    fs::remove_file(root.join("child")).unwrap();
    let missing = probe(case);
    assert_eq!(
        missing.failures,
        [
            Failure::Exit,
            Failure::Stdout,
            Failure::Libraries,
            Failure::Children
        ]
    );
}
