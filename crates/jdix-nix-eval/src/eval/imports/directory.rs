use super::{Eval, Head, Id, Thunk};
use crate::bundle::{SourcePath, TreeId};
use crate::eval::Primitive;
use crate::eval::context::{ArchiveCopy, Context};
use crate::{Error, Result};
use jdix_store::source::{Entry, LargeSource};
use std::io::ErrorKind;
use std::rc::Rc;

pub(super) enum Kind {
    Directory,
    Regular,
    Symlink,
}

impl From<&Entry<'_>> for Kind {
    fn from(entry: &Entry<'_>) -> Self {
        match entry {
            Entry::Directory => Self::Directory,
            Entry::Regular { .. } => Self::Regular,
            Entry::Symlink { .. } => Self::Symlink,
        }
    }
}

pub(super) fn entry_kind(entry: impl Into<Kind>) -> &'static str {
    match entry.into() {
        Kind::Directory => "directory",
        Kind::Regular => "regular",
        Kind::Symlink => "symlink",
    }
}

impl<'a> Eval<'a> {
    /// True when paths resolve inside verified archives.
    pub(in crate::eval) fn archive_mode(&self) -> bool {
        self.imports
            .as_ref()
            .is_some_and(|imports| imports.bundle.is_archive())
    }

    /// True when paths resolve inside either verified archives or a local
    /// directory (for `eval --file`).
    pub(in crate::eval) fn path_mode(&self) -> bool {
        self.imports
            .as_ref()
            .is_some_and(|imports| imports.bundle.has_source_paths())
    }

