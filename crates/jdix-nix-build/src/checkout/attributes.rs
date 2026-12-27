//! Undo what Git changed in a file on checkout: line endings and `$Id$`, see
//! gitattributes(5).
//!
//! jdix reads the attribute files itself and leaves the matching to gix, which stops
//! at a file that it can't read, where Git and Nix go on, and waits for a pipe.
use super::Result;
use super::gitconfig::read_attributes;
use gix::attrs::search::{MetadataCollection, Outcome};
use gix::attrs::{Search, Source, StateRef};
use gix::bstr::{BStr, BString, ByteSlice};
use gix::filter::plumbing::{
    eol::{self, AttributesDigest, AutoCrlf, Configuration, Mode},
    ident,
};
use gix::glob::pattern::Case;
use gix::index;
use jdix_core::git_error;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub(super) struct Attributes<'a> {
    repo: &'a gix::Repository,
    root: &'a Path,
    index: &'a index::File,
    names: MetadataCollection,
    macros: Macros,
    /// The files of the system and the user.
    shared: Search,
    /// The `.gitattributes` of each of `directories`, the root first.
    tree: Search,
    directories: Vec<BString>,
    /// `.git/info/attributes`, which wins.
    own: Search,
    found: Outcome,
    case: Case,
    config: Configuration,
    /// Files that can't be read and count as missing.
    pub(super) skipped: Vec<PathBuf>,
}

impl<'a> Attributes<'a> {
    pub(super) fn new(
        repo: &'a gix::Repository,
        root: &'a Path,
        index: &'a index::File,
    ) -> Result<Self> {
        let config = repo.config_snapshot();
        let mut variable = |name: &str| match name {
            "HOME" | "XDG_CONFIG_HOME" => std::env::var_os(name),
            _ => None,
        };
        let user = match config.trusted_path("core.attributesFile") {
            Ok(Some(path)) => Some(path),
            _ => Source::Git.storage_location(&mut variable),
        };
        let system = Source::System.storage_location(&mut variable);
        let mut names = MetadataCollection::default();
        let mut macros = Macros::default();
        let mut skipped = Vec::new();
        let mut shared =
            Search::new_globals([] as [PathBuf; 0], &mut Vec::new(), &mut names).map_err(git)?;
        let mut own = Search::default();
        let mut add = |search: &mut Search, path: PathBuf| -> Result<()> {
            if let Some(text) = read_attributes(&path, &mut skipped)? {
                let text = macros.expand(&text, true)?;
                search
                    .add_patterns_buffer(&text, path, None, &mut names, false)
                    .map_err(git)?;
            }
            Ok(())
        };
        for path in system.into_iter().chain(user) {
            add(&mut shared, path)?;
        }
        add(&mut own, repo.common_dir().join("info/attributes"))?;
        let mut found = Outcome::default();
        found.initialize_with_selection(&names, ["crlf", "text", "eol", "ident"]);
        Ok(Self {
            repo,
            root,
            index,
            names,
            macros,
            shared,
            tree: Search::default(),
            directories: Vec::new(),
            own,
            found,
            case: match config.boolean("core.ignoreCase") {
                Some(true) => Case::Fold,
                _ => Case::Sensitive,
            },
            config: configured_line_endings(&config),
            skipped,
        })
    }

    /// Make `tree` the attribute files of the directories that lead to `path`.
    fn enter(&mut self, path: &BStr) -> Result<()> {
        let path = path.as_bytes();
        let ends = path.find_iter(b"/").map(|slash| &path[..slash]);
        let wanted: Vec<&[u8]> = std::iter::once(&b""[..]).chain(ends).collect();
        let shared = self.directories.iter().zip(&wanted);
        let shared = shared.take_while(|(open, wanted)| open == *wanted).count();
        while self.directories.len() > shared {
            self.directories.pop();
            self.tree.pop_pattern_list();
        }
        for directory in &wanted[shared..] {
            let mut name = BString::from(*directory);
            if !name.is_empty() {
                name.push(b'/');
            }
            name.extend_from_slice(b".gitattributes");
            let relative = gix::path::from_bstr(name.as_bstr()).map_err(git)?;
            let file = self.root.join(&relative);
            // Git doesn't follow a link here.
            let mut text = match file.is_symlink() {
                true => None,
                false => read_attributes(&file, &mut self.skipped)?,
            };
            // Git reads the file of a sparse checkout from the index.
            if text.is_none()
                && let Some(entry) = self.index.entry_by_path(name.as_bstr())
                && entry.mode.contains(index::entry::Mode::FILE)
            {
                let blob = self.repo.find_blob(entry.id);
                let blob = blob.map_err(|err| unreadable(self.repo, &err))?;
                text = Some(blob.data.clone());
            }
            // An empty list for a directory without a file, so that there is one to pop.
            let text = text.unwrap_or_default();
            let text = self.macros.expand(&text, directory.is_empty())?;
            self.tree
                .add_patterns_buffer(
                    &text,
                    relative.into_owned(),
                    Some(Path::new("")),
                    &mut self.names,
                    false,
                )
                .map_err(git)?;
            self.directories.push(BString::from(*directory));
        }
        Ok(())
    }

