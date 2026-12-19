use mise_pkg_index::{Shard, feed::Snapshot};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn cli() -> Command {
    Command::new(env!("CARGO_BIN_EXE_mise-pkg-catalog"))
}

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/jq-1.8.2")
}

fn success(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn rejected(output: Output) {
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
}

fn sha(path: &Path) -> String {
    hex::encode(Sha256::digest(fs::read(path).unwrap()))
}

fn stage(root: &Path, sequence: &str, issued: &str) -> PathBuf {
    let dest = root.join(format!("{sequence}-{issued}"));
    success(
        stage_command(&dest, sequence, issued)
            .arg(fixture().join("resolution.json"))
            .output()
            .unwrap(),
    );
    dest
}

fn stage_command(dest: &Path, sequence: &str, issued: &str) -> Command {
    let (input, mut writer) = std::io::pipe().unwrap();
    writer.write_all(&[7; 32]).unwrap();
    drop(writer);
    let mut command = cli();
    command
        .arg("stage-install")
        .arg(dest)
        .args([sequence, issued, "200"])
        .arg(fixture().join("cache"))
        .stdin(input);
    command
}

fn promote(root: &Path, staged: &Path, now: &str, previous: &str) -> Output {
    promote_command(root, staged, now, previous)
        .arg(fixture().join("resolution.json"))
        .output()
        .unwrap()
}

fn promote_command(root: &Path, staged: &Path, now: &str, previous: &str) -> Command {
    let mut command = cli();
    command
        .arg("promote-install")
        .arg(root.join("out"))
        .arg(staged.join("catalog"))
        .arg(staged.join("public.key"))
        .args([now, previous])
        .arg(fixture().join("cache"))
        .arg(root);
    command
}

fn serving() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for entry in fs::read_dir(fixture().join("cache")).unwrap() {
        let entry = entry.unwrap();
        fs::copy(entry.path(), dir.path().join(entry.file_name())).unwrap();
    }
    dir
}

fn write_row(path: &Path, row: &Value) {
    fs::write(path, serde_json::to_vec(row).unwrap()).unwrap();
}

// Verify a staged catalog down to one shard: snapshot, root, bucket, shard.
fn open_shard(catalog: &Path, key: &[u8; 32], tool: &str, system: &str) -> Shard {
    let snapshot = Snapshot::verify(
        &fs::read(catalog.join("snapshot.json")).unwrap(),
        &fs::read(catalog.join("snapshot.sig"))
            .unwrap()
            .try_into()
            .unwrap(),
        key,
        150,
        None,
    )
    .unwrap();
    let index = snapshot
        .open_root(&fs::read(catalog.join("root.json")).unwrap())
        .unwrap();
    let bucket = catalog.join("buckets").join(index.bucket_sha256(tool));
    let bucket = index.open_bucket(tool, &fs::read(bucket).unwrap()).unwrap();
    let digest = bucket.digest(tool, system).unwrap().unwrap();
    bucket
        .open(
            tool,
            system,
            &fs::read(catalog.join("shards").join(digest)).unwrap(),
        )
        .unwrap()
}

#[test]
fn signed_preference_must_match_when_verifying_and_promoting() {
    let tmp = serving();
    let root = tmp.path();
    let staged = root.join("staged");
    let plain = root.join("plain.json");
    let marked = root.join("marked.json");
    let jq: Value =
        serde_json::from_slice(&fs::read(fixture().join("resolution.json")).unwrap()).unwrap();
    let mut edge = jq.clone();
    edge["version"] = json!("lts/edge");
    write_row(&plain, &jq);
    write_row(&marked, &json!({"preferred": edge}));
    let files = [&plain, &marked];
    let checkpoint = success(
        stage_command(&staged, "1", "100")
            .args(files)
            .output()
            .unwrap(),
    );
    let catalog = staged.join("catalog");
    let key_path = staged.join("public.key");
    let key = fs::read(&key_path).unwrap().try_into().unwrap();
    let shard = open_shard(&catalog, &key, "jq", "x86_64-linux");
    assert_eq!(
        shard.preferred_install().unwrap().resolution.version,
        "lts/edge"
    );
    assert!(shard.select_install("jq", ["1.8.2"], "bin").is_some());

    let verify = || {
        cli()
            .arg("verify-install")
            .arg(&catalog)
            .arg(&key_path)
            .args(["150", "new"])
            .arg(root)
            .args(files)
            .output()
            .unwrap()
    };
    let promote = || {
        promote_command(root, &staged, "150", "new")
            .args(files)
            .output()
            .unwrap()
    };
    assert_eq!(success(verify()), checkpoint);

    write_row(&marked, &edge);
    rejected(verify());
    rejected(promote());
    assert!(!root.join("out").exists());

    write_row(&plain, &json!({"preferred": jq}));
    rejected(verify());
    rejected(promote());
    assert!(!root.join("out").exists());

    write_row(&marked, &json!({"preferred": edge}));
    let duplicate = root.join("duplicate");
    let output = stage_command(&duplicate, "1", "100")
        .args(files)
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&output.stderr).contains("multiple preferred rows"));
    rejected(output);
    assert!(!duplicate.exists());

    write_row(&plain, &jq);
    assert_eq!(success(promote()), checkpoint);
}

