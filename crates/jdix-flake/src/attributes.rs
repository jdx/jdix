//! Undo what Git changed in a file on checkout: line endings and `$Id$`, see
//! gitattributes(5).
//!
//! jdix reads the attribute files itself and leaves the matching to gix, which stops
//! at a file that it can't read, where Git and Nix go on, and waits for a pipe.
use crate::gitconfig::read_attributes;
use crate::{Error, Result};
use gix::attrs::search::{MetadataCollection, Outcome};
use gix::attrs::{Search, Source, StateRef};
use gix::bstr::{BStr, BString, ByteSlice};
use gix::filter::plumbing::{
    eol::{self, AttributesDigest, AutoCrlf, Configuration, Mode},
    ident,
};
use gix::glob::pattern::Case;
use gix::index;
use std::path::{Path, PathBuf};

pub(crate) struct Attributes<'a> {
    repo: &'a gix::Repository,
    root: &'a Path,
    index: &'a index::File,
    names: MetadataCollection,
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
    pub(crate) skipped: Vec<PathBuf>,
}

impl<'a> Attributes<'a> {
    pub(crate) fn new(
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
        let mut skipped = Vec::new();
        let mut shared =
            Search::new_globals([] as [PathBuf; 0], &mut Vec::new(), &mut names).map_err(git)?;
        let mut own = Search::default();
        let mut add = |search: &mut Search, path: PathBuf| -> Result<()> {
            if let Some(text) = read_attributes(&path, &mut skipped)? {
                search
                    .add_patterns_buffer(&text, path, None, &mut names, true)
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
                let blob = self.repo.find_blob(entry.id).map_err(git)?;
                text = Some(blob.data.clone());
            }
            // An empty list for a directory without a file, so that there is one to pop.
            let text = text.unwrap_or_default();
            let top = directory.is_empty();
            self.tree
                .add_patterns_buffer(
                    &text,
                    relative.into_owned(),
                    Some(Path::new("")),
                    &mut self.names,
                    top,
                )
                .map_err(git)?;
            self.directories.push(BString::from(*directory));
        }
        Ok(())
    }

    /// Convert a file as Git does before it stores it. False if it stays as it is.
    pub(crate) fn convert(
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
        let mut changed =
            eol::convert_to_git(contents, digest, out, &mut stored_blob, options).map_err(git)?;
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

fn git(err: impl std::fmt::Display) -> Error {
    Error::msg(format!("reading Git's attributes: {err}"))
}