    /// Convert a file as Git does before it stores it. False if it stays as it is.
    pub(super) fn convert(
        &mut self,
        path: &BStr,
        stored: gix::ObjectId,
        contents: &[u8],
        out: &mut Vec<u8>,
    ) -> Result<bool> {
        self.enter(path)?;
        self.found.initialize(&self.names);
        self.found.reset();
        for search in [&self.own, &self.tree, &self.shared] {
            search.pattern_matching_relative_path(path, self.case, Some(false), &mut self.found);
            if self.found.is_done() {
                break;
            }
        }
        let states: Vec<StateRef<'_>> = self
            .found
            .iter_selected()
            .map(|found| found.assignment.state)
            .collect();
        let [crlf, text, eol, ident] = states[..] else {
            return Err(git("unexpected attributes"));
        };
        let digest = line_endings(crlf, text, eol, self.config);
        let repo = self.repo;
        let mut stored_blob = |buf: &mut Vec<u8>| {
            use gix::prelude::FindExt;
            repo.objects.find_blob(&stored, buf)?;
            Ok(Some(()))
        };
        let options = eol::convert_to_git::Options {
            round_trip_check: None,
            config: self.config,
        };
        // It fails only if the stored blob can't be read.
        let changed = eol::convert_to_git(contents, digest, out, &mut stored_blob, options);
        let mut changed = changed.map_err(|err| unreadable(repo, &err))?;
        if matches!(ident, StateRef::Set) {
            let mut undone = Vec::new();
            let input = if changed { &out[..] } else { contents };
            if ident::undo(input, &mut undone).map_err(git)? {
                *out = undone;
                changed = true;
            }
        }
        Ok(changed)
    }
}

/// What macros may add to the lines of all files. Each can use others twice, and gix needs
/// about 30 times as much memory for the result.
const EXPANDED_BYTES: usize = 4 << 20;

/// The macros that the files read so far define, and the text of a file for gix without any.
///
/// Measured with Nix 2.36.1, whose rules differ from those of Git: a line gets a macro as
/// it is defined at that line. If it isn't defined there, its definition at the end of the same
/// file counts, but less than any attribute that a line of the file names. The files of
/// the system and the user come first, then `.git/info/attributes`, then the tree's.
struct Macros {
    known: HashMap<Vec<u8>, Macro>,
    budget: usize,
}

#[derive(Default)]
struct Macro {
    /// Each after a space.
    attributes: Vec<u8>,
    /// Names that weren't defined yet.
    pending: Vec<Vec<u8>>,
}

impl Default for Macros {
    fn default() -> Self {
        let binary = Macro {
            attributes: b" -diff -merge -text".to_vec(),
            pending: Vec::new(),
        };
        Self {
            known: HashMap::from([(b"binary".to_vec(), binary)]),
            budget: EXPANDED_BYTES,
        }
    }
}

impl Macros {
    /// Put the attributes of a macro behind its name. Definitions count only if `define`.
    fn expand(&mut self, text: &[u8], define: bool) -> Result<Vec<u8>> {
        let text = text.strip_prefix(b"\xef\xbb\xbf").unwrap_or(text);
        let mut rules = Vec::with_capacity(text.len());
        let mut pending = Vec::new();
        for line in text.lines() {
            let line = line.trim_ascii_start();
            if line.is_empty() || line.starts_with(b"#") {
                continue;
            }
            if let Some(definition) = line.strip_prefix(b"[attr]") {
                if define {
                    let end = definition.iter().position(u8::is_ascii_whitespace);
                    let (name, attributes) = definition.split_at(end.unwrap_or(definition.len()));
                    let expanded = self.collect(attributes, define)?;
                    self.known.insert(name.to_vec(), expanded);
                }
                continue;
            }
            let (pattern, attributes) = line.split_at(pattern_end(line));
            let pattern = gix_pattern(pattern);
            let expanded = self.collect(attributes, define)?;
            push_rule(&mut rules, &pattern, &expanded.attributes);
            if !expanded.pending.is_empty() {
                pending.push((pattern, expanded.pending));
            }
        }
        // The last line that matches wins, so these come first.
        let mut out = Vec::new();
        for (pattern, names) in pending {
            let mut attributes = Vec::new();
            for found in names.iter().filter_map(|name| self.known.get(name)) {
                spend(&mut self.budget, found.attributes.len())?;
                attributes.extend_from_slice(&found.attributes);
            }
            if !attributes.is_empty() {
                push_rule(&mut out, &pattern, &attributes);
            }
        }
        for found in self.known.values_mut() {
            found.pending.clear();
        }
        out.append(&mut rules);
        Ok(out)
    }

