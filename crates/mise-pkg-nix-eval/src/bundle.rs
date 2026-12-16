use crate::parse::{self, Expr};
use crate::{Error, Result};
use std::cell::{Cell, OnceCell};
use std::collections::BTreeMap;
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
    remaining_tokens: Cell<usize>,
}

impl<'a> Bundle<'a> {
    pub(crate) fn new(sources: &'a BTreeMap<String, String>) -> Result<Self> {
        if sources.len() > MAX_FILES {
            return Err(Error::Limit);
        }
        let mut remaining = parse::MAX_SOURCE;
        let mut files = BTreeMap::new();
        for (path, text) in sources {
            remaining = remaining.checked_sub(text.len()).ok_or(Error::Limit)?;
            if path.len() > MAX_PATH || !valid_name(path) {
                return Err(Error::InvalidSourcePath);
            }
            // A virtual entry cannot be both a file and a directory.
            if path
                .match_indices('/')
                .any(|(i, _)| sources.contains_key(&path[..i]))
            {
                return Err(Error::InvalidSourcePath);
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
            remaining_tokens: Cell::new(parse::MAX_TOKENS),
        })
    }

    pub(crate) fn load(&self, path: &str) -> Result<(&str, &Expr)> {
        let (name, source) = self
            .files
            .get_key_value(path)
            .or_else(|| {
                self.files
                    .get_key_value(format!("{path}/default.nix").as_str())
            })
            .ok_or_else(|| Error::MissingSource(path.to_owned()))?;
        let expr = source
            .expr
            .get_or_init(|| parse::parse_file(source.text, Some(name), &self.remaining_tokens))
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
        // A prefix always ends at a slash. Each leading ../ must consume
        // exactly one directory of the importer, on every host platform.
        let mut slashes = importer.rmatch_indices('/');
        let mut prefix_len = slashes.next().map_or(0, |(i, _)| i + 1);
        let mut tail = relative;
        if let Some(rest) = tail.strip_prefix("./") {
            tail = rest;
        } else if tail.starts_with("../") {
            while let Some(rest) = tail.strip_prefix("../") {
                if prefix_len == 0 {
                    return Err(Error::InvalidSourcePath);
                }
                prefix_len = slashes.next().map_or(0, |(i, _)| i + 1);
                tail = rest;
            }
        } else {
            return Err(Error::InvalidSourcePath);
        }
        if prefix_len + tail.len() > MAX_PATH || !valid_name(tail) {
            return Err(Error::InvalidSourcePath);
        }
        Ok(Self {
            importer,
            prefix_len,
            tail: tail.to_owned(),
        })
    }

    pub(crate) fn name(&self) -> String {
        format!("{}{}", &self.importer[..self.prefix_len], self.tail)
    }
}
