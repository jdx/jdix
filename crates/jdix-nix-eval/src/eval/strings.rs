use super::builtins::Coercion;
use super::context::{StringBuffer, contextual, contextual_bytes};
use super::{Eval, Head, Id, Thunk};
use crate::{Error, Result};
use std::rc::Rc;

impl<'a> Eval<'a> {
    // A spelling like /${base}/patches/${name} can only extend a
    // verified path value. A string cannot name or switch archives: like
    // the literal it spells, /${"sub"} is the inert absolute path /sub.
    // nixos-unified adds one to its root with `root + /${dir}`.
    #[cfg(feature = "verified-sources")]
    pub(super) fn interpolated_path(
        &mut self,
        parts: &'a [crate::parse::Expr],
        env: &super::Env<'a>,
        depth: usize,
    ) -> Result<Head<'a>> {
        let (first, rest) = parts.split_first().ok_or(Error::InvalidSourcePath)?;
        let base = match self.evaluate(first, env, depth)? {
            Head::Path(base) => Some(base),
            Head::String(piece) => {
                self.charge(piece.len())?;
                let mut text = format!("/{}", &*piece);
                if text.len() > crate::bundle::MAX_PATH {
                    return Err(Error::InvalidSourcePath);
                }
                for part in rest {
                    let Head::String(piece) = self.evaluate(part, env, depth)? else {
                        return Err(Error::InvalidSourcePath);
                    };
                    if text.len() + piece.len() > crate::bundle::MAX_PATH {
                        return Err(Error::InvalidSourcePath);
                    }
                    self.charge(piece.len())?;
                    text.push_str(&piece);
                }
                let path = crate::parse::canonical_absolute(&text);
                return Ok(Head::LexicalPath(path.into(), None));
            }
            Head::ByteString(..) => return Err(Error::Unsupported("non-UTF-8 string")),
            _ => None,
        };
        let Some(base) = base else {
            return Err(Error::InvalidSourcePath);
        };
        let mut suffix = String::new();
        for part in rest {
            let piece = self.evaluate(part, env, depth)?;
            if matches!(piece, Head::ByteString(..)) {
                return Err(Error::Unsupported("non-UTF-8 string"));
            }
            let Head::String(piece) = piece else {
                return Err(Error::InvalidSourcePath);
            };
            if suffix.len() + piece.len() > crate::bundle::MAX_PATH {
                return Err(Error::InvalidSourcePath);
            }
            self.charge(piece.len())?;
            suffix.push_str(&piece);
        }
        if suffix.is_empty() {
            return Ok(Head::Path(base));
        }
        // Only explicit path addition may complete a filename. A verified
        // interpolation base must still be followed by a child suffix.
        if !suffix.starts_with('/') {
            return Err(Error::InvalidSourcePath);
        }
        self.charge(128 + base.target_len() + suffix.len())?;
        self.count_text(base.target_len() + suffix.len())?;
        Ok(Head::Path(Rc::new(base.join_lexical(&suffix)?)))
    }

    pub(super) fn append_string(
        &mut self,
        output: &mut StringBuffer,
        value: Head<'a>,
    ) -> Result<()> {
        match value {
            Head::String(text) => {
                #[cfg(feature = "verified-sources")]
                if output.is_empty() {
                    output.origin = text.origin;
                }
                self.charge_append(output.len(), text.text.len())?;
                output.push_str(&text.text);
            }
            Head::ContextString(text, context) => {
                self.merge_context(&mut output.context, &context)?;
                self.charge_append(output.len(), text.len())?;
                output.push_str(&text);
            }
            Head::ByteString(bytes, context) => {
                if let Some(context) = context {
                    self.merge_context(&mut output.context, &context)?;
                }
                self.charge_append(output.len(), bytes.len())?;
                output.push_bytes(&bytes);
            }
            _ => return Err(Error::Type("string")),
        }
        Ok(())
    }

    // Count a text that is appended after `charge` has taken its cost.
    fn count_piece(&mut self, output: &StringBuffer, bytes: usize) -> Result<()> {
        self.count_text(bytes)?;
        self.count_second_copy(output.len(), bytes)
    }

    pub(super) fn join(&mut self, separator: Id, list: Id, depth: usize) -> Result<Head<'a>> {
        let mut output = StringBuffer::default();
        enum Sep {
            Utf8(Rc<str>),
            Bytes(Rc<[u8]>),
        }
        let sep = match self.force(separator, depth)? {
            Head::String(s) => Sep::Utf8(s.text),
            Head::ContextString(s, context) => {
                self.merge_context(&mut output.context, &context)?;
                Sep::Utf8(s)
            }
            Head::ByteString(bytes, context) => {
                if let Some(context) = context {
                    self.merge_context(&mut output.context, &context)?;
                }
                Sep::Bytes(bytes)
            }
            _ => return Err(Error::Type("string separator")),
        };
        let Head::List(items) = self.force(list, depth)? else {
            return Err(Error::Type("list argument to concatStringsSep"));
        };
        let mut ancestors = Vec::new();
        for (index, &id) in items.iter().enumerate() {
            if index > 0 {
                match &sep {
                    Sep::Utf8(sep) => {
                        self.charge_append(output.len(), sep.len())?;
                        output.push_str(sep);
                    }
                    Sep::Bytes(sep) => {
                        self.charge_append(output.len(), sep.len())?;
                        output.push_bytes(sep);
                    }
                }
            }
            let item = self.force(id, depth)?;
            self.stringify(
                item,
                &mut output,
                &mut ancestors,
                depth + 1,
                Coercion::StringOnly,
            )?;
        }
        Ok(output.finish())
    }

    // Explicit toString permits more conversions than string interpolation.
    pub(super) fn float_text(&mut self, n: f64) -> Result<String> {
        // Sign, at most 309 whole digits, decimal point and six places.
        self.charge(317)?;
        let text = format!("{n:.6}");
        self.count_text(text.len())?;
        Ok(text)
    }

    pub(super) fn substring(
        &mut self,
        start: Id,
        length: Id,
        arg: Id,
        depth: usize,
    ) -> Result<Head<'a>> {
        let Head::Int(start) = self.force(start, depth)? else {
            return Err(Error::Type("integer start for substring"));
        };
        if start < 0 {
            return Err(Error::Type("nonnegative start for substring"));
        }
        let Head::Int(length) = self.force(length, depth)? else {
            return Err(Error::Type("integer length for substring"));
        };
        let value = self.force(arg, depth)?;
        let mut text = StringBuffer::default();
        self.stringify(
            value,
            &mut text,
            &mut Vec::new(),
            depth + 1,
            Coercion::StringOnly,
        )?;
        // Offsets count bytes. Negative lengths take the rest of the string.
        let bytes = text.as_bytes();
        let start = usize::try_from(start)
            .unwrap_or(usize::MAX)
            .min(bytes.len());
        let count = usize::try_from(length)
            .unwrap_or(usize::MAX)
            .min(bytes.len() - start);
        if count == 0 {
            return Ok(contextual("".into(), text.context));
        }
        self.charge(count)?;
        self.count_text(count)?;
        let part = &bytes[start..start + count];
        Ok(match std::str::from_utf8(part) {
            Ok(utf8) => contextual(utf8.into(), text.context),
            Err(_) => contextual_bytes(Rc::from(part), text.context),
        })
    }

    // Append directly into one bounded buffer, even for deeply nested lists.
    pub(super) fn stringify(
        &mut self,
        value: Head<'a>,
        output: &mut StringBuffer,
        ancestors: &mut Vec<Head<'a>>,
        depth: usize,
        mode: Coercion,
    ) -> Result<()> {
        if depth >= self.depth_limit {
            return Err(Error::Limit);
        }
        // Covers a scalar (including any decimal i64), separators and new thunks.
        self.charge(128)?;
        match value {
            Head::Null | Head::Bool(_) | Head::Int(_) | Head::Float(_) | Head::List(_)
                if matches!(mode, Coercion::StringOnly | Coercion::PathName) =>
            {
                return Err(Error::Type("string or string-coercible set"));
            }
            Head::Null | Head::Bool(false) => {}
            Head::Bool(true) => {
                self.count_piece(output, 1)?;
                output.push('1');
            }
            Head::Int(n) => {
                let text = n.to_string();
                self.count_piece(output, text.len())?;
                output.push_str(&text);
            }
            Head::Float(n) => {
                // `float_text` counts the first copy.
                let text = self.float_text(n)?;
                self.count_second_copy(output.len(), text.len())?;
                output.push_str(&text);
            }
            v @ (Head::String(_) | Head::ContextString(..) | Head::ByteString(..)) => {
                self.append_string(output, v)?
            }
            Head::List(items) => {
                if ancestors
                    .iter()
                    .any(|v| matches!(v, Head::List(xs) if Rc::ptr_eq(xs, &items)))
                {
                    return Err(Error::Recursion);
                }
                ancestors.push(Head::List(items.clone()));
                for (i, id) in items.iter().enumerate() {
                    let item = self.force(*id, depth)?;
                    // Nix skips the separator after a literal empty list, but
                    // retains it after other values that render as empty strings.
                    let empty = matches!(&item, Head::List(xs) if xs.is_empty());
                    self.stringify(item, output, ancestors, depth + 1, mode)?;
                    if !empty && i + 1 < items.len() {
                        self.count_piece(output, 1)?;
                        output.push(' ');
                    }
                }
                ancestors.pop();
            }
            Head::Set(fields) => {
                if ancestors
                    .iter()
                    .any(|v| matches!(v, Head::Set(xs) if Rc::ptr_eq(xs, &fields)))
                {
                    return Err(Error::Recursion);
                }
                ancestors.push(Head::Set(fields.clone()));
                let result = if let Some(id) = self.lookup(&fields, "__toString")? {
                    let function = self.force(id, depth)?;
                    let this = self.push(Thunk::Done(Head::Set(fields)));
                    self.apply(function, this, depth + 1)?
                } else if let Some(id) = self.lookup(&fields, "outPath")? {
                    self.force(id, depth)?
                } else {
                    return Err(Error::Type("set with __toString or outPath"));
                };
                self.stringify(result, output, ancestors, depth + 1, mode)?;
                ancestors.pop();
            }
            Head::FlakeSelf(_) => return Err(Error::Unsupported("flake self string coercion")),
            #[cfg(feature = "verified-sources")]
            Head::LexicalPath(path, _)
                if matches!(mode, Coercion::Explicit | Coercion::PathName) =>
            {
                self.charge(path.len())?;
                self.count_piece(output, path.len())?;
                output.push_str(&path);
            }
            #[cfg(feature = "verified-sources")]
            Head::Path(literal) if matches!(mode, Coercion::Explicit | Coercion::PathName) => {
                // toString preserves the lexical suffix, even for a symlink
                // or missing file. Plain text alone grants no import authority.
                // A set starting `+` concatenation via a typed `outPath`
                // (`PathName`) keeps the private origin so `flake-compat.nix`
                // patterns like `import (sourceInfo + "" + "/flake.nix")`
                // stay confined to the verified source tree.
                self.charge(literal.target_len() + 128)?;
                let (tree, path) = literal.target();
                let root = if let Some(local) = self
                    .imports
                    .as_ref()
                    .and_then(|i| i.bundle.local_root(tree))
                {
                    local
                } else {
                    self.archive(tree)
                        .map_err(|_| Error::Unsupported("path string coercion"))?
                        .1
                };
                if matches!(mode, Coercion::PathName) && output.is_empty() {
                    output.origin = Some(literal.clone());
                }
                let root_len = root.len();
                push_display_path(output, root, &path);
                self.count_piece(output, root_len)?;
                self.count_piece(output, 1 + path.len())?;
            }
            #[cfg(feature = "verified-sources")]
            Head::Path(literal)
                if self
                    .imports
                    .as_ref()
                    .is_some_and(|i| i.bundle.local_root(literal.target().0).is_some()) =>
            {
                self.charge(literal.target_len() + 128)?;
                let (tree, path) = literal.target();
                let root = self
                    .imports
                    .as_ref()
                    .and_then(|i| i.bundle.local_root(tree))
                    .ok_or(Error::Unsupported("path string coercion"))?;
                let root_len = root.len();
                push_display_path(output, root, &path);
                self.count_piece(output, root_len)?;
                self.count_piece(output, 1 + path.len())?;
            }
            #[cfg(feature = "verified-sources")]
            Head::Path(literal) if self.archive_mode() => {
                use std::io::ErrorKind;
                self.charge(512 + literal.target_len())?;
                let (tree, path) = literal.target();
                // Only a copy of the complete tree uses the root's name, and
                // that copy hashes, and so records, the whole tree.
                let (source, root) = self.archive_unobserved(tree)?;
                // A locked flake already resides at <hash>-source, and a
                // filtered copy at <hash>-<name>. Copying either root keeps
                // that complete basename, unlike the first import of a
                // standalone archive named "source".
                let flake_root = path.is_empty() && self.copy_keeps_root_name(tree);
                let source_error = |err: std::io::Error| match err.kind() {
                    ErrorKind::QuotaExceeded => Error::Limit,
                    ErrorKind::NotFound => {
                        source.record_missing(&path);
                        Error::MissingSource(path.clone())
                    }
                    _ => super::closure::copy_error(&err),
                };
                let basename = path.rsplit('/').next().unwrap_or_default();
                // A directory inside a filtered view, exported on its own.
                if let Some((copied, copy)) = self
                    .copy_view_directory(tree, &path, false, basename)
                    .map_err(source_error)?
                {
                    self.count_piece(output, copied.len())?;
                    output.push_str(&copied);
                    let deps = output.context.dependencies(copied.into());
                    deps.path = true;
                    // As below, never replace an ordinary grant.
                    if self.identities.records.is_some()
                        && (deps.archive_copy.is_none()
                            || self.restricted_grant(&deps.archive_copy))
                    {
                        deps.archive_copy = Some(super::context::ArchiveCopy::Filtered(copy));
                    }
                    return Ok(());
                }
                let charge = |bytes| {
                    self.charge(bytes + 32)
                        .map_err(|_| ErrorKind::QuotaExceeded.into())
                };
                let copied = if flake_root {
                    let name = root.rsplit('/').next().unwrap();
                    source.named_path_metered("", name, charge)
                } else {
                    source.copied_path_metered(&path, charge)
                }
                .map_err(source_error)?;
                let bundle = self
                    .imports
                    .as_ref()
                    .ok_or(Error::InvalidSourcePath)?
                    .bundle;
                if flake_root {
                    bundle.register_root_copy(tree, &copied)?;
                }
                // The root of a filtered view keeps no archive bytes. Rebuild
                // the filtered copy's archive under the new name instead.
                let view = bundle.filtered_copy(tree).filter(|_| flake_root);
                let filtered_root = view.is_some();
                if let Some(view) = view.filter(|_| self.identities.records.is_some()) {
                    let name = root.rsplit('/').next().unwrap();
                    self.record_filtered_copy(&copied, &view, name)?;
                }
                if self.identities.records.is_some() && !filtered_root {
                    let imported = bundle.is_import_tree(tree);
                    // An identical copy may come from the project or a locked
                    // input as well as from a temporary generated archive.
                    // Track both independently of which was forced first.
                    if !imported && (bundle.has_imports() || bundle.realizes()) {
                        let units = 128 + copied.len();
                        if bundle.has_imports() {
                            self.charge(units)?;
                        } else {
                            self.identities.uncharged_copies += units;
                        }
                        self.identities.persistent_copies.insert(copied.clone());
                    }
                    // A filtered view of a locked input is neither, but the
                    // closure must still export its retained files. So must
                    // it any copy of a locked input, whole or in part: Nix
                    // stores a copy of /nix/store/<hash>-source under the
                    // name <hash>-source, which no cache has. A whole copy
                    // of the root is planned from the snapshot itself.
                    let local =
                        bundle.is_local_root_tree(tree) || bundle.filtered_copy(tree).is_some();
                    let input = bundle.is_locked_input_tree(tree);
                    if imported || input || (!flake_root && local) {
                        let locked = input && !imported;
                        self.identities.record_copy(&copied, tree, path, locked);
                    }
                }
                self.count_piece(output, copied.len())?;
                output.push_str(&copied);
                let deps = output.context.dependencies(copied.into());
                deps.path = true;
                let grant = if literal.target_len() == 0 {
                    Some(super::context::ArchiveCopy::Root(tree))
                } else if self.identities.records.is_some() {
                    Some(super::context::ArchiveCopy::Subpath(literal))
                } else {
                    None
                };
                // The latest grant applies, except that a filtered grant
                // never replaces an ordinary one for the same store path.
                let keep = deps.archive_copy.is_some()
                    && !self.restricted_grant(&deps.archive_copy)
                    && self.restricted_grant(&grant);
                if grant.is_some() && !keep {
                    deps.archive_copy = grant;
                }
            }
            Head::Path(_) => return Err(Error::Unsupported("path string coercion")),
            Head::Recipe(_) => return Err(Error::Unsupported("derivation string coercion")),
            Head::Builtins => return Err(Error::Unsupported("builtins attribute set")),
            _ => return Err(Error::Type("string-coercible value")),
        }
        Ok(())
    }

    pub(super) fn hash_string(
        &mut self,
        algorithm: Id,
        value: Id,
        depth: usize,
    ) -> Result<Head<'a>> {
        let digest = self.digest(
            algorithm,
            depth,
            "context-free algorithm for hashString",
            "hashString algorithm",
        )?;
        match self.force(value, depth)?.without_context() {
            Head::String(text) => {
                self.charge(128 + text.len())?;
                let digest = digest(text.as_bytes());
                self.count_text(digest.len())?;
                Ok(Head::String(digest.into()))
            }
            Head::ByteString(bytes, _) => {
                self.charge(128 + bytes.len())?;
                let digest = digest(&bytes);
                self.count_text(digest.len())?;
                Ok(Head::String(digest.into()))
            }
            _ => Err(Error::Type("string argument to hashString")),
        }
    }

    pub(super) fn hash_file(&mut self, algorithm: Id, value: Id, depth: usize) -> Result<Head<'a>> {
        let digest = self.digest(
            algorithm,
            depth,
            "context-free algorithm for hashFile",
            "hashFile algorithm",
        )?;
        let bytes = self.source_bytes(value, depth, "hashFile requires a source path")?;
        Ok(Head::String(digest(&bytes).into()))
    }

    #[cfg(feature = "verified-sources")]
    pub(super) fn convert_hash(&mut self, arg: Id, depth: usize) -> Result<Head<'a>> {
        use jdix_store::derivation::FixedHash;
        let Head::Set(fields) = self.force(arg, depth)? else {
            return Err(Error::Type("attribute set for convertHash"));
        };
        let mut field = |name: &str| {
            let Some(id) = self.lookup(&fields, name)? else {
                return Ok(None);
            };
            let value = self
                .force(id, depth)?
                .plain_string("context-free string for convertHash")?;
            self.charge(128 + value.len())?;
            Ok(Some(value))
        };
        let hash = field("hash")?.ok_or(Error::Type("convertHash requires hash"))?;
        let format =
            field("toHashFormat")?.ok_or(Error::Type("convertHash requires toHashFormat"))?;
        let algo = field("hashAlgo")?;
        if algo.as_ref().is_some_and(|a| a.is_empty()) {
            return Err(Error::Unsupported("convertHash algorithm"));
        }
        let hash = FixedHash::parse(&hash, algo.as_deref(), None)
            .map_err(|_| Error::Unsupported("convertHash digest"))?;
        let encoded = hash
            .encode(&format)
            .map_err(|_| Error::Unsupported("convertHash format"))?;
        self.count_text(encoded.len())?;
        Ok(Head::String(encoded.into()))
    }

    fn digest(
        &mut self,
        algorithm: Id,
        depth: usize,
        invalid: &'static str,
        unsupported: &'static str,
    ) -> Result<DigestFn> {
        use md5::Digest as _;
        let Head::String(algorithm) = self.force(algorithm, depth)? else {
            return Err(Error::Type(invalid));
        };
        Ok(match algorithm.as_ref() {
            "sha256" => |bytes| hex::encode(sha2::Sha256::digest(bytes)),
            "sha512" => |bytes| hex::encode(sha2::Sha512::digest(bytes)),
            "sha1" => |bytes| hex::encode(sha1::Sha1::digest(bytes)),
            "md5" => |bytes| hex::encode(md5::Md5::digest(bytes)),
            _ => return Err(Error::Unsupported(unsupported)),
        })
    }
}

type DigestFn = fn(&[u8]) -> String;

#[cfg(feature = "verified-sources")]
fn push_display_path(output: &mut StringBuffer, root: &str, path: &str) {
    output.push_str(root);
    if !path.is_empty() {
        if !root.ends_with('/') {
            output.push('/');
        }
        output.push_str(path);
    }
}

#[cfg(all(test, feature = "verified-sources"))]
mod tests {
    use super::push_display_path;
    use crate::eval::context::StringBuffer;

    #[test]
    fn push_display_path_avoids_double_slash_at_root() {
        let mut buf = StringBuffer::default();
        push_display_path(&mut buf, "/", "name");
        assert_eq!(buf.text, "/name");

        let mut buf = StringBuffer::default();
        push_display_path(&mut buf, "/", "");
        assert_eq!(buf.text, "/");

        let mut buf = StringBuffer::default();
        push_display_path(&mut buf, "/dir", "name");
        assert_eq!(buf.text, "/dir/name");
    }
}