    fn collect(&mut self, attributes: &[u8], define: bool) -> Result<Macro> {
        let mut out = Macro::default();
        for attribute in attributes.fields() {
            let name = attribute.strip_prefix(b"-").unwrap_or(attribute);
            let name = name.strip_prefix(b"!").unwrap_or(name);
            let name = name.split(|byte| *byte == b'=').next().unwrap_or_default();
            // gix would leave out the rest of the line.
            let valid = |byte: &u8| byte.is_ascii_alphanumeric() || b"-._".contains(byte);
            if name.is_empty() || !name.iter().all(valid) {
                continue;
            }
            out.attributes.push(b' ');
            out.attributes.extend_from_slice(attribute);
            if let Some(found) = self.known.get(attribute) {
                let names: usize = found.pending.iter().map(|name| name.len() + 24).sum();
                spend(&mut self.budget, found.attributes.len() + names)?;
                out.attributes.extend_from_slice(&found.attributes);
                out.pending.extend(found.pending.iter().cloned());
            } else if define && name == attribute {
                out.pending.push(name.to_vec());
            }
        }
        Ok(out)
    }
}

fn spend(budget: &mut usize, bytes: usize) -> Result<()> {
    *budget = budget
        .checked_sub(bytes)
        .ok_or_else(|| git("its macros expand to more than 4 MiB"))?;
    Ok(())
}

fn push_rule(out: &mut Vec<u8>, pattern: &[u8], attributes: &[u8]) {
    out.extend_from_slice(pattern);
    out.extend_from_slice(attributes);
    out.push(b'\n');
}

/// White space ends a pattern unless it's behind a backslash. Quotes mean nothing.
fn pattern_end(line: &[u8]) -> usize {
    let mut escaped = false;
    for (index, byte) in line.iter().enumerate() {
        if byte.is_ascii_whitespace() && !escaped {
            return index;
        }
        escaped = *byte == b'\\' && !escaped;
    }
    line.len()
}

/// The pattern as gix has to read it. Nix takes a leading `!` or quote literally.
fn gix_pattern(pattern: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(pattern.len());
    if matches!(pattern.first(), Some(b'!' | b'"')) {
        out.push(b'\\');
    }
    out.extend_from_slice(pattern);
    if pattern.iter().any(u8::is_ascii_whitespace) {
        // Only quotes keep white space.
        let escaped = out.replace(b"\\", b"\\\\").replace(b"\"", b"\\\"");
        out = [b"\"", escaped.as_slice(), b"\""].concat();
    }
    out
}

/// `core.autocrlf` and `core.eol`. Git refuses other values than its own, but Nix
/// goes on: it converts for the one and takes the platform's for the other.
fn configured_line_endings(config: &gix::config::Snapshot<'_>) -> Configuration {
    let auto_crlf = match config.try_boolean("core.autocrlf") {
        Ok(None | Some(false)) => AutoCrlf::Disabled,
        Ok(Some(true)) => AutoCrlf::Enabled,
        // "input" isn't a boolean, either. It differs only on checkout.
        Err(_) => AutoCrlf::Input,
    };
    let eol = config
        .string("core.eol")
        .and_then(|value| match value.as_bytes() {
            b"lf" => Some(Mode::Lf),
            b"crlf" => Some(Mode::CrLf),
            _ => None,
        });
    Configuration { auto_crlf, eol }
}