    /// Display root for a verified archive tree or the local directory root.
    pub(in crate::eval) fn source_root(&self, tree: TreeId) -> Result<&'a str> {
        if let Some(local) = self
            .imports
            .as_ref()
            .and_then(|imports| imports.bundle.local_root(tree))
        {
            return Ok(local);
        }
        Ok(self.archive(tree)?.1)
    }

    /// True when a copy of this tree's root keeps the root's whole store
    /// name, as in Nix: inside a flake closure, and for any filtered copy.
    pub(in crate::eval) fn copy_keeps_root_name(&self, tree: TreeId) -> bool {
        self.identities.records.is_some()
            || self
                .imports
                .as_ref()
                .is_some_and(|imports| imports.bundle.filtered_copy(tree).is_some())
    }

    /// The archive tree named by a logical store path string, and the
    /// relative path inside it.
    pub(in crate::eval) fn archive_tree_of<'t>(&self, text: &'t str) -> Option<(TreeId, &'t str)> {
        self.imports.as_ref()?.bundle.archive_tree(text)
    }

    /// Resolve a string, or a set coerced through `outPath`, that names a
    /// complete verified archive or a path inside one, such as a flake
    /// input. Only the evaluator issues that authority: a copy of a typed
    /// directory or a locked input's `outPath`, possibly extended by
    /// concatenation. Plain text and reconstructed contexts return None.
    pub(in crate::eval) fn archive_string_path(
        &mut self,
        value: Head<'a>,
        depth: usize,
    ) -> Result<Option<Rc<SourcePath>>> {
        Ok(self
            .archive_string_path_inner(value, depth)?
            .map(|(literal, _)| literal))
    }

    fn archive_string_path_inner(
        &mut self,
        value: Head<'a>,
        depth: usize,
    ) -> Result<Option<(Rc<SourcePath>, bool)>> {
        if !self.archive_mode() {
            return Ok(None);
        }
        let value = match value {
            Head::Set(fields) => {
                // Nix gives a custom coercion hook precedence over outPath.
                // Don't silently skip one or trust its string result.
                if self.lookup(&fields, "__toString")?.is_some() {
                    return Err(Error::Unsupported("custom import coercion"));
                }
                let Some(id) = self.lookup(&fields, "outPath")? else {
                    return Ok(None);
                };
                match self.force(id, depth + 1)? {
                    // A typed path keeps the authority it already has.
                    Head::Path(literal) => return Ok(Some((literal, false))),
                    other => other,
                }
            }
            other => other,
        };
        let Head::ContextString(text, context) = value else {
            return Ok(None);
        };
        let require_dir = requires_directory(&text);
        if let Some((reference, path)) = self.output_path(&text, &context)? {
            let bundle = self
                .imports
                .as_ref()
                .ok_or(Error::InvalidSourcePath)?
                .bundle;
            if let Some((tree, rest)) =
                bundle.imported_output(reference.drv, reference.output, &path)?
            {
                self.charge(512 + rest.len())?;
                return Ok(Some((
                    Rc::new(SourcePath::archive_entry(tree, rest)?),
                    require_dir,
                )));
            }
            return Err(Error::UnrealizedOutput {
                drv_path: reference.drv.into(),
                output: reference.output.into(),
            });
        }
        self.charge(128 + text.len())?;
        let Some((root, deps)) = context.first_key_value() else {
            return Ok(None);
        };
        if context.len() != 1 || !deps.path {
            return Ok(None);
        }
        let Some(suffix) = text.strip_prefix(root.as_ref()) else {
            return Ok(None);
        };
        let rest = match suffix.strip_prefix('/') {
            Some(rest) => rest,
            None if suffix.is_empty() => suffix,
            None => return Ok(None),
        };
        let bundle = self
            .imports
            .as_ref()
            .ok_or(Error::InvalidSourcePath)?
            .bundle;
        let target = match &deps.archive_copy {
            None => return Ok(None),
            Some(ArchiveCopy::Root(origin)) => {
                bundle.copy_tree(*origin, root, bundle.filtered_copy(*origin).is_some())
            }
            Some(ArchiveCopy::Subpath(path)) => {
                self.charge(512 + path.target_len())?;
                let (origin, relative) = path.target();
                if let Some(tree) = bundle.copy_tree(origin, root, false) {
                    Some(tree)
                } else {
                    let name = relative.rsplit('/').next().unwrap_or_default();
                    bundle.register_directory_copy(origin, &relative, name, root, |bytes| {
                        self.charge(bytes + 32)
                            .map_err(|_| ErrorKind::QuotaExceeded.into())
                    })?;
                    bundle.copy_tree(origin, root, false)
                }
            }
            Some(ArchiveCopy::Named(path, name)) => {
                self.charge(512 + path.target_len() + name.len())?;
                let (origin, relative) = path.target();
                if let Some(tree) = bundle.copy_tree(origin, root, false) {
                    Some(tree)
                } else {
                    bundle.register_directory_copy(origin, &relative, name, root, |bytes| {
                        self.charge(bytes + 32)
                            .map_err(|_| ErrorKind::QuotaExceeded.into())
                    })?;
                    bundle.copy_tree(origin, root, false)
                }
            }
            Some(ArchiveCopy::Filtered(copy)) => {
                if let Some(tree) = bundle.copy_tree(copy.tree, root, true) {
                    Some(tree)
                } else {
                    self.charge(512 + copy.path.len())?;
                    bundle.register_filtered_copy(copy, root, |bytes| {
                        self.charge(bytes + 32)
                            .map_err(|_| ErrorKind::QuotaExceeded.into())
                    })?;
                    bundle.copy_tree(copy.tree, root, true)
                }
            }
        };
        let Some(tree) = target else { return Ok(None) };
        // A fetchTree user can supply "." as the default subdirectory.
        // Strip only this leading component after authenticating the root.
        // archive_entry still rejects parent, empty and interior dot components.
        let rest = match deps.archive_copy {
            // Keep a bare `./`, whose empty component stays invalid below.
            Some(ArchiveCopy::Root(_)) => rest
                .strip_prefix("./")
                .filter(|rest| !rest.is_empty())
                .unwrap_or(rest),
            _ => rest,
        };
        // Nix 2.36 resolves `.`, `..` and empty components of a store
        // path string lexically, as in naersk's `readDir "${root}/."` and
        // blueprint's `"${self}/nix/" + "/packages"`, and the literal `../..`
        // kept in the `outPath` of a relative input. `..` never leaves the
        // copy. The result is never longer than `rest`, whose size the
        // archive check then bounds.
        if crate::bundle::needs_lexical_join(rest) {
            let Some(kept) = crate::bundle::lexical_join(String::new(), rest) else {
                return Ok(None);
            };
            return Ok(SourcePath::archive_entry(tree, &kept)
                .ok()
                .map(|entry| (Rc::new(entry), require_dir)));
        }
        Ok(SourcePath::archive_entry(tree, rest)
            .ok()
            .map(|entry| (Rc::new(entry), require_dir)))
    }

    /// The verified source and logical store path of an archive tree.
    /// Returning the path exposes the identity of the whole tree, so a
    /// traced root records it. See [Self::archive_source] and
    /// [Self::archive_unobserved].
    pub(in crate::eval) fn archive(&self, tree: TreeId) -> Result<(&'a LargeSource<'a>, &'a str)> {
        let (source, root) = self.archive_unobserved(tree)?;
        source.record_identity();
        Ok((source, root))
    }

    /// The verified source of an archive tree, for reads that the source
    /// index records itself.
    pub(in crate::eval) fn archive_source(&self, tree: TreeId) -> Result<&'a LargeSource<'a>> {
        self.archive_unobserved(tree).map(|(source, _)| source)
    }

    /// Like [Self::archive], without recording that the tree's identity was
    /// exposed. Only for callers whose use of the path is covered by the
    /// reads they make, such as naming a copy of the complete tree.
    pub(in crate::eval) fn archive_unobserved(
        &self,
        tree: TreeId,
    ) -> Result<(&'a LargeSource<'a>, &'a str)> {
        self.imports
            .as_ref()
            .and_then(|imports| imports.bundle.archive(tree))
            .ok_or(Error::InvalidSourcePath)
    }

    pub(in crate::eval) fn archive_query(
        &mut self,
        op: Primitive,
        arg: Id,
        depth: usize,
    ) -> Result<Head<'a>> {
        let mut require_dir = false;
        let literal = match self.force(arg, depth)? {
            Head::Path(literal) => literal,
            // An inert path, such as repeated dirOf above a source tree.
            // poetry2nix walks up to / looking for .gitignore files.
            Head::LexicalPath(text, _) if matches!(op, Primitive::PathExists) => {
                return self.absent_outside_store(&text);
            }
            // Nix 2.36 reads directories and file types through the same
            // lexical `toString ./path` strings, as numtide/devshell's
            // `importTree` does.
            Head::String(text) if text.origin.is_some() => {
                require_dir = matches!(op, Primitive::PathExists) && requires_directory(&text);
                self.lexical_source_path(&text)?
            }
            value => match self.archive_string_path_inner(value.clone(), depth)? {
                Some((literal, needs_dir)) => {
                    require_dir = matches!(op, Primitive::PathExists) && needs_dir;
                    literal
                }
                None => match value {
                    Head::String(text) if text.starts_with('/') => {
                        return self.unissued_path(op, &text);
                    }
                    // opam-nix looks for `"${dirOf opamFile}/url"` beside a
                    // `toFile` result.
                    Head::ContextString(text, context) if text.starts_with('/') => {
                        self.charge(32 * context.len())?;
                        if !context.names_only_paths() {
                            return Err(Error::Unsupported(
                                if matches!(op, Primitive::PathExists) {
                                    "pathExists on a string that depends on a derivation"
                                } else {
                                    "expected an archive path"
                                },
                            ));
                        }
                        if matches!(op, Primitive::PathExists) && renames_copy(&text, &context) {
                            return Ok(Head::Bool(false));
                        }
                        return self.unissued_path(op, &text);
                    }
                    // opam-nix looks for `"${dirOf opamFile}/url"` beside a
                    // `toFile` result.
                    Head::ContextString(text, context)
                        if matches!(op, Primitive::PathExists) && text.starts_with('/') =>
                    {
                        self.charge(32 * context.len())?;
                        if !context.names_only_paths() {
                            return Err(Error::Unsupported(
                                "pathExists on a string that depends on a derivation",
                            ));
                        }
                        return self.absent_outside_store(&text);
                    }
                    _ => return Err(Error::Unsupported("expected an archive path")),
                },
            },
        };
        self.charge(128 + literal.target_len())?;
        let (tree, path) = literal.target();
        let source = self.archive_source(tree)?;
        // Only readDir follows the final link, unless pathExists checks a
        // trailing `/` or `/.` (which requires the resolved target to be a
        // directory). Otherwise pathExists and readFileType inspect the entry
        // itself, including a dangling symlink.
        let exists = matches!(op, Primitive::PathExists);
        let follow_final = matches!(op, Primitive::ReadDir) || require_dir;
        let resolved = source.resolve_metered(&path, follow_final, |bytes| {
            self.charge(32 + bytes)
                .map_err(|_| ErrorKind::QuotaExceeded.into())
        });
        let dir = match resolved {
            Ok((_, entry)) if exists => {
                return Ok(Head::Bool(
                    !require_dir || matches!(entry, Entry::Directory),
                ));
            }
            Ok((name, entry)) if matches!(op, Primitive::ReadFileType) => {
                // Nix 2.36 rejects symlink ancestors in this query.
                if name != path {
                    return Err(Error::InvalidSourcePath);
                }
                return Ok(Head::String(entry_kind(&entry).into()));
            }
            Ok((name, Entry::Directory)) => name,
            Ok(_) => return Err(Error::Type("directory for readDir")),
            Err(err) => {
                return match err.kind() {
                    ErrorKind::NotFound | ErrorKind::NotADirectory if exists => {
                        Ok(Head::Bool(false))
                    }
                    ErrorKind::NotFound => Err(Error::MissingSource(path)),
                    ErrorKind::QuotaExceeded => Err(Error::Limit),
                    _ => match self.closure_link(tree, &path) {
                        Some(at) => self.closure_query(op, &at, require_dir),
                        None => Err(Error::InvalidSourcePath),
                    },
                };
            }
        };
        // Reopening this canonical directory walks its prefixes without
        // following links. The iterator skips entire descendant subtrees.
        self.charge((dir.len() + 32) * (dir.split('/').count() + 1))?;
        let children = source
            .read_dir(&dir)
            .map_err(|_| Error::InvalidSourcePath)?;
        let mut fields = Vec::new();
        for (name, child) in children {
            self.charge(192 + dir.len() + 2 * name.len())?;
            let key = std::str::from_utf8(name)
                .map_err(|_| Error::Unsupported("non-UTF-8 directory entry"))?;
            let kind = entry_kind(&child);
            // The store supplies unique names in byte order.
            let id = self.push(Thunk::Done(Head::String(kind.into())));
            fields.push((key.into(), id));
        }
        Ok(Head::Set(Rc::new(fields.into())))
    }

    // Text that the evaluator didn't issue as a path. It can still name an
    // object in the closure of an output that this evaluation read.
    fn unissued_path(&mut self, op: Primitive, text: &str) -> Result<Head<'a>> {
        if let Some(at) = self.closure_text(text)? {
            return self.closure_query(op, &at, requires_directory(text));
        }
        if matches!(op, Primitive::PathExists) {
            return self.absent_outside_store(text);
        }
        Err(Error::Unsupported("expected an archive path"))
    }

    // Pure evaluation denies access to absolute paths outside its inputs,
    // and pathExists reports a denied path as missing. Never consult the
    // host. Nix 2.36 gives the same answer for a string whose context names
    // only paths. It builds a derivation output in the context first, so
    // callers refuse those strings.
    fn absent_outside_store(&mut self, text: &str) -> Result<Head<'a>> {
        self.charge(128 + text.len())?;
        let parts = lexical_parts(text);
        // Pure evaluation in Nix 2.36 reports the root and the store
        // directory, but no other path outside the store. A name without a
        // store hash is missing even if the directory has such an entry.
        // One with a hash exists once the evaluation has produced it, which
        // is not tracked here.
        Ok(Head::Bool(match parts.as_slice() {
            [] | ["nix", "store"] => true,
            ["nix", "store", name, ..] if store_hash_prefix(name) => {
                return Err(Error::Unsupported("pathExists on a store path string"));
            }
            _ => false,
        }))
    }
}

