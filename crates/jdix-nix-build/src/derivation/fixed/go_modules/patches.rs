//! The `patches` of a package, which stdenv applies to the unpacked source before
//! Go runs, so they can change `go.mod`, `go.sum` and imports.
//!
//! No tool runs for this. It takes unified diffs, see
//! <https://www.gnu.org/software/diffutils/manual/html_node/Detailed-Unified.html>,
//! whose lines are all in the file, if at another place. What does not fit, or is
//! something else, leaves its file as it is, and the hash of the output tells
//! whether that matters.

use super::budget::{Budget, STEP};
use super::tree::{Directory, Kind, Tree};
use super::walk::{self, Place};
use super::{GoModules, Stop};
use crate::derivation::fixed::fetchpatch::{MAX_PATCH, Section, parse_unified_sections};
use crate::derivation::store::Pool;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read};
use std::path::Path;
use std::rc::Rc;

/// The changed files by their paths in the source.
#[derive(Debug, Default)]
pub(super) struct Patched {
    /// `None` for one that is gone.
    files: BTreeMap<String, Option<Vec<u8>>>,
    /// Whether something was left out.
    pub(super) partial: bool,
}

/// Why a patch or a part of it is left out.
struct Skip;

/// The result of all patches of `modules`. `source` is what is unpacked.
pub(super) fn apply(modules: &GoModules, source: &Path, pool: &Pool) -> Result<Patched, Stop> {
    let mut texts = Vec::new();
    let mut left = MAX_PATCH;
    let mut partial = false;
    for patch in &modules.patches {
        let text = pool
            .get(&patch.name)
            .and_then(|object| read(&object.path, &mut left).ok());
        partial |= text.is_none();
        texts.extend(text);
    }
    let mut patched = apply_texts(source, &modules.patch_dir, &texts)?;
    patched.partial |= partial;
    Ok(patched)
}

fn read(path: &Path, left: &mut u64) -> io::Result<Vec<u8>> {
    if !path.symlink_metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut text = Vec::new();
    fs::File::open(path)?
        .take(*left + 1)
        .read_to_end(&mut text)?;
    *left = left
        .checked_sub(text.len() as u64)
        .ok_or(io::ErrorKind::FileTooLarge)?;
    Ok(text)
}

/// Apply the patches in `dir` of `source`.
pub(super) fn apply_texts(source: &Path, dir: &str, texts: &[Vec<u8>]) -> Result<Patched, Stop> {
    let mut patched = Patched::default();
    if texts.is_empty() {
        return Ok(patched);
    }
    let budget = Rc::new(Budget::new());
    let Some(tree) = Directory::new(source, "", &budget)? else {
        return Ok(patched);
    };
    let tree = Tree::Directory(tree);
    // Files with a part that was left out stay as they are.
    let mut skipped = BTreeSet::new();
    for text in texts {
        let lines: Vec<_> = text.split_inclusive(|b| *b == b'\n').collect();
        let sections = match parse_unified_sections(&lines) {
            Ok(sections) if !sections.is_empty() && !has_other_changes(&lines) => sections,
            _ => {
                patched.partial = true;
                continue;
            }
        };
        for section in &sections {
            let paths = [section.old_path, section.new_path];
            let used = paths.into_iter().filter(|path| *path != b"/dev/null");
            let mut names: Vec<_> = used.map(name).collect();
            names.dedup();
            let [Some(name)] = names[..] else {
                // GNU patch chooses one of two, or refuses the path.
                patched.partial = true;
                let names = names.iter().flatten();
                skipped.extend(names.map(|name| super::embed::join(dir, name)));
                continue;
            };
            let path = super::embed::join(dir, name);
            if skipped.contains(&path) {
                continue;
            }
            let old = match patched.files.get(&path) {
                Some(contents) => Ok(contents.clone()),
                None => original(source, &tree, &path, &budget),
            };
            let new = old.and_then(|old| change(old, section, &budget));
            if let Ok(new) = new {
                let size = new.as_ref().map_or(0, Vec::len);
                if budget.keep(1, path.len() + size).is_ok() {
                    patched.files.insert(path, new);
                    continue;
                }
            }
            patched.partial = true;
            patched.files.remove(&path);
            skipped.insert(path);
        }
    }
    Ok(patched)
}

