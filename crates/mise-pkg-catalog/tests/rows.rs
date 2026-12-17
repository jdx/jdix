use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use tempfile::tempdir;

fn fixture() -> Value {
    serde_json::from_str(include_str!(
        "../../../tests/fixtures/jq-1.8.2/resolution.json"
    ))
    .unwrap()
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

fn descriptor(bytes: &[u8], row_count: usize) -> Value {
    json!({
        "schema": "mise-pkg-approved-rows-v1",
        "sha256": hex::encode(Sha256::digest(bytes)),
        "row_count": row_count,
    })
}

fn write_json(path: &Path, value: &Value) {
    fs::write(path, serde_json::to_vec_pretty(value).unwrap()).unwrap();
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
    let object_path = |path: &Path| {
        path.join("rows")
            .join(format!("{}.json", review["sha256"].as_str().unwrap()))
    };
    let object = object_path(&dest);
    let bytes = fs::read(&object).unwrap();
    assert_eq!(review, descriptor(&bytes, 2));
    assert_eq!(fs::read_dir(&dest).unwrap().count(), 2);
    assert_eq!(fs::read_dir(dest.join("rows")).unwrap().count(), 1);
    assert_eq!(success(run("verify-rows", &[&review_path, &object])), bytes);
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap(),
        json!([other, jq])
    );

    write_json(&input, &json!([other, jq]));
    let reordered = root.join("reordered");
    success(run("bundle-rows", &[&reordered, &input]));
    assert_eq!(
        fs::read(reordered.join("review.json")).unwrap(),
        review_bytes
    );
    assert_eq!(fs::read(object_path(&reordered)).unwrap(), bytes);

    reject(run("bundle-rows", &[&dest, &input]), "File exists");
    assert_eq!(fs::read(&review_path).unwrap(), review_bytes);
}

#[test]
fn rejects_tampering_and_invalid_descriptors_without_output() {
    let dir = tempdir().unwrap();
    let review = dir.path().join("review.json");
    let object = dir.path().join("object.json");
    let row: mise_pkg_index::Resolution = serde_json::from_value(fixture()).unwrap();
    let bytes = serde_json::to_vec(&[row]).unwrap();
    let valid = descriptor(&bytes, 1);
    write_json(&review, &valid);
    fs::write(&object, b"[]").unwrap();
    reject(
        run("verify-rows", &[&review, &object]),
        "object digest mismatch",
    );
    fs::write(&object, &bytes).unwrap();
    assert_eq!(success(run("verify-rows", &[&review, &object])), bytes);

    for (key, value, message) in [
        ("row_count", json!(2), "row count mismatch"),
        ("row_count", json!(0), "positive review row count"),
        ("row_count", json!(-1), "invalid value"),
        ("schema", json!("unknown"), "unknown approved row schema"),
        (
            "schema",
            json!({"mise-pkg-approved-rows-v1": null}),
            "expected a string",
        ),
        (
            "sha256",
            json!("not-a-digest"),
            "invalid approved row digest",
        ),
        (
            "sha256",
            json!("A".repeat(64)),
            "invalid approved row digest",
        ),
        ("unexpected", json!(true), "unknown field"),
    ] {
        let mut invalid = valid.clone();
        invalid[key] = value;
        write_json(&review, &invalid);
        reject(run("verify-rows", &[&review, &object]), message);
    }
    fs::write(
        &review,
        format!(
            "{{\"schema\":\"mise-pkg-approved-rows-v1\",\"sha256\":{},\"row_count\":1,\"row_count\":1}}",
            valid["sha256"]
        ),
    )
    .unwrap();
    reject(run("verify-rows", &[&review, &object]), "duplicate field");
}

#[cfg(target_os = "linux")]
#[test]
fn verified_rows_fail_if_stdout_cannot_be_flushed() {
    let dir = tempdir().unwrap();
    let review = dir.path().join("review.json");
    let object = dir.path().join("object.json");
    let row: mise_pkg_index::Resolution = serde_json::from_value(fixture()).unwrap();
    let bytes = serde_json::to_vec(&[row]).unwrap();
    write_json(&review, &descriptor(&bytes, 1));
    fs::write(&object, &bytes).unwrap();
    let sink = fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_mise-pkg-catalog"))
        .arg("verify-rows")
        .arg(review)
        .arg(object)
        .stdout(sink)
        .output()
        .unwrap();
    reject(result, "os error 28");
}

#[test]
fn rejects_malformed_noncanonical_and_invalid_index_rows() {
    let dir = tempdir().unwrap();
    let review = dir.path().join("review.json");
    let object = dir.path().join("object.json");
    let jq = fixture();
    let mut invalid_path = jq.clone();
    invalid_path["store_path"] = json!("/tmp/unverified");
    let mut unknown_field = jq.clone();
    unknown_field["extra"] = json!(1);
    let row: mise_pkg_index::Resolution = serde_json::from_value(jq.clone()).unwrap();
    let mut earlier = row.clone();
    earlier.tool = "another-tool".into();
    for (rows, count, message) in [
        (b"[".to_vec(), 1, "EOF"),
        (
            serde_json::to_vec_pretty(std::slice::from_ref(&jq)).unwrap(),
            1,
            "not canonical",
        ),
        (
            serde_json::to_vec(&[row, earlier]).unwrap(),
            2,
            "not canonical",
        ),
        (
            serde_json::to_vec(&[invalid_path]).unwrap(),
            1,
            "invalid or ambiguous resolution",
        ),
        (
            serde_json::to_vec(&[unknown_field]).unwrap(),
            1,
            "a resolution or a preferred resolution marker",
        ),
        (
            serde_json::to_vec(&[jq.clone(), jq]).unwrap(),
            2,
            "invalid or ambiguous resolution",
        ),
    ] {
        fs::write(&object, &rows).unwrap();
        write_json(&review, &descriptor(&rows, count));
        reject(run("verify-rows", &[&review, &object]), message);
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
    let review: Value = serde_json::from_slice(&fs::read(&review_path).unwrap()).unwrap();
    assert_eq!(review["schema"], "mise-pkg-approved-rows-v2");
    let object_path = dest
        .join("rows")
        .join(format!("{}.json", review["sha256"].as_str().unwrap()));
    let bytes = success(run("verify-rows", &[&review_path, &object_path]));
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap(),
        json!([preferred, history])
    );
    write_json(&review_path, &descriptor(&bytes, 2));
    reject(
        run("verify-rows", &[&review_path, &object_path]),
        "approved row schema does not match its contents",
    );
    let plain: mise_pkg_index::Resolution = serde_json::from_value(jq.clone()).unwrap();
    let plain = serde_json::to_vec(&[plain]).unwrap();
    let mut wrong_schema = descriptor(&plain, 1);
    wrong_schema["schema"] = json!("mise-pkg-approved-rows-v2");
    fs::write(&object_path, &plain).unwrap();
    write_json(&review_path, &wrong_schema);
    reject(
        run("verify-rows", &[&review_path, &object_path]),
        "approved row schema does not match its contents",
    );

    let invalid = serde_json::to_vec(&json!([jq, history])).unwrap();
    fs::write(&object_path, &invalid).unwrap();
    write_json(&review_path, &descriptor(&invalid, 2));
    reject(
        run("verify-rows", &[&review_path, &object_path]),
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
