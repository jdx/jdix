use crate::{LIMIT, Result, digest, persist_directory, read};
use mise_pkg_index::{Resolution, generate};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

const REVIEW_LIMIT: u64 = 4096;
const SCHEMA: &str = "mise-pkg-approved-rows-v1";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Review {
    schema: String,
    sha256: String,
    row_count: usize,
}

fn key(row: &Resolution) -> (&str, &str, &str, &str, &str) {
    (&row.tool, &row.system, &row.attr, &row.version, &row.output)
}

fn canonical_rows(mut rows: Vec<Resolution>) -> Result<Vec<u8>> {
    if rows.is_empty() {
        return Err("expected at least one approved row".into());
    }
    rows.sort_unstable_by(|a, b| key(a).cmp(&key(b)));
    let bytes = serde_json::to_vec(&rows)?;
    if bytes.len() as u64 > LIMIT {
        return Err(format!("canonical rows exceed {LIMIT} bytes").into());
    }
    // The index validator checks resolution fields and uniqueness per shard.
    generate(rows)?;
    Ok(bytes)
}

pub(super) fn bundle(dest: &Path, approved: &Path) -> Result<()> {
    let rows: Vec<Resolution> = serde_json::from_slice(&read(approved, LIMIT)?)?;
    let row_count = rows.len();
    let bytes = canonical_rows(rows)?;
    let review = Review {
        schema: SCHEMA.into(),
        sha256: digest(&bytes),
        row_count,
    };
    let parent = dest.parent().ok_or("invalid destination")?;
    let staged = tempfile::tempdir_in(parent)?;
    let objects = staged.path().join("rows");
    fs::create_dir(&objects)?;
    fs::write(objects.join(format!("{}.json", review.sha256)), bytes)?;
    let mut descriptor = serde_json::to_vec_pretty(&review)?;
    descriptor.push(b'\n');
    fs::write(staged.path().join("review.json"), descriptor)?;
    persist_directory(staged, dest)?;
    Ok(())
}

pub(super) fn verify(review: &Path, object: &Path) -> Result<Vec<u8>> {
    let review: Review = serde_json::from_slice(&read(review, REVIEW_LIMIT)?)?;
    if review.schema != SCHEMA {
        return Err("unknown approved row schema".into());
    }
    if review.row_count == 0 {
        return Err("expected a positive review row count".into());
    }
    if review.sha256.len() != 64
        || !review
            .sha256
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err("invalid approved row digest".into());
    }
    let bytes = read(object, LIMIT)?;
    if digest(&bytes) != review.sha256 {
        return Err("approved row object digest mismatch".into());
    }
    let rows: Vec<Resolution> = serde_json::from_slice(&bytes)?;
    if rows.len() != review.row_count {
        return Err("approved row count mismatch".into());
    }
    if canonical_rows(rows)? != bytes {
        return Err("approved row object is not canonical".into());
    }
    Ok(bytes)
}
