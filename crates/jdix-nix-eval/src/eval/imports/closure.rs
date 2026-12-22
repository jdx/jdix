//! Reads of other objects in the runtime closure of an imported output.
use super::directory::entry_kind;
use super::{Eval, FileOrigin, Head, SourceFile, Thunk};
use crate::bundle::TreeId;
use crate::eval::Primitive;
use crate::{Error, Result};
use jdix_store::source::{ClosureEntry, ClosureFiles, ClosureLocation, ClosureSize, ClosureVisit};
use std::io::{Error as IoError, ErrorKind};
use std::rc::Rc;

/// A path in an object of a closure that this evaluation may read.
pub(super) struct ClosurePath<'a> {
    files: &'a ClosureFiles,
    store_path: String,
    path: String,
}

impl From<ClosureEntry> for super::directory::Kind {
    fn from(entry: ClosureEntry) -> Self {
        match entry {
            ClosureEntry::Directory => Self::Directory,
            ClosureEntry::Regular => Self::Regular,
            ClosureEntry::Symlink => Self::Symlink,
        }
    }
}

impl<'a> Eval<'a> {
    /// The object and path that a store path string names. Once Nix 2.36 has
    /// read an imported output, its complete closure is readable by path, with
    /// or without string context. `None` before that, and for other objects.
    pub(super) fn closure_text(&mut self, text: &str) -> Result<Option<ClosurePath<'a>>> {
        let Some(imports) = self.imports.as_ref() else {
            return Ok(None);
        };
        let bundle = imports.bundle;
        self.charge(128 + text.len())?;
        let parts = super::directory::lexical_parts(text);
        let ["nix", "store", name, path @ ..] = parts.as_slice() else {
            return Ok(None);
        };
        let store_path = format!("/nix/store/{name}");
        let Some(files) = bundle.read_closure(&store_path) else {
            return Ok(None);
        };
        Ok(Some(ClosurePath {
            files,
            store_path,
            path: path.join("/"),
        }))
    }

    /// The same path in the output's closure, where links can lead to other
    /// objects. The archive of the output alone refuses such links.
    pub(super) fn closure_link(&self, tree: TreeId, path: &str) -> Option<ClosurePath<'a>> {
        let (files, root) = self.imports.as_ref()?.bundle.imported_closure(tree)?;
        Some(ClosurePath {
            files,
            store_path: root.into(),
            path: path.into(),
        })
    }

    fn resolve_closure(
        &mut self,
        at: &ClosurePath<'a>,
        follow_final: bool,
    ) -> Result<std::result::Result<ClosureLocation<'a>, ErrorKind>> {
        let bundle = self
            .imports
            .as_ref()
            .ok_or(Error::InvalidSourcePath)?
            .bundle;
        let mut failed = None;
        let found = at
            .files
            .resolve(&at.store_path, &at.path, follow_final, |visit| {
                let step = match visit {
                    ClosureVisit::Index(object, max) => {
                        if let Some(entries) = bundle.closure_allowance(object) {
                            *max = ClosureSize {
                                entries,
                                bytes: self.budget as u64,
                            };
                        }
                        Ok(())
                    }
                    ClosureVisit::Bytes(bytes) => self.charge(32 + bytes),
                    ClosureVisit::Object(path, object, size) => bundle
                        .record_closure_object(path, object, size)
                        .and_then(|read| self.charge(512 + read)),
                };
                step.map_err(|error| {
                    failed = Some(error);
                    IoError::from(ErrorKind::QuotaExceeded)
                })
            });
        if let Some(error) = failed {
            return Err(error);
        }
        match found {
            Ok(found) => Ok(Ok(found)),
            Err(error) => match error.kind() {
                kind @ (ErrorKind::NotFound | ErrorKind::NotADirectory) => Ok(Err(kind)),
                ErrorKind::QuotaExceeded => Err(Error::Limit),
                ErrorKind::InvalidData => Err(Error::Unsupported(
                    "path outside the closure of an imported output",
                )),
                _ => Err(Error::SourceRead(error.to_string())),
            },
        }
    }

    pub(super) fn closure_query(
        &mut self,
        op: Primitive,
        at: &ClosurePath<'a>,
        require_dir: bool,
    ) -> Result<Head<'a>> {
        let exists = matches!(op, Primitive::PathExists);
        let follow_final = matches!(op, Primitive::ReadDir) || exists && require_dir;
        let found = match self.resolve_closure(at, follow_final)? {
            Ok(found) => found,
            Err(_) if exists => return Ok(Head::Bool(false)),
            Err(ErrorKind::NotFound) => return Err(Error::MissingSource(at.path.clone())),
            Err(_) => return Err(Error::InvalidSourcePath),
        };
        if exists {
            return Ok(Head::Bool(
                !require_dir || found.entry == ClosureEntry::Directory,
            ));
        }
        if matches!(op, Primitive::ReadFileType) {
            // Nix 2.36 rejects symlink ancestors in this query.
            if found.store_path != at.store_path || found.path != at.path {
                return Err(Error::InvalidSourcePath);
            }
            return Ok(Head::String(entry_kind(found.entry).into()));
        }
        if found.entry != ClosureEntry::Directory {
            return Err(Error::Type("directory for readDir"));
        }
        let mut over = false;
        let children = at.files.read_dir(&found, |bytes| {
            self.charge(192 + 2 * bytes).map_err(|_| {
                over = true;
                ErrorKind::QuotaExceeded.into()
            })
        });
        if over {
            return Err(Error::Limit);
        }
        let fields: Vec<_> = children
            .map_err(|error| Error::SourceRead(error.to_string()))?
            .into_iter()
            .map(|(name, entry)| {
                let kind = Head::String(entry_kind(entry).into());
                (name.as_str().into(), self.push(Thunk::Done(kind)))
            })
            .collect();
        Ok(Head::Set(Rc::new(fields.into())))
    }

    /// Read a regular file. The references of the object that holds it, not
    /// those of the imported output, give the text its string context.
    pub(super) fn closure_file(&mut self, at: &ClosurePath<'a>) -> Result<SourceFile<'static>> {
        let found = match self.resolve_closure(at, true)? {
            Ok(found) => found,
            Err(ErrorKind::NotFound) => return Err(Error::MissingSource(at.path.clone())),
            Err(_) => return Err(Error::InvalidSourcePath),
        };
        if found.entry != ClosureEntry::Regular {
            return Err(Error::InvalidSourcePath);
        }
        let bundle = self
            .imports
            .as_ref()
            .ok_or(Error::InvalidSourcePath)?
            .bundle;
        let mut over = false;
        let bytes = at.files.read(&found, |len| {
            usize::try_from(len)
                .map_err(|_| Error::Limit)
                .and_then(|len| {
                    self.charge(len)?;
                    bundle.charge_file(len)
                })
                .map_err(|_| {
                    over = true;
                    ErrorKind::QuotaExceeded.into()
                })
        });
        if over {
            return Err(Error::Limit);
        }
        let bytes = bytes.map_err(|error| Error::SourceRead(error.to_string()))?;
        Ok(SourceFile {
            bytes: bytes.into(),
            origin: FileOrigin::Object(found.object.references.clone()),
        })
    }
}
