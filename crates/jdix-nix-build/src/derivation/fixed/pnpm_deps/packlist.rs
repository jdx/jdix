//! Which files of a Git repository's archive are in a package. pnpm unpacks such
//! a tarball and takes what `npm pack` would publish, by the package's manifest
//! and its `.npmignore` or `.gitignore`.
//!
//! pnpm 11 and 12 have different code for that. Only what is known of both is
//! supported: plain names in the manifest, and ignore files whose exceptions are
//! names. Everything else is refused.

use super::super::fetchpatch::{Glob, Steps};
use super::super::tar::invalid;
use super::index_db::Js;
use super::{MANIFEST, Pnpm};
use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::io;

const IGNORE_FILES: [&str; 2] = [".npmignore", ".gitignore"];
const LOCKFILES: [&str; 3] = ["package-lock.json", "yarn.lock", "pnpm-lock.yaml"];
const VERSION_CONTROL: [&str; 4] = [".git", ".svn", ".hg", "cvs"];

/// The order of ASCII punctuation in the collation that pnpm 11 sorts names by.
const PUNCTUATION: &str = " _-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$";

/// The characters of patterns.
const PATTERN: [char; 11] = ['*', '?', '[', ']', '{', '}', '(', ')', '!', '\\', '|'];

/// What a manifest says about the package.
struct Fields<'a> {
    pnpm: Pnpm,
    /// The directories and files of `files`, if it has that.
    listed: Option<Vec<&'a str>>,
    /// The files that are in the package without being listed.
    entries: Vec<&'a str>,
    rules: Vec<Rule>,
}

/// How many comparisons the ignore files of a package may take.
const MAX_STEPS: u64 = 1 << 28;

/// The files of a package with these `names`, in pnpm's order. `read` gives the
/// text of one.
pub(super) fn packlist(
    pnpm: Pnpm,
    manifest: &Js,
    names: &BTreeSet<&str>,
    read: impl FnMut(&str) -> io::Result<String>,
) -> io::Result<Vec<String>> {
    packlist_within(MAX_STEPS, pnpm, manifest, names, read)
}

fn packlist_within(
    steps: u64,
    pnpm: Pnpm,
    manifest: &Js,
    names: &BTreeSet<&str>,
    mut read: impl FnMut(&str) -> io::Result<String>,
) -> io::Result<Vec<String>> {
    let unsupported = |what: &str| invalid(format!("unsupported {what} in a package from Git"));
    if names.contains("package.yaml") || names.contains("package.json5") {
        return Err(unsupported("manifest"));
    }
    let bundles = ["bundleDependencies", "bundledDependencies"]
        .iter()
        .any(|key| manifest.get(key).is_some_and(Js::truthy));
    if bundles && names.iter().any(|name| name.starts_with("node_modules/")) {
        return Err(unsupported("bundled dependencies"));
    }
    let listed = match manifest.get("files") {
        None => None,
        Some(Js::List(files)) if !files.is_empty() => {
            let entries: Option<Vec<_>> = files
                .iter()
                .map(|file| match file {
                    Js::Text(file) => listed_path(file, names),
                    _ => None,
                })
                .collect();
            Some(entries.ok_or_else(|| unsupported("files"))?)
        }
        Some(_) => return Err(unsupported("files")),
    };
    let mut entries = Vec::new();
    for entry in entry_points(pnpm, manifest, names) {
        let path = entry
            .ok_or_else(|| unsupported("main, browser or bin"))
            .map(|entry| entry.strip_suffix('/').unwrap_or(entry))?;
        if !matches!(path, "" | ".") {
            let is_excluded = match pnpm {
                Pnpm::V11 => is_never_packed(&lower(path)),
                _ => is_left_out(path),
            };
            let is_known = is_plain(path) && !is_excluded;
            entries.push(
                is_known
                    .then_some(path)
                    .ok_or_else(|| unsupported("main, browser or bin"))?,
            );
        }
    }
    let mut steps = Steps(steps);
    let mut rules = Vec::new();
    if listed.is_none()
        && let Some(file) = IGNORE_FILES.into_iter().find(|file| names.contains(file))
    {
        for line in read(file)?.lines() {
            let rule = Rule::parse(line, pnpm == Pnpm::V11)
                .ok_or_else(|| unsupported(&format!("line {line:?} of {file}")))?;
            // The two disagree on how such a path leads to its directories.
            if let Some(rule) = &rule
                && rule.is_exception
                && (rule.is_path || rule.only_dirs)
            {
                if rule.may_be_in(names, &mut steps)? {
                    return Err(unsupported(&format!("line {line:?} of {file}")));
                }
                continue;
            }
            rules.extend(rule);
        }
    }
    let fields = Fields {
        pnpm,
        listed,
        entries,
        rules,
    };
    // Each name is compared with all of these.
    let nested = names.iter().filter(|name| {
        name.rsplit_once('/')
            .is_some_and(|(_, file)| IGNORE_FILES.contains(&file))
    });
    let compared =
        fields.entries.len() + fields.listed.as_ref().map_or(0, Vec::len) + nested.clone().count();
    if compared.saturating_mul(names.len()) > 1 << 26 {
        return Err(unsupported("number of files"));
    }
    if pnpm == Pnpm::V11 {
        fields.check_names(manifest, names)?;
    }
    let mut packed = Vec::new();
    for name in names {
        if fields.has(name, &mut steps)? {
            packed.push((*name).to_owned());
        }
    }
    // Those in other directories have rules for what is there.
    for name in nested {
        if let Some((dir, _)) = name.rsplit_once('/')
            && packed.iter().any(|name| is_below(name, dir))
        {
            return Err(unsupported(&format!("file {name}")));
        }
    }
    if pnpm == Pnpm::V11 {
        if let Some(name) = packed.iter().find(|name| !name.is_ascii()) {
            return Err(unsupported(&format!("name {name:?}")));
        }
        packed.sort_by(|a, b| in_order(a, b));
    }
    Ok(packed)
}