// Resolve . and .. lexically, as Nix does for a path string.
pub(super) fn lexical_parts(text: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    for part in text.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            _ => parts.push(part),
        }
    }
    parts
}

// Trailing `/` or `/.` on a path string requires the resolved entry to be a
// directory, following a final symlink just as POSIX stat does.
fn requires_directory(text: &str) -> bool {
    text.ends_with('/') || text.ends_with("/.")
}

// Whether a path string has the store hash of a copy in its context but
// another name, as in zig2nix's `"${./build.zig.zon}2json-lock"`. A store
// hash covers the name, so no store object can have both, and Nix 2.36
// reports the path as missing even if the store directory has such an entry.
// Only a copy this evaluation issued proves the hash: appendContext can name
// any store path.
fn renames_copy(text: &str, context: &Context) -> bool {
    let parts = lexical_parts(text);
    let ["nix", "store", name, ..] = parts.as_slice() else {
        return false;
    };
    store_hash_prefix(name)
        && context.iter().any(|(root, deps)| {
            deps.archive_copy.is_some()
                && matches!(lexical_parts(root).as_slice(), ["nix", "store", copy]
                    if store_hash_prefix(copy) && copy[..32] == name[..32] && copy != name)
        })
}

// The 32 nix-base32 characters and dash that begin a store path name.
fn store_hash_prefix(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() > 33
        && bytes[32] == b'-'
        && bytes[..32]
            .iter()
            .all(|b| b"0123456789abcdfghijklmnpqrsvwxyz".contains(b))
}
