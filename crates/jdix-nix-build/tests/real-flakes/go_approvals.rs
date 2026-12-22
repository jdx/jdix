//! Read the reviewed Go approvals in `go-sums.tsv` and `go-modules.tsv`.
//!
//! Merging a row into either table is the approval. Nothing here reads a
//! checkout, so a project cannot approve its own modules.
use jdix_nix_build::PublicGoProxy;
use std::collections::BTreeSet;

pub(crate) const GO_SUMS: &str = include_str!("go-sums.tsv");
pub(crate) const GO_MODULES: &str = include_str!("go-modules.tsv");

/// What the tables approve for one pinned commit.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Approval<'a> {
    /// SHA-256 of the reviewed root `go.sum`.
    pub(crate) go_sum: [u8; 32],
    /// Reviewed module and version pairs that the root `go.sum` does not list.
    pub(crate) modules: Vec<(&'a str, &'a str)>,
}

/// Find the approval for exactly `commit`, or `None` if it has none.
///
/// Both tables are checked completely first, so a mistake in any row is an
/// error for every project instead of a silently missing approval.
pub(crate) fn approval<'a>(
    go_sums: &'a str,
    go_modules: &'a str,
    commit: &str,
) -> Result<Option<Approval<'a>>, String> {
    let mut found = None;
    let mut projects = BTreeSet::new();
    let (mut ids, mut commits) = (BTreeSet::new(), BTreeSet::new());
    for row in rows("go-sums.tsv", go_sums) {
        let (number, [id, project, pinned, digest]) = row?;
        let bad = |what: &str| format!("go-sums.tsv line {number}: {what}");
        if lower_hex::<20>(pinned).is_none() {
            return Err(bad("expected a full lowercase commit"));
        }
        let go_sum =
            lower_hex::<32>(digest).ok_or_else(|| bad("expected a lowercase SHA-256 digest"))?;
        if !ids.insert(id) || !commits.insert(pinned) {
            return Err(bad("duplicate project or commit"));
        }
        projects.insert((id, project, pinned));
        if pinned == commit {
            found = Some(Approval {
                go_sum,
                modules: Vec::new(),
            });
        }
    }
    let mut seen = BTreeSet::new();
    for row in rows("go-modules.tsv", go_modules) {
        let (number, [id, project, pinned, module, version]) = row?;
        let bad = |what: &str| format!("go-modules.tsv line {number}: {what}");
        if !projects.contains(&(id, project, pinned)) {
            return Err(bad("no go-sums.tsv row has this id, project and commit"));
        }
        PublicGoProxy::new([(module, version)]).map_err(|_| bad("invalid module or version"))?;
        if !seen.insert((pinned, module, version)) {
            return Err(bad("duplicate module"));
        }
        if let Some(found) = found.as_mut().filter(|_| pinned == commit) {
            found.modules.push((module, version));
        }
    }
    Ok(found)
}

/// The rows of a table with their line numbers. Every row has exactly `N`
/// tab-separated fields, none of them empty or padded.
fn rows<'a, const N: usize>(
    table: &'static str,
    text: &'a str,
) -> impl Iterator<Item = Result<(usize, [&'a str; N]), String>> {
    text.lines()
        .enumerate()
        .filter(|(_, line)| !line.is_empty() && !line.starts_with('#'))
        .map(move |(index, line)| {
            let number = index + 1;
            <[&str; N]>::try_from(line.split('\t').collect::<Vec<_>>())
                .ok()
                .filter(|fields| {
                    fields
                        .iter()
                        .all(|field| !field.is_empty() && field.trim() == *field)
                })
                .map(|fields| (number, fields))
                .ok_or_else(|| format!("{table} line {number}: expected {N} tab-separated fields"))
        })
}

fn lower_hex<const N: usize>(text: &str) -> Option<[u8; N]> {
    let digit = |byte: u8| match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    };
    let (pairs, []) = text.as_bytes().as_chunks::<2>() else {
        return None;
    };
    let bytes = pairs
        .iter()
        .map(|&[high, low]| Some(digit(high)? << 4 | digit(low)?))
        .collect::<Option<Vec<_>>>()?;
    bytes.try_into().ok()
}