impl Fields<'_> {
    fn has(&self, name: &str, steps: &mut Steps) -> io::Result<bool> {
        let forced = is_always_packed(name, self.pnpm) || self.entries.contains(&name);
        let is_listed = self
            .listed
            .as_ref()
            .map(|listed| listed.iter().any(|path| is_below(name, path)));
        if self.pnpm == Pnpm::V12 {
            return Ok(!is_left_out(name)
                && (forced
                    || match is_listed {
                        Some(is_listed) => is_listed,
                        None => self.ignored_at(name, steps)?.is_none(),
                    }));
        }
        let lower = lower(name);
        // Below the root only the names count, not what the manifest says.
        let below = lower.split_once('/').map_or("", |(_, below)| below);
        if is_never_packed(&lower) || name.contains('*') || junk_at(below).is_some() {
            return Ok(false);
        }
        if let Some(is_listed) = is_listed {
            return Ok(is_listed || forced);
        }
        let ignored = self.ignored_at(&lower, steps)?;
        let has_exceptions = self.rules.iter().any(|rule| rule.is_exception);
        match junk_at(&lower) {
            Some(at) if at > 1 && !has_exceptions => return Ok(forced),
            Some(at) if at > 1 || ignored != Some(1) => {
                return Err(invalid(format!("unsupported exception for {name}")));
            }
            _ => {}
        }
        // pnpm 11 enters the directory for an entry point in it, and then takes
        // the other files there too.
        if let Some(at) = ignored
            && let Some(dir) = ancestors(&lower).nth(at - 1)
            && dir.len() < name.len()
            && self
                .entries
                .iter()
                .any(|entry| is_below(&self::lower(entry), dir))
        {
            return Err(invalid(format!("unsupported entry point in {dir}")));
        }
        Ok(forced || ignored.is_none())
    }

    /// How many parts the first path has that leads to a file and is ignored.
    fn ignored_at(&self, name: &str, steps: &mut Steps) -> io::Result<Option<usize>> {
        let parts: Vec<&str> = name.split('/').collect();
        for len in 1..=parts.len() {
            // The last rule counts, but not for what is in an ignored directory.
            let mut ignored = len == 1 && self.pnpm == Pnpm::V11 && junk_at(parts[0]).is_some();
            for rule in &self.rules {
                if ignored == rule.is_exception
                    && rule.matches(&parts[..len], len < parts.len(), steps)?
                {
                    ignored = !rule.is_exception;
                }
            }
            if ignored {
                return Ok(Some(len));
            }
        }
        Ok(None)
    }

    /// Refuse what pnpm 11 finds in other ways than by the names in a manifest.
    fn check_names(&self, manifest: &Js, names: &BTreeSet<&str>) -> io::Result<()> {
        let listed = self.listed.as_deref().unwrap_or_default();
        let paths: Vec<_> = listed
            .iter()
            .chain(&self.entries)
            .map(|path| (*path, lower(path)))
            .collect();
        // One in `files` without a slash is for any directory that pnpm enters.
        let anywhere: Vec<_> = match manifest.get("files") {
            Some(Js::List(files)) => files
                .iter()
                .filter_map(|file| match file {
                    Js::Text(file) if !file.contains('/') => Some(lower(file)),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        for name in names {
            let lower = lower(name);
            let below = lower.split_once('/').map_or("", |(_, below)| below);
            let is_listed_junk =
                listed.contains(name) && (is_never_packed(&lower) || junk_at(below).is_some());
            let is_elsewhere = lower.rsplit_once('/').is_some_and(|(dir, file)| {
                anywhere.iter().any(|listed| listed == file)
                    && !listed.iter().any(|path| is_below(name, path))
                    && paths.iter().any(|(_, path)| is_below(path, dir))
            });
            // It ignores the case, but not when it looks what a name stands for.
            let other_case = paths
                .iter()
                .any(|(path, folded)| is_below(&lower, folded) && !is_below(name, path));
            if is_listed_junk || is_elsewhere || other_case {
                return Err(invalid(format!(
                    "unsupported match of {name} in the manifest"
                )));
            }
        }
        Ok(())
    }
}

/// The files that a manifest names as entry points, as it spells them. Those that
/// pnpm would read in another way are nothing.
fn entry_points<'a>(pnpm: Pnpm, manifest: &'a Js, names: &BTreeSet<&str>) -> Vec<Option<&'a str>> {
    let mut entries = Vec::new();
    match manifest.get("bin") {
        Some(Js::Object(bins)) => entries.extend(bins.iter().map(|(_, bin)| bin)),
        // pnpm 11 looks for a file for each of its characters instead.
        Some(Js::Text(bin)) if pnpm == Pnpm::V11 => {
            if bin.contains(PATTERN) {
                return vec![None];
            }
            let bin = lower(bin);
            if top_level(names).any(|name| name.len() == 1 && bin.contains(&lower(name))) {
                return vec![None];
            }
        }
        Some(bin) => entries.push(bin),
        None => {}
    }
    entries.extend(manifest.get("main"));
    if pnpm == Pnpm::V11 {
        entries.extend(manifest.get("browser"));
    }
    entries
        .into_iter()
        .filter(|entry| entry.truthy())
        .filter_map(|entry| match entry {
            Js::Text(path) => Some(Some(plain(path))),
            _ if pnpm == Pnpm::V12 => None,
            // It reads `[object Object]` as a pattern for one character.
            Js::Object(_)
                if !top_level(names)
                    .any(|name| name.len() == 1 && "object ".contains(&lower(name))) =>
            {
                None
            }
            _ => Some(None),
        })
        .collect()
}

