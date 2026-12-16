use crate::parse::{self, Expr};
use crate::{Error, Result};
use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

pub(crate) const ROOT: &str = "flake.nix";
const MAX_FILES: usize = 128;
const MAX_PATH: usize = 512;

// The arena owns parsed expressions for one plan. Closures can borrow a file
// even after its import returns. No source or result is shared between callers.
struct Source<'a> {
    text: &'a str,
    expr: OnceCell<Result<Expr>>,
}

pub(crate) struct Bundle<'a> {
    files: BTreeMap<&'a str, Source<'a>>,
    directories: BTreeSet<&'a str>,
    state: parse::ParseState,
}

impl<'a> Bundle<'a> {
    pub(crate) fn new(sources: &'a BTreeMap<String, String>) -> Result<Self> {
        if sources.len() > MAX_FILES {
            return Err(Error::Limit);
        }
        let mut remaining = parse::MAX_SOURCE;
        let mut files = BTreeMap::new();
        let mut directories = BTreeSet::new();
        for (path, text) in sources {
            remaining = remaining.checked_sub(text.len()).ok_or(Error::Limit)?;
            if path.len() > MAX_PATH || !valid_name(path) {
                return Err(Error::InvalidSourcePath);
            }
            // A virtual entry cannot be both a file and a directory.
            for (i, _) in path.match_indices('/') {
                let directory = &path[..i];
                if sources.contains_key(directory) {
                    return Err(Error::InvalidSourcePath);
                }
                directories.insert(directory);
            }
            files.insert(
                path.as_str(),
                Source {
                    text,
                    expr: OnceCell::new(),
                },
            );
        }
        if !files.contains_key(ROOT) {
            return Err(Error::MissingSource(ROOT.to_owned()));
        }
        Ok(Self {
            files,
            directories,
            state: parse::ParseState::new(),
        })
    }

    pub(crate) fn load(&self, path: &str) -> Result<(&str, &Expr)> {
        let default;
        let path = if path.is_empty() {
            "default.nix"
        } else if self.directories.contains(path) {
            default = format!("{path}/default.nix");
            &default
        } else {
            path
        };
        let (name, source) = self
            .files
            .get_key_value(path)
            .ok_or_else(|| Error::MissingSource(path.to_owned()))?;
        let expr = source
            .expr
            .get_or_init(|| parse::parse_file(source.text, Some(name), &self.state))
            .as_ref()
            .map_err(Clone::clone)?;
        Ok((name, expr))
    }
}

fn valid_name(path: &str) -> bool {
    path.split('/').all(|part| {
        !matches!(part, "" | "." | "..")
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"+-._".contains(&b))
    })
}

// Validate the literal while parsing its file, without looking up its target.
// Share the importer instead of copying a long directory into every path.
pub(crate) struct SourcePath {
    importer: Rc<str>,
    prefix_len: usize,
    tail: String,
}

impl SourcePath {
    pub(crate) fn parse(importer: Rc<str>, relative: &str) -> Result<Self> {
        if !relative.starts_with("./") && !relative.starts_with("../") {
            return Err(Error::InvalidSourcePath);
        }
        // Normalize lexically before lookup. A parent first cancels a literal
        // component, then consumes a directory of the defining file. Never
        // allow even a temporary escape from the bundle.
        let mut slashes = importer.rmatch_indices('/');
        let mut prefix_len = slashes.next().map_or(0, |(i, _)| i + 1);
        let mut tail = String::new();
        for part in relative.split('/') {
            match part {
                "." => {}
                ".." if !tail.is_empty() => tail.truncate(tail.rfind('/').unwrap_or(0)),
                ".." if prefix_len > 0 => {
                    prefix_len = slashes.next().map_or(0, |(i, _)| i + 1);
                }
                part if valid_name(part) => {
                    if !tail.is_empty() {
                        tail.push('/');
                    }
                    tail.push_str(part);
                }
                _ => return Err(Error::InvalidSourcePath),
            }
        }
        if tail.is_empty() {
            // Drop the separator. The root directory has the empty name.
            prefix_len = prefix_len.saturating_sub(1);
        }
        if prefix_len + tail.len() > MAX_PATH {
            return Err(Error::InvalidSourcePath);
        }
        Ok(Self {
            importer,
            prefix_len,
            tail,
        })
    }

    pub(crate) fn name(&self) -> String {
        format!("{}{}", &self.importer[..self.prefix_len], self.tail)
    }
}
