//! The `patches` of a package, which stdenv applies to the unpacked source before
//! Go runs, so they can change `go.mod`, `go.sum` and imports.
//!
//! No tool runs for this. It takes unified diffs, see
//! <https://www.gnu.org/software/diffutils/manual/html_node/Detailed-Unified.html>,
//! whose lines are all in the file, if at another place. What does not fit, or is
//! something else, leaves its file as it is and is noted. The hash of the output
//! tells whether that matters.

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

/// Most lines in a patch, and in a file that one changes. Each takes tens of bytes
/// besides its text, so a text of short lines would need far more memory than its size.
pub(super) const MAX_LINES: usize = 1 << 20;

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

/// The lines of a text with their ends, unless there are over [MAX_LINES].
fn split(text: &[u8]) -> Result<Vec<&[u8]>, Skip> {
    let lines = || text.split_inclusive(|b| *b == b'\n');
    // Before any of them is stored.
    let count = lines().take(MAX_LINES + 1).count();
    if count > MAX_LINES {
        return Err(Skip);
    }
    let mut split = Vec::with_capacity(count);
    split.extend(lines());
    Ok(split)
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
        let Ok(lines) = split(text) else {
            patched.partial = true;
            continue;
        };
        let sections = match parse_unified_sections(&lines) {
            Ok(sections) if !sections.is_empty() => sections,
            _ => {
                patched.partial = true;
                continue;
            }
        };
        match other_changes(&lines, &sections) {
            Other::None => {}
            Other::Some => patched.partial = true,
            Other::Moves => {
                patched.partial = true;
                continue;
            }
        }
        // What this patch removes.
        let mut gone = BTreeSet::new();
        for section in &sections {
            let paths = [section.old_path, section.new_path];
            let used = paths.into_iter().filter(|path| *path != b"/dev/null");
            let mut names: Vec<_> = used.map(name).collect();
            names.dedup();
            let [Some(name)] = names[..] else {
                // GNU patch chooses one of two, or refuses the path.
                patched.partial = true;
                for name in names.into_iter().flatten() {
                    let path = super::embed::join(dir, name);
                    patched.files.remove(&path);
                    skipped.insert(path);
                }
                continue;
            };
            let path = super::embed::join(dir, name);
            if skipped.contains(&path) {
                continue;
            }
            // GNU patch strips every carriage return then.
            let names = &lines[section.lines.start..][..2];
            let strips = names.iter().any(|line| line.ends_with(b"\r\n"));
            if strips || gone.contains(&path) {
                patched.partial = true;
                patched.files.remove(&path);
                skipped.insert(path);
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
                    if new.is_none() {
                        gone.insert(path.clone());
                    }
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

/// What a patch changes besides its unified sections.
enum Other {
    None,
    /// Something in another format, or that only Git's headers say.
    Some,
    /// Files with new names or binary contents, on which any section can depend.
    Moves,
}

/// Look for changes in the text around the `sections`, where GNU patch finds more
/// than they have. A commit message is there too, so only lines count that a
/// tool writes.
fn other_changes(lines: &[&[u8]], sections: &[Section<'_>]) -> Other {
    let mut found = Other::None;
    let ends = sections.iter().map(|section| section.lines.end);
    let starts = std::iter::once(0).chain(ends);
    let sections = sections.iter().map(Some).chain([None]);
    for (start, section) in starts.zip(sections) {
        let end = section.map_or(lines.len(), |section| section.lines.start);
        // A diff can be indented as a whole.
        let gap: Vec<_> = lines[start..end]
            .iter()
            .map(|line| line.trim_ascii())
            .collect();
        // Whether a line before names a file, for formats without names.
        let mut named = false;
        let mut command = None;
        // In Git's headers, and whether they make or remove a file. A section has to
        // follow then, unless the file is empty.
        let (mut git, mut whole) = (false, false);
        for (at, line) in gap.iter().enumerate() {
            let next = gap.get(at + 1).copied().unwrap_or_default();
            if line.starts_with(b"diff --git ") {
                (git, named, command) = (true, true, Some(*line));
                if std::mem::take(&mut whole) {
                    found = Other::Some;
                }
                continue;
            }
            if git {
                let moves: [&[u8]; 2] = [b"rename from ", b"copy from "];
                if moves.iter().any(|start| line.starts_with(start)) || *line == b"GIT binary patch"
                {
                    return Other::Moves;
                }
                if let Some(mode) = mode(line) {
                    whole |= !line.starts_with(b"old mode ") && !line.starts_with(b"new mode ");
                    // Not a file, but a link or a submodule.
                    if !mode.starts_with(b"100") {
                        found = Other::Some;
                    }
                } else if !line.starts_with(b"index ") && !line.starts_with(b"similarity index ") {
                    git = false;
                    if std::mem::take(&mut whole) {
                        found = Other::Some;
                    }
                }
            }
            if line.starts_with(b"Binary files ") && line.ends_with(b" differ") {
                return Other::Moves;
            }
            let pair = (line.starts_with(b"--- ") && next.starts_with(b"+++ "))
                || (line.starts_with(b"+++ ") && next.starts_with(b"--- "));
            let normal = next.starts_with(b"< ") || next.starts_with(b"> ");
            if line.starts_with(b"@@")
                || pair
                || is_context_range(line)
                || (is_command(line) && (named || normal))
            {
                found = Other::Some;
            }
            named |= line.starts_with(b"Index:") || line.starts_with(b"diff ");
        }
        // GNU patch also takes names from the command, which can be for another file.
        let other = |(section, command): (&Section<'_>, &[u8])| {
            let paths = [section.old_path, section.new_path];
            let mut names = paths.into_iter().filter_map(name);
            !names.any(|name| {
                let start = command.strip_suffix(name.as_bytes());
                start.is_some_and(|start| start.ends_with(b"/"))
            })
        };
        if (whole && section.is_none()) || section.zip(command).is_some_and(other) {
            found = Other::Some;
        }
    }
    found
}

/// The mode in a line of Git's headers.
fn mode(line: &[u8]) -> Option<&[u8]> {
    const MODES: [&[u8]; 4] = [
        b"new file mode ",
        b"deleted file mode ",
        b"old mode ",
        b"new mode ",
    ];
    MODES.iter().find_map(|start| line.strip_prefix(*start))
}

/// Whether this is a range of lines in a context diff, such as `*** 1,3 ****`.
fn is_context_range(line: &[u8]) -> bool {
    let range = line.strip_prefix(b"*** ").unwrap_or_default();
    let range = range.strip_suffix(b" ****").unwrap_or_default();
    is_range(range)
}

fn is_range(range: &[u8]) -> bool {
    let is_number = |part: &[u8]| !part.is_empty() && part.iter().all(u8::is_ascii_digit);
    let mut parts = range.splitn(2, |b| *b == b',');
    parts.all(is_number)
}

/// Whether this is a command of a normal diff or an ed script, such as `3,4c5`.
fn is_command(line: &[u8]) -> bool {
    let Some(at) = line.iter().position(|b| matches!(b, b'a' | b'c' | b'd')) else {
        return false;
    };
    let (from, to) = (&line[..at], &line[at + 1..]);
    is_range(from) && (to.is_empty() || is_range(to))
}

/// Whether the time after a name says that there is no file, which `diff -N` writes
/// as the start of 1970 in any time zone. `None` if that is unclear: GNU patch reads
/// many formats and also takes times near it.
fn is_missing(time: &[u8]) -> Option<bool> {
    let time = std::str::from_utf8(time).ok()?.trim();
    if time.is_empty() {
        return Some(false);
    }
    let mut parts = time.split_ascii_whitespace();
    let date = parts.next()?;
    let digits = |text: &str, len| text.len() == len && text.bytes().all(|b| b.is_ascii_digit());
    let fields: Vec<_> = date.split('-').collect();
    let [year, month, day] = fields[..] else {
        return None;
    };
    if !digits(year, 4) || !digits(month, 2) || !digits(day, 2) {
        return None;
    }
    if !matches!(year, "1969" | "1970") {
        return Some(false);
    }
    let day = match date {
        "1969-12-31" => -1,
        "1970-01-01" => 0,
        _ => return None,
    };
    let clock = parts.next()?;
    let (clock, fraction) = clock.split_once('.').unwrap_or((clock, "0"));
    let zone = parts.next()?;
    let (hours, minutes) = (clock.get(..2)?, clock.get(3..5)?);
    let (sign, zone) = zone.split_at_checked(1)?;
    let exact = clock.get(2..3)? == ":" && clock.get(5..)? == ":00";
    let good = exact && digits(hours, 2) && digits(minutes, 2) && digits(zone, 4);
    if !good || !fraction.bytes().all(|b| b == b'0') || parts.next().is_some() {
        return None;
    }
    let number = |text: &str| text.parse::<i32>().ok();
    let zone = number(&zone[..2])? * 60 + number(&zone[2..])?;
    let zone = match sign {
        "+" => zone,
        "-" => -zone,
        _ => return None,
    };
    let minutes = day * 24 * 60 + number(hours)? * 60 + number(minutes)?;
    (minutes == zone).then_some(true)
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
            // The patch ends in the middle of this line. GNU patch refuses a change there,
            // and ignores context.
            if !line.ends_with(b"\n") {
                return None;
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
                // No file has such a line.
                if text.is_empty() {
                    return None;
                }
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
    let exists = match section.old_path {
        b"/dev/null" => false,
        // A time alone can also be that of a file that only got an old one.
        _ => !creates || is_missing(section.old_time) == Some(false),
    };
    if (old.is_none() && !creates) || (old.is_some() && !exists) {
        return Err(Skip);
    }
    let text = old.unwrap_or_default();
    let lines = split(&text)?;
    let mut result = Vec::with_capacity(text.len());
    // Up to where the file is done, and how far the last hunk was from its place.
    let (mut done, mut offset) = (0, 0_i128);
    for change in &changes {
        let named = change.start as i128 - i128::from(!change.old.is_empty());
        let at = find(&lines, change, done, named + offset, budget)?;
        offset = at as i128 - named;
        append(&mut result, &lines[done..at])?;
        append(&mut result, &change.new)?;
        done = at + change.old.len();
    }
    append(&mut result, &lines[done..])?;
    // GNU patch keeps an empty file otherwise.
    let removes = match is_missing(section.new_time) {
        _ if section.new_path == b"/dev/null" => true,
        Some(removes) => removes,
        None if result.is_empty() => return Err(Skip),
        None => false,
    };
    if removes && !result.is_empty() {
        return Err(Skip);
    }
    Ok((!removes).then_some(result))
}

/// Add lines, but not to one without an end, which only the last can be.
fn append(text: &mut Vec<u8>, lines: &[&[u8]]) -> Result<(), Skip> {
    for line in lines {
        if !text.is_empty() && !text.ends_with(b"\n") {
            return Err(Skip);
        }
        text.extend(*line);
    }
    Ok(())
}

/// The place nearest to `expected`, not before `from`, that has the old lines. A
/// patch can name any line, so only places in the file count.
fn find(
    lines: &[&[u8]],
    change: &Change<'_>,
    from: usize,
    expected: i128,
    budget: &Budget,
) -> Result<usize, Skip> {
    let last = lines.len().checked_sub(change.old.len()).ok_or(Skip)?;
    let places = from..=last;
    let expected = match usize::try_from(expected) {
        Ok(expected) if places.contains(&expected) => expected,
        // Without lines to look for, only the number says where.
        _ if places.is_empty() || change.old.is_empty() => return Err(Skip),
        // From outside, the nearest place is also the nearest to that end.
        Ok(expected) if expected > last => last,
        _ => from,
    };
    if change.old.is_empty() {
        return Ok(expected);
    }
    let fits = |at: Option<usize>| -> Result<Option<usize>, Skip> {
        let Some(at) = at.filter(|at| places.contains(at)) else {
            return Ok(None);
        };
        for (line, old) in lines[at..].iter().zip(&change.old) {
            budget.step(STEP + old.len() as u64).map_err(|_| Skip)?;
            if line != old {
                return Ok(None);
            }
        }
        Ok(Some(at))
    };
    for distance in 0..=last - from {
        budget.step(STEP).map_err(|_| Skip)?;
        let after = fits(expected.checked_add(distance))?;
        let before = expected.checked_sub(distance).filter(|_| distance > 0);
        let found = match (after, fits(before)?) {
            (Some(_), Some(_)) => return Err(Skip),
            (Some(at), None) | (None, Some(at)) => at,
            (None, None) => continue,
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