/// The first part of each path.
fn top_level<'n>(names: &'n BTreeSet<&str>) -> impl Iterator<Item = &'n str> {
    names.iter().filter_map(|name| name.split('/').next())
}

/// The directories that lead to a path, and the path itself.
fn ancestors(path: &str) -> impl Iterator<Item = &str> {
    let slashes = path.match_indices('/').map(|(at, _)| &path[..at]);
    slashes.chain([path])
}

fn lower(name: &str) -> String {
    name.to_ascii_lowercase()
}

/// Whether the package has a script that would build it, which pnpm records.
pub(super) fn is_built(pnpm: Pnpm, manifest: &Js, names: &BTreeSet<&str>) -> bool {
    let has = |script: &str| {
        let script = manifest.get("scripts").and_then(|all| all.get(script));
        script.is_some_and(Js::truthy)
    };
    let main = match manifest.get("main") {
        Some(Js::Text(main)) => main,
        _ => "index.js",
    };
    let path = plain(main);
    let path = path.strip_suffix('/').unwrap_or(path);
    // pnpm 12 looks for an absolute path outside the package.
    let is_there = !(pnpm == Pnpm::V12 && main.starts_with('/'))
        && (matches!(path, "" | ".") || names.iter().any(|name| is_below(name, path)));
    has("prepare") || ["prepublish", "prepack", "publish"].into_iter().any(has) && !is_there
}