/// gitattributes(5): `text`, or else the older `crlf`, says whether a file has
/// line endings to convert, `eol` which, and the configuration decides the rest.
fn line_endings(
    crlf: StateRef<'_>,
    text: StateRef<'_>,
    eol: StateRef<'_>,
    config: Configuration,
) -> AttributesDigest {
    let digest = |state: StateRef<'_>| match state {
        StateRef::Set => Some(AttributesDigest::Text),
        StateRef::Unset => Some(AttributesDigest::Binary),
        StateRef::Value(value) => match value.as_bstr().as_bytes() {
            b"auto" => Some(AttributesDigest::TextAuto),
            b"input" => Some(AttributesDigest::TextInput),
            _ => None,
        },
        StateRef::Unspecified => None,
    };
    let eol = match eol {
        StateRef::Value(value) => match value.as_bstr().as_bytes() {
            b"lf" => Some(Mode::Lf),
            b"crlf" => Some(Mode::CrLf),
            _ => None,
        },
        _ => None,
    };
    match (digest(text).or_else(|| digest(crlf)), eol) {
        (Some(AttributesDigest::Binary), _) => AttributesDigest::Binary,
        (Some(AttributesDigest::TextAuto), Some(Mode::Lf)) => AttributesDigest::TextAutoInput,
        (Some(AttributesDigest::TextAuto), Some(Mode::CrLf)) => AttributesDigest::TextAutoCrlf,
        (_, Some(Mode::Lf)) => AttributesDigest::TextInput,
        (_, Some(Mode::CrLf)) => AttributesDigest::TextCrlf,
        (Some(AttributesDigest::Text), None) => config.to_eol().into(),
        (Some(digest), None) => digest,
        (None, None) => config.auto_crlf.into(),
    }
}

/// The message of gix for an object can name files outside of the repository.
fn unreadable(repo: &gix::Repository, err: &(dyn std::error::Error + 'static)) -> String {
    let reason = git_error::reason(repo.git_dir(), err);
    format!("reading the Git repository: {reason}")
}

fn git(err: impl std::fmt::Display) -> String {
    format!("reading Git's attributes: {err}")
}

#[cfg(test)]
mod tests {
    use super::Macros;

    fn expand(macros: &mut Macros, text: &str, define: bool) -> String {
        String::from_utf8(macros.expand(text.as_bytes(), define).unwrap()).unwrap()
    }

    #[test]
    fn a_macro_counts_as_defined_at_the_line() {
        let mut macros = Macros::default();
        let text = "[attr]m text\na m -x\n[attr]m -text\nb m\n";
        assert_eq!(expand(&mut macros, text, true), "a m text -x\nb m -text\n");
        // A later file goes on from there, and only the root's file defines any.
        let text = "[attr]m text\n  a m\r\n# m\n\nb binary !m\n";
        let expanded = "a m -text\nb binary -diff -merge -text !m\n";
        assert_eq!(expand(&mut macros, text, false), expanded);
    }

    #[test]
    fn a_later_definition_in_the_same_file_counts_less() {
        let mut macros = Macros::default();
        let text = "a m -text\n[attr]n m\nb n\n[attr]m text\n[attr]m eol=lf\n";
        let expanded = "a eol=lf\nb eol=lf\na m -text\nb n m\n";
        assert_eq!(expand(&mut macros, text, true), expanded);
        // `n` was complete at the end of its file.
        assert_eq!(expand(&mut macros, "[attr]m text\nb n\n", true), "b n m\n");
    }

    #[test]
    fn patterns_are_those_of_nix() {
        let text = "\u{feff}\"a b\" text\n!f text\na\\ \"b text\na\\\\ text\n";
        let expanded = "\\\"a text\n\\!f text\n\"a\\\\ \\\"b\" text\na\\\\ text\n";
        assert_eq!(expand(&mut Macros::default(), text, false), expanded);
    }

    #[test]
    fn macros_cannot_grow_without_end() {
        for first in ["[attr]m0 text\n", ""] {
            let mut text = first.to_owned();
            for index in 1..64 {
                let last = index - 1;
                text += &format!("[attr]m{index} m{last} m{last}\n");
            }
            let err = Macros::default().expand(text.as_bytes(), true).unwrap_err();
            assert!(err.contains("more than 4 MiB"), "{err}");
        }
        // Many lines with one large macro, 38 KB in all, defined before or behind them.
        let names: String = (0..3500).map(|index| format!(" a{index}")).collect();
        let (large, lines) = (format!("[attr]m{names}\n"), "x m\n".repeat(5000));
        for text in [format!("{large}{lines}"), format!("{lines}{large}")] {
            let err = Macros::default().expand(text.as_bytes(), true).unwrap_err();
            assert!(err.contains("more than 4 MiB"), "{err}");
        }
    }
}
