use mise_pkg_index::tree::{self, BUCKETS};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::tempdir;

fn fixture() -> Value {
    serde_json::from_str(include_str!(
        "../../../tests/fixtures/jq-1.8.2/resolution.json"
    ))
    .unwrap()
}

// Canonical bytes for plain rows: field order follows the Resolution type.
fn canon(rows: &[&Value]) -> Vec<u8> {
    let rows: Vec<mise_pkg_index::Resolution> = rows
        .iter()
        .map(|row| serde_json::from_value((*row).clone()).unwrap())
        .collect();
    serde_json::to_vec(&rows).unwrap()
}

fn sha(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn run(command: &str, paths: &[&Path]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_mise-pkg-catalog"))
        .arg(command)
        .args(paths)
        .output()
        .unwrap()
}

fn success(output: Output) -> Vec<u8> {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn reject(output: Output, message: &str) {
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains(message), "{error}");
}

// A rows digest for descriptors whose trees fail before the array is checked.
const UNCHECKED: &str = "0000000000000000000000000000000000000000000000000000000000000000";

fn descriptor(root: &str, rows: &str, row_count: usize) -> Value {
    json!({
        "schema": "mise-pkg-approved-rows-v3",
        "sha256": root,
        "rows_sha256": rows,
        "row_count": row_count,
    })
}

fn write_json(path: &Path, value: &Value) {
    fs::write(path, serde_json::to_vec_pretty(value).unwrap()).unwrap();
}

fn object(dir: &Path, kind: &str, hash: &str) -> PathBuf {
    dir.join("rows").join(kind).join(format!("{hash}.json"))
}

fn put(dir: &Path, kind: &str, bytes: &[u8]) -> String {
    let hash = sha(bytes);
    let path = object(dir, kind, &hash);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
    hash
}

// Write any tree, valid or not: (bucket slot, tool name, tool object bytes).
fn write_tree(dir: &Path, tools: &[(usize, &str, Vec<u8>)]) -> String {
    let mut slots = vec![Vec::new(); BUCKETS];
    for (slot, tool, bytes) in tools {
        let hash = put(dir, "tools", bytes);
        slots[*slot].push(format!(r#"{{"tool":"{tool}","sha256":"{hash}"}}"#));
    }
    let buckets: Vec<String> = slots
        .iter()
        .map(|entries| {
            put(
                dir,
                "buckets",
                format!("[{}]", entries.join(",")).as_bytes(),
            )
        })
        .collect();
    let root = format!(
        r#"{{"format":"mise-pkg-approved-rows-v3","buckets":{}}}"#,
        serde_json::to_string(&buckets).unwrap()
    );
    put(dir, "roots", root.as_bytes())
}

fn files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    for kind in ["roots", "buckets", "tools"] {
        for entry in fs::read_dir(dir.join("rows").join(kind)).unwrap() {
            let path = entry.unwrap().path();
            out.insert(
                path.strip_prefix(dir).unwrap().to_owned(),
                fs::read(path).unwrap(),
            );
        }
    }
    out
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn bundles_and_verifies_order_independent_rows_at_absolute_paths() {
    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let input = root.join("approved rows.json");
    let dest = root.join("row bundle");
    let jq = fixture();
    let mut other = jq.clone();
    other["tool"] = json!("another-tool");
    write_json(&input, &json!([jq, other]));
    assert!(success(run("bundle-rows", &[&dest, &input])).is_empty());

    let review_path = dest.join("review.json");
    let review_bytes = fs::read(&review_path).unwrap();
    let review: Value = serde_json::from_slice(&review_bytes).unwrap();
    let digest = review["sha256"].as_str().unwrap();
    let rows_digest = review["rows_sha256"].as_str().unwrap();
    assert_eq!(review, descriptor(digest, rows_digest, 2));
    assert_eq!(
        sha(&fs::read(object(&dest, "roots", digest)).unwrap()),
        digest
    );
    assert_eq!(fs::read_dir(&dest).unwrap().count(), 2);
    assert_eq!(fs::read_dir(dest.join("rows/tools")).unwrap().count(), 2);
    // Two occupied buckets and the shared empty one.
    assert_eq!(fs::read_dir(dest.join("rows/buckets")).unwrap().count(), 3);
    let bytes = success(run("verify-rows", &[&review_path, &dest]));
    assert_eq!(sha(&bytes), rows_digest);
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap(),
        json!([other, jq])
    );
    // Each tool's object holds exactly its own canonical rows.
    let tool = canon(&[&jq]);
    assert_eq!(fs::read(object(&dest, "tools", &sha(&tool))).unwrap(), tool);

    write_json(&input, &json!([other, jq]));
    let reordered = root.join("reordered");
    success(run("bundle-rows", &[&reordered, &input]));
    assert_eq!(
        fs::read(reordered.join("review.json")).unwrap(),
        review_bytes
    );
    assert_eq!(files(&reordered), files(&dest));

    reject(run("bundle-rows", &[&dest, &input]), "File exists");
    assert_eq!(fs::read(&review_path).unwrap(), review_bytes);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_change_touches_only_its_tool_its_bucket_and_the_root() {
    let dir = tempdir().unwrap();
    let input = dir.path().join("approved.json");
    let jq = fixture();
    let mut other = jq.clone();
    other["tool"] = json!("another-tool");
    assert_ne!(tree::bucket("jq"), tree::bucket("another-tool"));
    write_json(&input, &json!([jq, other]));
    let before = dir.path().join("before");
    success(run("bundle-rows", &[&before, &input]));
    let mut updated = jq.clone();
    updated["version"] = json!("1.8.3");
    write_json(&input, &json!([{"preferred": updated}, jq, other]));
    let after = dir.path().join("after");
    success(run("bundle-rows", &[&after, &input]));

    let (before, after) = (files(&before), files(&after));
    let added: BTreeSet<_> = after
        .keys()
        .filter(|path| !before.contains_key(*path))
        .map(|path| path.parent().unwrap().file_name().unwrap().to_owned())
        .collect();
    let kinds: BTreeSet<_> = ["roots", "buckets", "tools"]
        .map(std::ffi::OsString::from)
        .into();
    assert_eq!(added, kinds);
    // One new object per level. The other tool and its bucket are reused.
    assert_eq!(before.len(), after.len());
    assert_eq!(after.keys().filter(|p| !before.contains_key(*p)).count(), 3);
}

#[test]
fn rejects_tampering_and_invalid_descriptors_without_output() {
    let dir = tempdir().unwrap();
    let review = dir.path().join("review.json");
    let objects = dir.path().join("objects");
    let tool = canon(&[&fixture()]);
    let root = write_tree(&objects, &[(tree::bucket("jq"), "jq", tool.clone())]);
    let valid = descriptor(&root, &sha(&tool), 1);
    write_json(&review, &valid);
    let tool_path = object(&objects, "tools", &sha(&tool));
    fs::write(&tool_path, b"[]").unwrap();
    reject(
        run("verify-rows", &[&review, &objects]),
        "tools object digest mismatch",
    );
    fs::write(&tool_path, &tool).unwrap();
    let bytes = success(run("verify-rows", &[&review, &objects]));
    assert_eq!(bytes, tool);

    let empty = object(&objects, "buckets", &sha(b"[]"));
    fs::remove_file(&empty).unwrap();
    reject(run("verify-rows", &[&review, &objects]), "No such file");
    fs::write(&empty, b"[]").unwrap();

    for (key, value, message) in [
        ("row_count", json!(2), "row count mismatch"),
        ("row_count", json!(0), "positive review row count"),
        ("row_count", json!(-1), "invalid value"),
        ("schema", json!("unknown"), "unknown approved row schema"),
        (
            "schema",
            json!("mise-pkg-approved-rows-v2"),
            "unknown approved row schema",
        ),
        (
            "schema",
            json!({"mise-pkg-approved-rows-v3": null}),
            "expected a string",
        ),
        ("sha256", json!("../stable"), "invalid approved row digest"),
        (
            "sha256",
            json!("A".repeat(64)),
            "invalid approved row digest",
        ),
        ("sha256", json!(sha(b"stale")), "No such file"),
        ("rows_sha256", json!("short"), "invalid approved row digest"),
        (
            "rows_sha256",
            json!(sha(b"stale")),
            "do not match the reviewed array digest",
        ),
        ("unexpected", json!(true), "unknown field"),
    ] {
        let mut invalid = valid.clone();
        invalid[key] = value;
        write_json(&review, &invalid);
        reject(run("verify-rows", &[&review, &objects]), message);
    }
    fs::write(
        &review,
        format!(
            "{{\"schema\":\"mise-pkg-approved-rows-v3\",\"sha256\":\"{root}\",\"rows_sha256\":\"{UNCHECKED}\",\"row_count\":1,\"row_count\":1}}"
        ),
    )
    .unwrap();
    reject(run("verify-rows", &[&review, &objects]), "duplicate field");
}

#[cfg(target_os = "linux")]
#[test]
fn verified_rows_fail_if_stdout_cannot_be_flushed() {
    let dir = tempdir().unwrap();
    let review = dir.path().join("review.json");
    let tool = canon(&[&fixture()]);
    let root = write_tree(dir.path(), &[(tree::bucket("jq"), "jq", tool.clone())]);
    write_json(&review, &descriptor(&root, &sha(&tool), 1));
    let sink = fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_mise-pkg-catalog"))
        .arg("verify-rows")
        .arg(review)
        .arg(dir.path())
        .stdout(sink)
        .output()
        .unwrap();
    reject(result, "os error 28");
}

#[test]
fn rejects_malformed_noncanonical_misplaced_and_invalid_rows() {
    let jq = fixture();
    let mut invalid_path = jq.clone();
    invalid_path["store_path"] = json!("/tmp/unverified");
    let mut unknown_field = jq.clone();
    unknown_field["extra"] = json!(1);
    let mut other_system = jq.clone();
    other_system["system"] = json!("aarch64-darwin");
    let mut another = jq.clone();
    another["tool"] = json!("another-tool");
    let compact = |value: Value| serde_json::to_vec(&value).unwrap();
    let home = tree::bucket("jq");
    let away = (home + 1) % BUCKETS;
    for (tools, count, message) in [
        (vec![(home, "jq", b"[".to_vec())], 1, "EOF"),
        (
            vec![(home, "jq", serde_json::to_vec_pretty(&json!([jq])).unwrap())],
            1,
            "not canonical",
        ),
        (
            vec![(home, "jq", canon(&[&jq, &other_system]))],
            2,
            "not canonical",
        ),
        // A tool listed in another tool's bucket.
        (
            vec![(away, "jq", canon(&[&jq]))],
            1,
            "entry outside its bucket",
        ),
        // A tool object that carries another tool's rows.
        (
            vec![(home, "jq", canon(&[&jq, &another]))],
            2,
            "do not match their tool",
        ),
        (vec![(home, "jq", compact(json!([])))], 0, "positive"),
        (
            vec![(home, "jq", compact(json!([invalid_path])))],
            1,
            "invalid or ambiguous resolution",
        ),
        (
            vec![(home, "jq", compact(json!([unknown_field])))],
            1,
            "a resolution or a preferred resolution marker",
        ),
        (
            vec![(home, "jq", compact(json!([jq, jq])))],
            2,
            "invalid or ambiguous resolution",
        ),
        // The same tool twice in its bucket.
        (
            vec![(home, "jq", canon(&[&jq])), (home, "jq", canon(&[&jq]))],
            2,
            "entry outside its bucket",
        ),
    ] {
        let dir = tempdir().unwrap();
        let review = dir.path().join("review.json");
        let root = write_tree(dir.path(), &tools);
        write_json(&review, &descriptor(&root, UNCHECKED, count));
        reject(run("verify-rows", &[&review, dir.path()]), message);
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn requires_one_reviewed_preference_for_multiple_outputs_or_versions() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let approved = root.join("approved.json");
    let dest = root.join("bundle");
    let jq = fixture();
    let mut history = jq.clone();
    history["version"] = json!("previous-release");
    let preferred = json!({"preferred": jq});
    for rows in [
        json!([jq, history]),
        json!([preferred, {"preferred": history}]),
    ] {
        write_json(&approved, &rows);
        reject(
            run("bundle-rows", &[&dest, &approved]),
            "expected one preferred row",
        );
        assert!(!dest.exists());
    }
    write_json(&approved, &json!([history, preferred]));
    success(run("bundle-rows", &[&dest, &approved]));
    let review_path = dest.join("review.json");
    let bytes = success(run("verify-rows", &[&review_path, &dest]));
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap(),
        json!([preferred, history])
    );

    let invalid = dir.path().join("invalid");
    let tool = canon(&[&jq, &history]);
    let digest = write_tree(&invalid, &[(tree::bucket("jq"), "jq", tool)]);
    write_json(&review_path, &descriptor(&digest, UNCHECKED, 2));
    reject(
        run("verify-rows", &[&review_path, &invalid]),
        "expected one preferred row",
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn rejects_empty_and_duplicate_approvals_before_creating_a_bundle() {
    let dir = tempdir().unwrap();
    let approved = dir.path().join("approved.json");
    let dest = dir.path().join("bundle");
    for (rows, message) in [
        (json!([]), "expected at least one approved row"),
        (
            json!([fixture(), fixture()]),
            "invalid or ambiguous resolution",
        ),
    ] {
        write_json(&approved, &rows);
        reject(run("bundle-rows", &[&dest, &approved]), message);
        assert!(!dest.exists());
    }
}

#[test]
fn limits_the_canonical_array_to_what_discovery_reads() {
    let dir = tempdir().unwrap();
    let review = dir.path().join("review.json");
    let row = fixture();
    let count = (16 << 20) / canon(&[&row]).len() + 1;
    let mut tools: Vec<String> = (0..count).map(|i| format!("tool-{i:06}")).collect();
    tools.sort();
    let rows: Vec<Value> = tools
        .iter()
        .map(|tool| {
            let mut row = row.clone();
            row["tool"] = json!(tool);
            row
        })
        .collect();

    // Verification refuses a tree whose array is just over the limit.
    let entries: Vec<(usize, &str, Vec<u8>)> = tools
        .iter()
        .zip(&rows)
        .map(|(tool, row)| (tree::bucket(tool), tool.as_str(), canon(&[row])))
        .collect();
    let root = write_tree(dir.path(), &entries);
    write_json(&review, &descriptor(&root, UNCHECKED, count));
    reject(
        run("verify-rows", &[&review, dir.path()]),
        "approved rows exceed 16777216 bytes",
    );

    // Bundling accepts a pretty-printed input above the limit when its
    // canonical array fits, and refuses one whose canonical array does not.
    let input = dir.path().join("pretty.json");
    let mut half = serde_json::to_vec_pretty(&rows[..count / 2]).unwrap();
    half.resize(half.len().max(17 << 20), b' ');
    fs::write(&input, &half).unwrap();
    success(run("bundle-rows", &[&dir.path().join("fits"), &input]));
    fs::write(&input, serde_json::to_vec(&rows).unwrap()).unwrap();
    reject(
        run("bundle-rows", &[&dir.path().join("too-large"), &input]),
        "approved rows exceed 16777216 bytes",
    );
}
