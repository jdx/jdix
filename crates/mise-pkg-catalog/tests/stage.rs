use mise_pkg_index::feed::Snapshot;
use serde_json::Value;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::{TempDir, tempdir};

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/jq-1.8.2/resolution.json")
}

fn cache() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/jq-1.8.2/cache")
}

fn staged_rows() -> (TempDir, PathBuf, PathBuf) {
    let jq = fixture();
    let mut other: Value = serde_json::from_slice(&fs::read(&jq).unwrap()).unwrap();
    other["tool"] = "fixture-tool".into();
    other["version"] = "0.1".into();
    let dir = tempdir().unwrap();
    let first = dir.path().join("jq.json");
    let second = dir.path().join("other.json");
    fs::write(&first, fs::read(jq).unwrap()).unwrap();
    fs::write(&second, serde_json::to_vec(&other).unwrap()).unwrap();
    (dir, first, second)
}

fn stage(dest: &Path, sequence: &str, rows: &[PathBuf]) -> Output {
    let (input, mut writer) = std::io::pipe().unwrap();
    writer.write_all(&[7; 32]).unwrap();
    drop(writer);
    Command::new(env!("CARGO_BIN_EXE_mise-pkg-catalog"))
        .arg("stage-install")
        .arg(dest)
        .args([sequence, "100", "200"])
        .arg(cache())
        .args(rows)
        .stdin(input)
        .output()
        .unwrap()
}

fn files(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                out.push((
                    path.strip_prefix(root).unwrap().to_path_buf(),
                    fs::read(path).unwrap(),
                ));
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

#[test]
fn stage_is_reproducible_and_resolves_jq() {
    let (_rows_dir, jq, other) = staged_rows();
    let first_dir = tempdir().unwrap();
    let second_dir = tempdir().unwrap();
    let first = first_dir.path().join("stage");
    let second = second_dir.path().join("stage");

    success(stage(&first, "1", &[jq.clone(), other.clone()]));
    success(stage(&second, "1", &[other, jq]));
    assert_eq!(files(&first), files(&second));

    let key: [u8; 32] = fs::read(first.join("public.key"))
        .unwrap()
        .try_into()
        .unwrap();
    let catalog = first.join("catalog");
    let signature: [u8; 64] = fs::read(catalog.join("snapshot.sig"))
        .unwrap()
        .try_into()
        .unwrap();
    let snapshot = Snapshot::verify(
        &fs::read(catalog.join("snapshot.json")).unwrap(),
        &signature,
        &key,
        150,
        None,
    )
    .unwrap();
    let index = snapshot
        .open_root(&fs::read(catalog.join("root.json")).unwrap())
        .unwrap();
    let bucket = catalog.join("buckets").join(index.bucket_sha256("jq"));
    let bucket = index.open_bucket("jq", &fs::read(bucket).unwrap()).unwrap();
    let digest = bucket.digest("jq", "x86_64-linux").unwrap().unwrap();
    let shard = bucket
        .open(
            "jq",
            "x86_64-linux",
            &fs::read(catalog.join("shards").join(digest)).unwrap(),
        )
        .unwrap();
    let row = shard.lookup("jq", "1.8.2", "bin").unwrap();
    assert_eq!(
        row.store_path,
        "/nix/store/m3y7hqmy20nd1ps6qy8410a326255bf0-jq-1.8.2-bin"
    );

    assert!(!fs::read(catalog.join("snapshot.json")).unwrap().is_empty());
    assert_eq!(fs::read(catalog.join("snapshot.sig")).unwrap().len(), 64);
}

fn verify(dest: &Path, now: &str, checkpoint: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_mise-pkg-catalog"))
        .arg("verify")
        .arg(dest.join("catalog"))
        .arg(dest.join("public.key"))
        .args([now, checkpoint])
        .output()
        .unwrap()
}

fn success(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().into()
}

fn rejected(output: Output) {
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
}

#[test]
fn standalone_catalog_accepts_dash_prefixed_paths() {
    let dir = tempdir().unwrap();
    fs::copy(fixture(), dir.path().join("--help")).unwrap();

    let cli = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_mise-pkg-catalog"));
        command.current_dir(dir.path());
        command
    };
    let (input, mut writer) = std::io::pipe().unwrap();
    writer.write_all(&[7; 32]).unwrap();
    drop(writer);
    let checkpoint = success(
        cli()
            .args(["stage-install", "-release", "1", "100", "200"])
            .arg(cache())
            .arg("--help")
            .stdin(input)
            .output()
            .unwrap(),
    );

    for key in ["-trusted.key", "-h", "--help", "--"] {
        fs::copy(dir.path().join("-release/public.key"), dir.path().join(key)).unwrap();
        assert_eq!(
            success(
                cli()
                    .args(["verify", "-release/catalog", key, "150", "new"])
                    .output()
                    .unwrap(),
            ),
            checkpoint,
        );
    }

    for args in [["help", "verify"], ["verify", "--help"]] {
        let help = success(cli().args(args).output().unwrap());
        assert!(help.contains("Usage: mise-pkg-catalog verify"));
    }
}

#[test]
fn enforce_validity_and_monotonic_checkpoints() {
    let dir = tempdir().unwrap();
    let one = dir.path().join("one");
    let two = dir.path().join("two");
    let conflict = dir.path().join("conflict");
    let (_rows_dir, jq, other) = staged_rows();
    let first = success(stage(&one, "1", &[jq.clone(), other]));
    let second = success(stage(&two, "2", std::slice::from_ref(&jq)));
    success(stage(&conflict, "1", &[jq]));

    assert_eq!(success(verify(&one, "100", "new")), first);
    assert_eq!(success(verify(&one, "199", &first)), first);
    assert_eq!(success(verify(&two, "150", &first)), second);
    rejected(verify(&one, "99", "new"));
    rejected(verify(&one, "200", "new"));
    rejected(verify(&one, "150", &second));
    rejected(verify(&conflict, "150", &first));
    rejected(verify(&two, "150", "1:short"));
}

#[test]
fn check_every_artifact_before_emitting_checkpoint() {
    let dir = tempdir().unwrap();
    let dest = dir.path().join("stage");
    success(stage(&dest, "1", &[fixture()]));
    for (path, mut bytes) in files(&dest) {
        let path = dest.join(path);
        bytes[0] ^= 1;
        fs::write(&path, &bytes).unwrap();
        rejected(verify(&dest, "150", "new"));
        bytes[0] ^= 1;
        fs::write(path, bytes).unwrap();
    }
    success(verify(&dest, "150", "new"));
    for dir in ["shards", "buckets"] {
        let extra = dest.join("catalog").join(dir).join("extra");
        fs::write(&extra, b"extra").unwrap();
        rejected(verify(&dest, "150", "new"));
        fs::remove_file(extra).unwrap();
    }
    success(verify(&dest, "150", "new"));
    // No standalone manifest signature remains to accept or ignore.
    fs::write(dest.join("catalog/manifest.sig"), [0; 64]).unwrap();
    rejected(verify(&dest, "150", "new"));
}

#[test]
fn refuse_invalid_stages_and_existing_destinations() {
    let dir = tempdir().unwrap();
    let dest = dir.path().join("stage");
    rejected(stage(&dest, "0", &[fixture()]));
    rejected(stage(&dest, "1", &[fixture(), fixture()]));
    assert!(!dest.exists());
    let checkpoint = success(stage(&dest, "1", &[fixture()]));
    rejected(stage(&dest, "2", &[fixture()]));
    assert_eq!(success(verify(&dest, "150", "new")), checkpoint);
}