/// Whether Git's headers have a change that no line of a file shows.
fn has_other_changes(lines: &[&[u8]]) -> bool {
    const HEADERS: [&[u8]; 4] = [
        b"rename from ",
        b"copy from ",
        b"GIT binary patch",
        b"Binary files ",
    ];
    // A line of a file has a sign or a space before it.
    lines
        .iter()
        .any(|line| HEADERS.iter().any(|header| line.starts_with(header)))
}

/// The path with `-p1`, or `None` for one that is not used.
fn name(path: &[u8]) -> Option<&str> {
    let path = std::str::from_utf8(path).ok()?;
    let (_, name) = path.split_once('/').filter(|_| !path.starts_with('/'))?;
    let good = |part: &str| !matches!(part, "" | "." | "..");
    (!name.contains(['"', '\\']) && name.split('/').all(good)).then_some(name)
}

/// What the file has before the patches, or `None` if there is nothing. As in GNU
/// patch, no part of the path may be a link.
fn original(
    source: &Path,
    tree: &Tree,
    path: &str,
    budget: &Budget,
) -> Result<Option<Vec<u8>>, Skip> {
    let mut place = walk::find(source, b"", "", budget).map_err(|_| Skip)?;
    let mut parts = path.split('/').peekable();
    let mut at = String::new();
    while let Some(part) = parts.next() {
        let kind = match &place {
            Some(place) => place.kind(part).map_err(|_| Skip)?,
            None => None,
        };
        at = super::embed::join(&at, part);
        match (kind, parts.peek()) {
            (None, _) => return Ok(None),
            (Some(Kind::Directory), Some(_)) => {
                place = walk::find(source, b"", &at, budget).map_err(|_| Skip)?;
                if !matches!(place, Some(Place::Directory(..))) {
                    return Err(Skip);
                }
            }
            (Some(Kind::File), None) => return tree.read(path).map(Some).map_err(|_| Skip),
            _ => return Err(Skip),
        }
    }
    Err(Skip)
}

/// One hunk: the lines that have to be there, and what replaces them.
struct Change<'a> {
    /// The first line of `old`, or the one before the new lines, from 1.
    start: usize,
    old: Vec<&'a [u8]>,
    new: Vec<&'a [u8]>,
    /// Lines that stay, at the start and at the end.
    context: (usize, usize),
}

