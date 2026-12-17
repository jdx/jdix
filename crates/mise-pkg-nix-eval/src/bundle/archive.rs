use super::{Bundle, MAX_PATH, Origin, Source};
use crate::{Error, Result, parse};
use mise_pkg_store::source::{Entry, LargeSource};
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::BTreeMap;
use std::io::ErrorKind;

// Imported closures borrow their syntax until evaluation ends. Only populate
// slots on demand, never copy or UTF-8 decode the rest of the archive.
pub(super) struct Archive<'a> {
    source: &'a LargeSource<'a>,
    root: String,
    slots: Vec<OnceCell<(String, Source<String>)>>,
    bytes: Cell<usize>,
    // Cache link traversal too. A directory has no file slot.
    paths: RefCell<BTreeMap<String, Option<usize>>>,
}

impl<'a> Bundle<'a> {
    pub(crate) fn archive_source(&self) -> Option<&'a LargeSource<'a>> {
        self.archive.as_ref().map(|archive| archive.source)
    }

    pub(crate) fn archive_root(&self) -> Option<&str> {
        self.archive.as_ref().map(|archive| archive.root.as_str())
    }

    pub(crate) fn from_archive(
        expression: &str,
        source: &'a LargeSource<'a>,
        limits: &crate::archive::Limits,
    ) -> Result<(Self, parse::Expr)> {
        let bytes = limits
            .bytes
            .checked_sub(expression.len())
            .ok_or(Error::Limit)?;
        let state = parse::ParseState::archive(limits.tokens, limits.module_bytes);
        let expr = parse::parse_file(expression, Some(Origin::root()), &state)?;
        Ok((
            Self {
                trees: Vec::new(),
                remaining_files: 0,
                remaining_bytes: 0,
                state,
                archive: Some(Archive {
                    source,
                    root: source.source_path().map_err(|_| Error::InvalidSourcePath)?,
                    slots: (1..limits.files).map(|_| OnceCell::new()).collect(),
                    bytes: Cell::new(bytes),
                    paths: RefCell::default(),
                }),
            },
            expr,
        ))
    }
}

impl<'a> Archive<'a> {
    pub(super) fn get(&self, path: &str, import: bool) -> Result<(&str, &Source<String>)> {
        match self.lookup(path)? {
            Some(slot) => Ok(slot),
            None if import => {
                let default = if path.is_empty() {
                    "default.nix".into()
                } else {
                    format!("{path}/default.nix")
                };
                self.lookup(&default)?.ok_or(Error::MissingSource(default))
            }
            None => Err(Error::MissingSource(path.into())),
        }
    }

    fn lookup(&self, path: &str) -> Result<Option<(&str, &Source<String>)>> {
        if path.len() > MAX_PATH {
            return Err(Error::InvalidSourcePath);
        }
        let mut paths = self.paths.borrow_mut();
        let index = match paths.get(path) {
            Some(index) => *index,
            None => {
                if paths.len() >= 2 * (self.slots.len() + 1) {
                    return Err(Error::Limit);
                }
                let (name, entry) = self.source.resolve(path).map_err(|e| match e.kind() {
                    ErrorKind::NotFound => Error::MissingSource(path.into()),
                    _ => Error::InvalidSourcePath,
                })?;
                let index = match entry {
                    Entry::Directory => None,
                    Entry::Regular { contents, .. } => Some(self.admit(name, contents)?),
                    Entry::Symlink { .. } => return Err(Error::InvalidSourcePath),
                };
                paths.insert(path.into(), index);
                index
            }
        };
        Ok(index.map(|i| {
            let (name, file) = self.slots[i].get().expect("admitted file");
            (name.as_str(), file)
        }))
    }

    fn admit(&self, name: String, contents: &'a [u8]) -> Result<usize> {
        // resolve() confines the canonical path to this archive. A symlink
        // can name entries that cannot be spelled as a Nix path literal.
        if name.len() > MAX_PATH {
            return Err(Error::InvalidSourcePath);
        }
        for (i, slot) in self.slots.iter().enumerate() {
            if let Some((existing, _)) = slot.get() {
                if *existing == name {
                    return Ok(i);
                }
                continue;
            }
            let left = self
                .bytes
                .get()
                .checked_sub(contents.len())
                .ok_or(Error::Limit)?;
            let text = std::str::from_utf8(contents)
                .map_err(|_| Error::Unsupported("non-UTF-8 source"))?;
            self.bytes.set(left);
            slot.get_or_init(|| {
                (
                    name,
                    Source {
                        text: text.to_owned(),
                        expr: OnceCell::new(),
                    },
                )
            });
            return Ok(i);
        }
        Err(Error::Limit)
    }
}