/// The path of an entry of `files`, unless it is a pattern.
fn listed_path<'f>(file: &'f str, names: &BTreeSet<&str>) -> Option<&'f str> {
    let path = plain(file);
    let dir = ["/**", "/*", "/"]
        .iter()
        .find_map(|end| path.strip_suffix(end));
    let path = dir.unwrap_or(path);
    (is_plain(path) && !(dir.is_some() && names.contains(path))).then_some(path)
}

/// Whether each pnpm reads a path as it is written.
fn is_plain(path: &str) -> bool {
    !path.contains(PATTERN)
        && path.trim() == path
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

/// A path of a manifest without what stands for the package's directory.
fn plain(path: &str) -> &str {
    let path = path.strip_prefix("./").unwrap_or(path);
    path.trim_start_matches('/')
}

/// Whether `name` is `path` or in it.
fn is_below(name: &str, path: &str) -> bool {
    name.strip_prefix(path)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn is_always_packed(name: &str, pnpm: Pnpm) -> bool {
    let name = name.to_ascii_lowercase();
    let starts = |start: &str| name.strip_prefix(start);
    if name == MANIFEST {
        return true;
    }
    if name.contains('/') {
        return false;
    }
    if pnpm == Pnpm::V12 {
        return ["readme", "license", "licence"]
            .into_iter()
            .any(|start| starts(start).is_some());
    }
    ["readme", "copying", "license", "licence"]
        .into_iter()
        .filter_map(starts)
        .any(|end| {
            end.is_empty() || end.starts_with('.') && end.len() > 1 && !end.ends_with(['~', '$'])
        })
}

/// What pnpm 11 leaves out, even if the manifest lists it.
fn is_never_packed(name: &str) -> bool {
    name.split('/').any(|part| part == ".npmrc")
        || LOCKFILES
            .iter()
            .chain(&["bun.lockb", ".git", "node_modules"])
            .any(|path| is_below(name, path))
}

/// How many parts the first path has that leads to a file and that pnpm 11 also
/// leaves out, unless it is in the root and the manifest lists it.
fn junk_at(name: &str) -> Option<usize> {
    let mut before = "";
    name.split('/').enumerate().find_map(|(at, part)| {
        let is_junk = IGNORE_FILES.contains(&part)
            || VERSION_CONTROL.contains(&part)
            || matches!(part, "npm-debug.log" | ".ds_store" | ".lock-wscript")
            || part.ends_with(".orig")
            || (part.starts_with('.') && part.ends_with(".swp") && part.len() > 4)
            || part.starts_with("._")
            || part.starts_with(".wafpickle-")
            || (before == "build" && part == "config.gypi")
            || before == "archived-packages";
        before = part;
        is_junk.then_some(at + 1)
    })
}

/// What pnpm 12 leaves out in any case.
fn is_left_out(name: &str) -> bool {
    let file = name.rsplit('/').next().unwrap_or_default();
    LOCKFILES.contains(&file)
        || [".npmrc", "npm-debug.log", ".DS_Store"].contains(&file)
        || file.ends_with(".orig")
        || is_below(name, "node_modules")
        || name
            .split('/')
            .any(|part| [".git", ".svn", ".hg", "CVS"].contains(&part))
}

/// A line of an ignore file.
struct Rule {
    /// Whether it is for a name that is not ignored after all.
    is_exception: bool,
    /// Whether it is for a path and not for a name in any directory.
    is_path: bool,
    only_dirs: bool,
    /// The parts between slashes, or nothing for `**`.
    parts: Vec<Option<Glob>>,
}

impl Rule {
    /// The rule of a line, if it has one, or nothing for an unsupported line.
    #[expect(clippy::option_option)]
    fn parse(line: &str, lowercase: bool) -> Option<Option<Self>> {
        let line = line.trim_end_matches(' ');
        if line.is_empty() || line.starts_with('#') {
            return Some(None);
        }
        // They disagree on which of these to trim.
        if line.contains(|c: char| c != ' ' && (c.is_whitespace() || c == '\u{feff}')) {
            return None;
        }
        let (line, is_exception) = match line.strip_prefix('!') {
            Some(line) => (line, true),
            None => (line, false),
        };
        if line.starts_with(['!', ' ', '\t']) || line.contains(['\\', '{', '}', '(', ')']) {
            return None;
        }
        let line = match lowercase {
            true => line.to_ascii_lowercase(),
            false => line.to_owned(),
        };
        let path = line.strip_suffix('/').unwrap_or(&line);
        let parts = path
            .strip_prefix('/')
            .unwrap_or(path)
            .split('/')
            .map(|part| match part {
                "**" => Some(None),
                "" => None,
                _ if part.contains("**") => None,
                _ => Some(Glob::new(part.as_bytes()))
                    .filter(Glob::is_supported)
                    .map(Some),
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Some(Self {
            is_exception,
            is_path: path.contains('/'),
            only_dirs: path.len() < line.len(),
            parts,
        }))
    }

    /// Whether the tree has something at the start of the rule's path.
    fn may_be_in(&self, names: &BTreeSet<&str>, steps: &mut Steps) -> io::Result<bool> {
        let (true, Some(Some(first))) = (self.is_path, self.parts.first()) else {
            return Ok(true);
        };
        for name in names {
            let name = name.split('/').next().unwrap_or_default();
            if matches(first, name, steps)? || matches(first, &name.to_ascii_lowercase(), steps)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn matches(&self, path: &[&str], is_dir: bool, steps: &mut Steps) -> io::Result<bool> {
        take(steps, 1)?;
        if self.only_dirs && !is_dir {
            return Ok(false);
        }
        match self.is_path {
            true => matches_parts(&self.parts, path, steps),
            false => matches_parts(&self.parts, &path[path.len() - 1..], steps),
        }
    }
}

fn take(steps: &mut Steps, count: usize) -> io::Result<()> {
    steps
        .take(count)
        .map_err(|_| invalid("ignore files take too many steps"))
}

fn matches(glob: &Glob, name: &str, steps: &mut Steps) -> io::Result<bool> {
    glob.matches(name.as_bytes(), steps)
        .map_err(|_| invalid("ignore files take too many steps"))
}

fn matches_parts(rule: &[Option<Glob>], path: &[&str], steps: &mut Steps) -> io::Result<bool> {
    // Which numbers of parts of the path the rule matches so far.
    let mut reached = vec![false; path.len() + 1];
    reached[0] = true;
    for (at, part) in rule.iter().enumerate() {
        take(steps, reached.len())?;
        let mut next = vec![false; path.len() + 1];
        for (index, _) in reached.iter().enumerate().filter(|(_, reached)| **reached) {
            match part {
                // At the end it stands for what is in a directory.
                None => {
                    let least = index + usize::from(at + 1 == rule.len());
                    next.iter_mut().skip(least).for_each(|next| *next = true);
                }
                Some(glob) => {
                    if let Some(name) = path.get(index)
                        && matches(glob, name, steps)?
                    {
                        next[index + 1] = true;
                    }
                }
            }
        }
        reached = next;
    }
    Ok(reached[path.len()])
}

/// The order of pnpm 11: by extension, then by name, then by path.
fn in_order(a: &str, b: &str) -> Ordering {
    let key = |name: &str| {
        let file = name
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let dot = file.rfind('.').filter(|&at| at > 0).unwrap_or(file.len());
        (file[dot..].to_owned(), file)
    };
    let ((extension, file), (other, other_file)) = (key(a), key(b));
    // It sorts scoped names as if they were relative paths.
    let path = |name: &str| match name.starts_with('@') {
        true => format!("./{name}"),
        false => name.to_owned(),
    };
    collate(&extension, &other)
        .then_with(|| collate(&file, &other_file))
        .then_with(|| collate(&path(a), &path(b)))
}

/// `localeCompare` for ASCII: the case counts only if nothing else differs.
fn collate(a: &str, b: &str) -> Ordering {
    let weight = |c: char| match PUNCTUATION.find(c) {
        Some(at) => (0, at),
        None if c.is_ascii_digit() => (1, c as usize),
        None => (2, c.to_ascii_lowercase() as usize),
    };
    let case = |c: char| c.is_ascii_uppercase();
    a.chars()
        .map(weight)
        .cmp(b.chars().map(weight))
        .then_with(|| a.chars().map(case).cmp(b.chars().map(case)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packed(pnpm: Pnpm, manifest: &str, files: &[(&str, &str)]) -> Result<String, String> {
        let manifest = Js::parse(manifest).unwrap();
        let mut names: BTreeSet<&str> = files.iter().map(|(name, _)| *name).collect();
        names.insert(MANIFEST);
        let read = |name: &str| {
            let (_, text) = files.iter().find(|(file, _)| *file == name).unwrap();
            Ok((*text).to_owned())
        };
        packlist_within(1 << 20, pnpm, &manifest, &names, read)
            .map(|files| files.join(" "))
            .map_err(|error| error.to_string())
    }

    #[test]
    fn takes_the_files_that_each_pnpm_does() {
        let tree = [
            (
                ".gitignore",
                "*.log\n\n# Built.\n/dist\nout/\na/*/b\n**/tmp\nx/**\n",
            ),
            (".npmrc", ""),
            ("a/c/b/d", ""),
            ("a/c/e", ""),
            ("a/out", ""),
            ("a/yarn.lock", ""),
            ("dist/main.js", ""),
            ("LICENSE-MIT", ""),
            ("Readme.md", ""),
            ("r.LOG", ""),
            ("r.log", ""),
            ("s/dist", ""),
            ("s/out/f", ""),
            ("s/tmp/f", ""),
            ("s/z.orig", ""),
            ("x/f", ""),
            ("yarn.lock", ""),
        ];
        for (pnpm, manifest, expected) in [
            (
                Pnpm::V11,
                "{}",
                "s/dist a/c/e LICENSE-MIT a/out package.json a/yarn.lock Readme.md",
            ),
            (
                Pnpm::V12,
                "{}",
                ".gitignore LICENSE-MIT Readme.md a/c/e a/out package.json r.LOG s/dist",
            ),
            (
                Pnpm::V11,
                r#"{"files":["./s/","a/out","lib","x/*"],"main":"./dist/main.js"}"#,
                "s/dist s/out/f s/tmp/f x/f a/out dist/main.js package.json Readme.md",
            ),
            (
                Pnpm::V12,
                r#"{"files":["/s/**","a"],"bin":"dist/main.js"}"#,
                "LICENSE-MIT Readme.md a/c/b/d a/c/e a/out dist/main.js package.json s/dist s/out/f s/tmp/f",
            ),
        ] {
            assert_eq!(
                packed(pnpm, manifest, &tree).as_deref(),
                Ok(expected),
                "{manifest}"
            );
        }
        // A later line can take a name back, but not from an ignored directory.
        let env = [
            (
                ".gitignore",
                ".env.*\n!.env.example\nout\n*.d\n!b.D\n!c.d\nc.d",
            ),
            (".env.example", ""),
            (".env.local", ""),
            ("a/.env.example", ""),
            ("b.d", ""),
            ("c.d", ""),
            ("out/.env.example", ""),
        ];
        assert_eq!(
            packed(Pnpm::V11, "{}", &env).as_deref(),
            Ok("b.d .env.example a/.env.example package.json")
        );
        assert_eq!(
            packed(Pnpm::V12, "{}", &env).as_deref(),
            Ok(".env.example .gitignore a/.env.example package.json")
        );
        // An .npmignore replaces the other file.
        let both = [
            (".gitignore", "a"),
            (".npmignore", "b\n.npmignore"),
            ("a", ""),
            ("b", ""),
        ];
        assert_eq!(
            packed(Pnpm::V11, "{}", &both).as_deref(),
            Ok("a package.json")
        );
        let expected = ".gitignore a package.json";
        assert_eq!(packed(Pnpm::V12, "{}", &both).as_deref(), Ok(expected));
    }

    #[test]
    fn refuses_what_could_be_read_in_another_way() {
        let refused = |manifest: &str, files: &[(&str, &str)]| {
            for pnpm in [Pnpm::V11, Pnpm::V12] {
                let error = packed(pnpm, manifest, files).unwrap_err();
                assert!(error.starts_with("unsupported "), "{error}");
            }
        };
        for line in [
            "!a/b",
            "!/a",
            "!a/",
            "!",
            "!!a",
            "\u{feff}a",
            "a\t",
            " a",
            "a\\ b",
            "a**",
            "a//b",
            "{a,b}",
            "+(a)",
            "[[.a.]]",
        ] {
            refused("{}", &[(".gitignore", line), ("a/b", "")]);
        }
        for files in [
            "[]",
            "\"a\"",
            "[1]",
            "[\"*.js\"]",
            "[\"!a\"]",
            "[\"..\"]",
            "[\"\"]",
            "[\"a/\"]",
        ] {
            refused(&format!("{{\"files\":{files}}}"), &[("a", "")]);
        }
        refused("{}", &[("a/.gitignore", ""), ("a/b", "")]);
        refused("{}", &[("package.yaml", "")]);
        let bundled = r#"{"bundleDependencies":["a"]}"#;
        refused(bundled, &[("node_modules/a/index.js", "")]);
        // Nothing is there.
        let elsewhere = [(".gitignore", "!.yarn/a"), ("a/.yarn/a", "")];
        assert!(packed(Pnpm::V11, "{}", &elsewhere).is_ok());
        // It does not matter in a directory that is left out.
        let nested = [("a/.gitignore", "!x"), ("b", "")];
        assert!(packed(Pnpm::V11, r#"{"files":["b"]}"#, &nested).is_ok());
        let main = [(".gitignore", "dist"), ("dist/a.js", "")];
        assert!(packed(Pnpm::V11, r#"{"main":"dist/a.js"}"#, &main).is_err());
        assert!(packed(Pnpm::V12, r#"{"main":"dist/a.js"}"#, &main).is_ok());
    }

    /// The expected files are those of `pnpm pack` with 11.27.0 and npm-packlist
    /// 10.0.4, which it uses.
    #[test]
    fn leaves_out_what_pnpm_11_does_from_listed_directories() {
        let junk = [
            "d/.DS_Store",
            "d/._x",
            "d/.a.swp",
            "d/.lock-wscript",
            "d/.wafpickle-1",
            "d/CVS/f",
            "d/archived-packages/f",
            "d/b.ORIG",
            "d/build/config.gypi",
            "d/npm-debug.log",
            "d/s/.git/f",
            "d/s/y.orig/f",
        ];
        let files: Vec<_> = junk
            .iter()
            .chain(&["d/a.js", "y.orig"])
            .map(|name| (*name, ""))
            .collect();
        for (manifest, expected) in [
            (r#"{"files":["d"]}"#, "d/a.js package.json"),
            (
                r#"{"files":["d/**","y.orig"]}"#,
                "d/a.js package.json y.orig",
            ),
            ("{}", "d/a.js package.json"),
            (r#"{"main":"y.orig"}"#, "d/a.js package.json y.orig"),
        ] {
            let packed = packed(Pnpm::V11, manifest, &files);
            assert_eq!(packed.as_deref(), Ok(expected), "{manifest}");
        }
        let root = [
            ("build/config.gypi", ""),
            ("archived-packages/a", ""),
            ("b", ""),
        ];
        assert_eq!(
            packed(Pnpm::V11, "{}", &root).as_deref(),
            Ok("b package.json")
        );
    }

    #[test]
    fn refuses_entry_points_that_are_read_in_another_way() {
        let refused = |pnpms: &[Pnpm], manifest: &str, files: &[(&str, &str)]| {
            for pnpm in pnpms {
                let packed = packed(*pnpm, manifest, files);
                assert!(packed.is_err(), "{pnpm:?} {manifest}: {packed:?}");
            }
        };
        let both = [Pnpm::V11, Pnpm::V12];
        for entry in [
            "a*",
            "d//a.js",
            " a",
            "a ",
            "../a",
            "node_modules/a",
            ".npmrc",
        ] {
            refused(&both, &format!("{{\"main\":\"{entry}\"}}"), &[]);
            refused(&both, &format!("{{\"bin\":{{\"a\":\"{entry}\"}}}}"), &[]);
        }
        refused(&both, r#"{"files":["d "]}"#, &[("d/a", "")]);
        for (manifest, name) in [
            (r#"{"files":["D"]}"#, "d/a"),
            (r#"{"main":"File.js"}"#, "file.js"),
            (r#"{"bin":{"a":"d/A.js"}}"#, "d/a.js"),
            (r#"{"browser":{"./a":"./b"}}"#, "O"),
            (r#"{"bin":"cli"}"#, "c"),
            (r#"{"files":["d/x.orig"]}"#, "d/x.orig"),
            (r#"{"files":["a.js"],"main":"d/b.js"}"#, "d/a.js"),
        ] {
            refused(&[Pnpm::V11], manifest, &[(name, "")]);
            let packed = packed(Pnpm::V12, manifest, &[(name, "")]);
            assert!(packed.is_ok(), "{manifest}: {packed:?}");
        }
        // It enters an ignored directory for its entry point.
        let ignored = [(".gitignore", "d"), ("d/b.js", "")];
        refused(&[Pnpm::V11], r#"{"main":"d/a.js"}"#, &ignored);
        refused(&[Pnpm::V11], "{}", &[(".gitignore", "!CVS"), ("CVS/a", "")]);
    }

    #[test]
    fn bounds_the_work_for_ignore_files() {
        let names: Vec<_> = (0..500).map(|i| format!("a/b/c/d/{i}")).collect();
        for line in ["**/".repeat(1000) + "x", "a/x/\n".repeat(1000)] {
            let mut files = vec![(".gitignore", line.as_str())];
            files.extend(names.iter().map(|name| (name.as_str(), "")));
            for pnpm in [Pnpm::V11, Pnpm::V12] {
                let error = packed(pnpm, "{}", &files).unwrap_err();
                assert_eq!(error, "ignore files take too many steps");
            }
        }
    }

    #[test]
    fn knows_packages_that_would_be_built() {
        let built = |pnpm: Pnpm, manifest: &str, names: &[&str]| {
            is_built(
                pnpm,
                &Js::parse(manifest).unwrap(),
                &names.iter().copied().collect(),
            )
        };
        assert!(built(
            Pnpm::V11,
            r#"{"scripts":{"prepare":"x"}}"#,
            &["index.js"]
        ));
        assert!(built(
            Pnpm::V11,
            r#"{"scripts":{"prepack":"x"}}"#,
            &["a.js"]
        ));
        assert!(!built(
            Pnpm::V11,
            r#"{"scripts":{"prepack":"x"}}"#,
            &["index.js"]
        ));
        assert!(!built(
            Pnpm::V11,
            r#"{"scripts":{"prepack":"x"},"main":"./a"}"#,
            &["a/index.js"]
        ));
        assert!(!built(
            Pnpm::V11,
            r#"{"scripts":{"prepare":"","build":"x"}}"#,
            &[]
        ));
        assert!(!built(Pnpm::V11, "{}", &[]));
        for (main, pnpm, expected) in [
            ("a/", Pnpm::V11, false),
            (".", Pnpm::V12, false),
            ("/a", Pnpm::V11, false),
            ("/a", Pnpm::V12, true),
        ] {
            let manifest = format!("{{\"scripts\":{{\"prepack\":\"x\"}},\"main\":\"{main}\"}}");
            assert_eq!(built(pnpm, &manifest, &["a/b"]), expected, "{main}");
        }
    }
}