#[test]
fn publish_last_retry_and_renew_without_changing_immutable_history() {
    let tmp = serving();
    let root = tmp.path();
    let first = stage(root, "1", "100");
    let second = stage(root, "2", "110");
    let feed = root.join("out/v1").join(sha(&first.join("public.key")));
    let channel = feed.join("stable.json");
    let one = success(promote(root, &first, "150", "new"));
    let pointer = fs::read(&channel).unwrap();
    let snapshot = feed
        .join("snapshots")
        .join(sha(&first.join("catalog/snapshot.json")));
    assert_eq!(
        fs::read(snapshot.join("snapshot.json")).unwrap(),
        fs::read(first.join("catalog/snapshot.json")).unwrap()
    );
    assert_eq!(success(promote(root, &first, "150", "new")), one);
    // Simulate interruption after partial upload of the renewal.
    let next = feed
        .join("snapshots")
        .join(sha(&second.join("catalog/snapshot.json")));
    fs::create_dir(&next).unwrap();
    fs::write(next.join("snapshot.sig"), [0; 64]).unwrap();
    rejected(promote(root, &second, "150", &one));
    assert_eq!(fs::read(&channel).unwrap(), pointer);
    assert_eq!(fs::read(next.join("snapshot.sig")).unwrap(), [0; 64]);
    fs::remove_file(next.join("snapshot.sig")).unwrap();
    let two = success(promote(root, &second, "150", &one));
    assert_eq!(success(promote(root, &second, "150", &one)), two);
    // Renewal reuses the unchanged root, buckets and shard.
    assert_eq!(fs::read_dir(feed.join("roots")).unwrap().count(), 1);
    assert_eq!(fs::read_dir(feed.join("buckets")).unwrap().count(), 2);
    assert_eq!(fs::read_dir(feed.join("shards")).unwrap().count(), 1);
    assert_eq!(fs::read_dir(feed.join("snapshots")).unwrap().count(), 2);
    let latest = fs::read(&channel).unwrap();
    assert_ne!(latest, pointer);
    let value: serde_json::Value = serde_json::from_slice(&latest).unwrap();
    assert_eq!(value["sequence"], 2);
    assert_eq!(value["snapshot_sha256"], sha(&next.join("snapshot.json")));
    rejected(promote(root, &first, "150", &two));
    rejected(promote(root, &first, "150", "new"));
    rejected(promote(root, &stage(root, "2", "120"), "150", &two));
    rejected(promote(root, &stage(root, "3", "130"), "150", &one));
    rejected(promote(root, &second, "200", &two));
    assert_eq!(fs::read(&channel).unwrap(), latest);
}

#[test]
fn reject_unverified_inputs_before_creating_the_feed() {
    let tmp = serving();
    let root = tmp.path();
    let staged = stage(root, "1", "100");
    rejected(promote(root, &staged, "99", "new"));
    let dep = root.join("042fq58lpkzcshky0g3ccyaw49q067q7.narinfo");
    let bytes = fs::read_to_string(&dep).unwrap();
    fs::write(&dep, bytes.replace("FileSize: 207492", "FileSize: 207493")).unwrap();
    rejected(promote(root, &staged, "150", "new"));
    fs::write(dep, bytes).unwrap();
    for name in ["snapshot.sig", "root.json"] {
        let path = staged.join("catalog").join(name);
        let bytes = fs::read(&path).unwrap();
        fs::write(&path, [0; 64]).unwrap();
        rejected(promote(root, &staged, "150", "new"));
        fs::write(path, bytes).unwrap();
    }
    let shard = fs::read_dir(staged.join("catalog/shards"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    fs::write(shard, b"[]").unwrap();
    rejected(promote(root, &staged, "150", "new"));
    assert!(!root.join("out").exists());
}

#[test]
fn recover_a_divergent_mirror_from_the_confirmed_remote_checkpoint() {
    let tmp = serving();
    let root = tmp.path();
    let first = stage(root, "1", "100");
    let remote = success(promote(root, &first, "150", "new"));
    let rejected_upload = stage(root, "2", "101");
    success(promote(root, &rejected_upload, "150", &remote));
    let replacement = stage(root, "3", "102");
    rejected(promote(root, &replacement, "150", &remote));

    let fresh = serving();
    let next = success(promote(fresh.path(), &replacement, "150", &remote));
    assert!(next.starts_with("3:"));
    rejected(promote(serving().path(), &first, "150", &next));

    let channel = fresh
        .path()
        .join("out/v1")
        .join(sha(&first.join("public.key")))
        .join("stable.json");
    fs::remove_file(channel).unwrap();
    rejected(promote(fresh.path(), &replacement, "150", &remote));
    rejected(promote(fresh.path(), &replacement, "150", "new"));
}