impl<'a> Change<'a> {
    fn new(header: &[u8], lines: &[&'a [u8]]) -> Option<Self> {
        let header = std::str::from_utf8(header).ok()?;
        let start = header.strip_prefix("@@ -")?.split([',', ' ']).next()?;
        let (mut old, mut new) = (Vec::new(), Vec::new());
        for (at, line) in lines.iter().enumerate() {
            if line.starts_with(b"\\") {
                continue;
            }
            let (sign, mut text) = match line {
                [b' ' | b'-' | b'+', text @ ..] => (line[0], text),
                // An empty line whose space is gone.
                _ => (b' ', *line),
            };
            if lines
                .get(at + 1)
                .is_some_and(|next| next.starts_with(b"\\"))
            {
                text = text.strip_suffix(b"\n").unwrap_or(text);
            }
            if sign != b'+' {
                old.push(text);
            }
            if sign != b'-' {
                new.push(text);
            }
        }
        let is_context = |line: &&&[u8]| !matches!(line.first(), Some(b'-' | b'+'));
        let lines = || lines.iter().filter(|line| !line.starts_with(b"\\"));
        let before = lines().take_while(is_context).count();
        let after = lines().rev().take_while(is_context).count();
        Some(Self {
            start: start.parse().ok()?,
            old,
            new,
            context: (before, after),
        })
    }
}

/// Change a file, which can come to be or go.
fn change(
    old: Option<Vec<u8>>,
    section: &Section<'_>,
    budget: &Budget,
) -> Result<Option<Vec<u8>>, Skip> {
    let changes = section
        .hunks
        .iter()
        .map(|hunk| Change::new(&hunk.header, &hunk.lines))
        .collect::<Option<Vec<_>>>()
        .ok_or(Skip)?;
    let creates = matches!(&changes[..], [only] if only.start == 0 && only.old.is_empty());
    if (old.is_none() && !creates) || (old.is_some() && section.old_path == b"/dev/null") {
        return Err(Skip);
    }
    let text = old.unwrap_or_default();
    let lines: Vec<_> = text.split_inclusive(|b| *b == b'\n').collect();
    let mut result = Vec::with_capacity(text.len());
    // Up to where the file is done, and how far the last hunk was from its place.
    let (mut done, mut offset) = (0, 0_isize);
    for change in &changes {
        let named = change.start - usize::from(!change.old.is_empty() && change.start > 0);
        let expected = named.saturating_add_signed(offset);
        let at = find(&lines, change, done, expected, budget)?;
        offset = at as isize - named as isize;
        append(&mut result, &lines[done..at])?;
        append(&mut result, &change.new)?;
        done = at + change.old.len();
    }
    append(&mut result, &lines[done..])?;
    let removes = section.new_path == b"/dev/null";
    if removes && !result.is_empty() {
        return Err(Skip);
    }
    Ok((!removes).then_some(result))
}

/// Add lines, but not to one without an end, which only the last can be.
fn append(text: &mut Vec<u8>, lines: &[&[u8]]) -> Result<(), Skip> {
    if !lines.is_empty() && !text.is_empty() && !text.ends_with(b"\n") {
        return Err(Skip);
    }
    text.extend(lines.concat());
    Ok(())
}

/// The place nearest to `expected`, not before `from`, that has the old lines.
fn find(
    lines: &[&[u8]],
    change: &Change<'_>,
    from: usize,
    expected: usize,
    budget: &Budget,
) -> Result<usize, Skip> {
    let last = lines.len().checked_sub(change.old.len()).ok_or(Skip)?;
    let fits = |at: usize| -> Result<bool, Skip> {
        if at < from || at > last {
            return Ok(false);
        }
        for (line, old) in lines[at..].iter().zip(&change.old) {
            budget.step(STEP + old.len() as u64).map_err(|_| Skip)?;
            if line != old {
                return Ok(false);
            }
        }
        Ok(true)
    };
    // Without lines to look for, only the number says where.
    if change.old.is_empty() {
        return fits(expected)?.then_some(expected).ok_or(Skip);
    }
    for distance in 0..=lines.len().max(expected) {
        let after = expected.checked_add(distance).ok_or(Skip)?;
        let before = expected.checked_sub(distance).filter(|_| distance > 0);
        let found = match (fits(after)?, before.map_or(Ok(false), fits)?) {
            (true, true) => return Err(Skip),
            (true, false) => after,
            (false, true) => before.ok_or(Skip)?,
            (false, false) => continue,
        };
        // Less context on one side means that the file starts or ends there.
        let (start, end) = change.context;
        let at_edge = (start >= end || found == 0) && (end >= start || found == last);
        return at_edge.then_some(found).ok_or(Skip);
    }
    Err(Skip)
}

impl Patched {
    pub(super) fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// The contents of a file that was changed, `Some(None)` if it is gone.
    pub(super) fn get(&self, path: &str) -> Option<Option<&[u8]>> {
        self.files.get(path).map(Option::as_deref)
    }

    /// Copy the source to `to`, with the changes.
    pub(super) fn write(&self, source: &Path, to: &Path) -> io::Result<()> {
        crate::output::copy_tree(source, to)?;
        for (path, contents) in &self.files {
            // `original` found no link in the path.
            let path = to.join(path);
            if path.symlink_metadata().is_ok() {
                fs::remove_file(&path)?;
            }
            if let Some(contents) = contents {
                fs::create_dir_all(path.parent().unwrap_or(to))?;
                fs::write(path, contents)?;
            }
        }
        Ok(())
    }
}
