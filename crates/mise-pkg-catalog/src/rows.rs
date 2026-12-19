//! Approved rows as a content-addressed tree: one canonical object per tool,
//! listed by digest in 256 buckets under a root. Git keeps only the root
//! digest and row count, so an approval changes only the objects of the
//! tools it touches, their buckets and the root.

use crate::{InputRow, Result, digest, persist_directory, read};
use mise_pkg_index::{
    check_resolutions,
    tree::{self, BUCKET_LIMIT, ROOT_LIMIT},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

const REVIEW_LIMIT: u64 = 4096;
const SCHEMA: &str = "mise-pkg-approved-rows-v3";
/// Size limit for one tool's rows across every system.
const TOOL_LIMIT: usize = 1 << 20;
/// Size limit for the full canonical array that verification returns.
/// Discovery reads the approved array with the same limit, so a larger
/// approval would stop it.
const APPROVED_LIMIT: u64 = 16 << 20;
/// Size limit for a bundling input, which may be pretty-printed.
const INPUT_LIMIT: u64 = 256 << 20;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Review {
    schema: String,
    /// The tree root.
    sha256: String,
    /// The canonical array of every row, which discovery uses as the approval.
    rows_sha256: String,
    row_count: usize,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Tool {
    tool: String,
    sha256: String,
}

fn valid_digest(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

impl tree::Entry for Tool {
    fn tool(&self) -> &str {
        &self.tool
    }

    fn key(&self) -> (&str, &str) {
        (&self.tool, "")
    }

    // Row validation covers the name. The entry must still name an object.
    fn valid(&self) -> bool {
        !self.tool.is_empty() && valid_digest(&self.sha256)
    }
}

/// The object key below a bundle or fetch directory, and below the R2 origin.
fn object(kind: &str, hash: &str) -> PathBuf {
    Path::new("rows").join(kind).join(format!("{hash}.json"))
}

struct Bundle {
    root: Vec<u8>,
    buckets: BTreeMap<String, Vec<u8>>,
    tools: BTreeMap<String, Vec<u8>>,
    rows: Vec<InputRow>,
    flat: Vec<u8>,
}

fn key(row: &InputRow) -> (&str, &str, &str, &str, &str) {
    let row = row.resolution();
    (&row.tool, &row.system, &row.attr, &row.version, &row.output)
}

// Sort, validate and encode every level. Any permutation of the same rows
// gives byte-identical objects.
fn canonical(mut rows: Vec<InputRow>) -> Result<Bundle> {
    if rows.is_empty() {
        return Err("expected at least one approved row".into());
    }
    rows.sort_unstable_by(|a, b| key(a).cmp(&key(b)));
    // The index validator checks resolution fields and uniqueness per shard.
    check_resolutions(rows.iter().map(InputRow::resolution))?;
    let mut groups = BTreeMap::new();
    for row in &rows {
        let resolution = row.resolution();
        let (count, preferred) = groups
            .entry((&resolution.tool, &resolution.system))
            .or_insert((0, 0));
        *count += 1;
        *preferred += usize::from(matches!(row, InputRow::Preferred { .. }));
    }
    for ((tool, system), (count, preferred)) in groups {
        if preferred > 1 || (count > 1 && preferred == 0) {
            return Err(format!("expected one preferred row for {tool} on {system}").into());
        }
    }
    let mut tools = BTreeMap::new();
    let mut entries = Vec::new();
    for group in rows.chunk_by(|a, b| a.resolution().tool == b.resolution().tool) {
        let tool = &group[0].resolution().tool;
        let bytes = serde_json::to_vec(group)?;
        if bytes.len() > TOOL_LIMIT {
            return Err(format!("approved rows for {tool} exceed {TOOL_LIMIT} bytes").into());
        }
        let sha256 = digest(&bytes);
        entries.push(Tool {
            tool: tool.clone(),
            sha256: sha256.clone(),
        });
        tools.insert(sha256, bytes);
    }
    let tree::Tree { root, buckets } = tree::encode(SCHEMA, entries)?;
    let flat = serde_json::to_vec(&rows)?;
    if flat.len() as u64 > APPROVED_LIMIT {
        return Err(format!("approved rows exceed {APPROVED_LIMIT} bytes").into());
    }
    Ok(Bundle {
        root,
        buckets,
        tools,
        rows,
        flat,
    })
}

pub(super) fn bundle(dest: &Path, approved: &Path) -> Result<()> {
    let rows: Vec<InputRow> = serde_json::from_slice(&read(approved, INPUT_LIMIT)?)?;
    let bundle = canonical(rows)?;
    let review = Review {
        schema: SCHEMA.into(),
        sha256: digest(&bundle.root),
        rows_sha256: digest(&bundle.flat),
        row_count: bundle.rows.len(),
    };
    let parent = dest.parent().ok_or("invalid destination")?;
    let staged = tempfile::tempdir_in(parent)?;
    for (kind, objects) in [
        (
            "roots",
            BTreeMap::from([(review.sha256.clone(), bundle.root)]),
        ),
        ("buckets", bundle.buckets),
        ("tools", bundle.tools),
    ] {
        fs::create_dir_all(staged.path().join("rows").join(kind))?;
        for (hash, bytes) in objects {
            fs::write(staged.path().join(object(kind, &hash)), bytes)?;
        }
    }
    let mut descriptor = serde_json::to_vec_pretty(&review)?;
    descriptor.push(b'\n');
    fs::write(staged.path().join("review.json"), descriptor)?;
    persist_directory(staged, dest)?;
    Ok(())
}

fn hashed(objects: &Path, kind: &str, hash: &str, limit: usize) -> Result<Vec<u8>> {
    let bytes = read(&objects.join(object(kind, hash)), limit as u64)?;
    if digest(&bytes) != hash {
        return Err(format!("approved row {kind} object digest mismatch").into());
    }
    Ok(bytes)
}

/// Verify the whole tree in `objects` against a trusted review descriptor.
/// Return the canonical array of every approved row, sorted by tool, system,
/// attribute, version and output.
pub(super) fn verify(review: &Path, objects: &Path) -> Result<Vec<u8>> {
    let review: Review = serde_json::from_slice(&read(review, REVIEW_LIMIT)?)?;
    if review.schema != SCHEMA {
        return Err("unknown approved row schema".into());
    }
    if review.row_count == 0 {
        return Err("expected a positive review row count".into());
    }
    if !valid_digest(&review.sha256) || !valid_digest(&review.rows_sha256) {
        return Err("invalid approved row digest".into());
    }
    let root = hashed(objects, "roots", &review.sha256, ROOT_LIMIT)?;
    let index = tree::Root::open(&root, &review.sha256, SCHEMA)?;
    let mut rows = Vec::new();
    for (slot, hash) in index.buckets().iter().enumerate() {
        let bytes = hashed(objects, "buckets", hash, BUCKET_LIMIT)?;
        for entry in index.open_bucket::<Tool>(slot, &bytes)? {
            let bytes = hashed(objects, "tools", &entry.sha256, TOOL_LIMIT)?;
            let group: Vec<InputRow> = serde_json::from_slice(&bytes)?;
            if group.is_empty() || group.iter().any(|r| r.resolution().tool != entry.tool) {
                return Err(format!("approved rows do not match their tool {}", entry.tool).into());
            }
            rows.extend(group);
        }
    }
    if rows.len() != review.row_count {
        return Err("approved row count mismatch".into());
    }
    // Rebuilding the same root proves every object is canonical.
    let bundle = canonical(rows)?;
    if bundle.root != root {
        return Err("approved row tree is not canonical".into());
    }
    if digest(&bundle.flat) != review.rows_sha256 {
        return Err("approved rows do not match the reviewed array digest".into());
    }
    Ok(bundle.flat)
}
