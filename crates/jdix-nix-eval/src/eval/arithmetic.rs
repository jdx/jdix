#[cfg(feature = "verified-sources")]
use super::builtins;
use super::{Eval, Head, StringBuffer};
use crate::parse::Arithmetic;
use crate::{Error, Result};
#[cfg(feature = "verified-sources")]
use std::rc::Rc;

fn float_sum<'a>(x: f64, y: f64) -> Result<Head<'a>> {
    let sum = x + y;
    if !sum.is_finite() {
        return Err(Error::Unsupported("non-finite sum"));
    }
    Ok(Head::Float(sum))
}

pub(super) fn numeric<'a>(left: Head<'a>, op: &Arithmetic, right: Head<'a>) -> Result<Head<'a>> {
    // Nix forces both operands, then checks the denominator before
    // converting the numerator. This also rejects negative floating zero.
    if matches!(op, Arithmetic::Divide) && matches!(right, Head::Int(0) | Head::Float(0.0)) {
        return Err(Error::DivisionByZero);
    }
    let (x, y) = match (left, right) {
        (Head::Int(x), Head::Int(y)) => {
            let value = match op {
                Arithmetic::Add => x.checked_add(y),
                Arithmetic::Subtract => x.checked_sub(y),
                Arithmetic::Multiply => x.checked_mul(y),
                Arithmetic::Divide => x.checked_div(y),
            };
            return value.map(Head::Int).ok_or(Error::Overflow);
        }
        (Head::Float(x), Head::Float(y)) => (x, y),
        (Head::Int(x), Head::Float(y)) => (x as f64, y),
        (Head::Float(x), Head::Int(y)) => (x, y as f64),
        _ => return Err(Error::Type("two numbers")),
    };
    let value = match op {
        Arithmetic::Add => return float_sum(x, y),
        Arithmetic::Subtract => x - y,
        Arithmetic::Multiply => x * y,
        Arithmetic::Divide => x / y,
    };
    if !value.is_finite() {
        return Err(Error::Unsupported("non-finite arithmetic result"));
    }
    Ok(Head::Float(value))
}

impl<'a> Eval<'a> {
    pub(super) fn arithmetic(
        &mut self,
        left: Head<'a>,
        op: &Arithmetic,
        right: Head<'a>,
        _depth: usize,
    ) -> Result<Head<'a>> {
        Ok(match (op, left, right) {
            // Infix addition starts with positive zero. The numeric
            // builtin adds directly, preserving the sign of -0.0 + -0.0.
            (Arithmetic::Add, Head::Float(x), Head::Float(y)) => return float_sum(0.0 + x, y),
            (
                Arithmetic::Add,
                x @ (Head::String(_) | Head::ContextString(..) | Head::ByteString(..)),
                y @ (Head::String(_) | Head::ContextString(..) | Head::ByteString(..)),
            ) => {
                let mut output = StringBuffer::default();
                self.append_string(&mut output, x)?;
                self.append_string(&mut output, y)?;
                output.finish()
            }
            #[cfg(feature = "verified-sources")]
            (
                Arithmetic::Add,
                x @ (Head::String(_)
                | Head::ContextString(..)
                | Head::ByteString(..)
                | Head::Set(_)),
                y @ (Head::String(_)
                | Head::ContextString(..)
                | Head::ByteString(..)
                | Head::Set(_)
                | Head::Path(_)
                | Head::LexicalPath(..)),
            ) if self.path_mode() => {
                let mut output = StringBuffer::default();
                // In Nix 2.36 only a string on the left requests a store
                // copy. A set starts concatenation with lexical paths,
                // including those obtained via outPath or __toString.
                let mode = if matches!(x, Head::Set(_)) {
                    builtins::Coercion::PathName
                } else {
                    builtins::Coercion::StringOnly
                };
                for value in [x, y] {
                    self.stringify(value, &mut output, &mut Vec::new(), _depth + 1, mode)?;
                }
                output.finish()
            }
            (Arithmetic::Add, Head::Raw(tree, _), Head::String(suffix)) => {
                self.raw_path(tree, &suffix)?
            }
            (Arithmetic::Add, Head::RawPath(tree, path), Head::String(suffix))
                if path.is_empty() =>
            {
                self.raw_path(tree, &suffix)?
            }
            (
                Arithmetic::Add,
                Head::Raw(..) | Head::RawPath(..) | Head::Path(_),
                Head::ByteString(_, None),
            ) => return Err(crate::Error::Unsupported("non-UTF-8 string")),
            #[cfg(feature = "verified-sources")]
            (Arithmetic::Add, Head::LexicalPath(..), Head::ByteString(_, None))
                if self.path_mode() =>
            {
                return Err(crate::Error::Unsupported("non-UTF-8 string"));
            }
            #[cfg(feature = "verified-sources")]
            (Arithmetic::Add, Head::Path(base), Head::String(suffix)) if self.path_mode() => {
                if suffix.is_empty() {
                    Head::Path(base)
                } else {
                    self.charge(128 + base.target_len() + suffix.len())?;
                    self.count_text(base.target_len() + suffix.len())?;
                    self.append_to_path(base, &suffix)?
                }
            }
            // Nix appends the right path's text without copying it, so
            // ./patches + /a/b.patch names ./patches/a/b.patch.
            #[cfg(feature = "verified-sources")]
            (Arithmetic::Add, Head::Path(base), Head::LexicalPath(suffix, _))
                if self.path_mode() =>
            {
                if suffix.as_ref() == "/" {
                    Head::Path(base)
                } else {
                    self.charge(128 + base.target_len() + suffix.len())?;
                    self.count_text(base.target_len() + suffix.len())?;
                    self.append_to_path(base, &suffix)?
                }
            }
            #[cfg(feature = "verified-sources")]
            (Arithmetic::Add, Head::LexicalPath(base, ancestor), Head::String(text))
                if self.path_mode() && base.as_ref() == "/" && text.origin.is_some() =>
            {
                // The text still names the verified tree it was issued for,
                // so the path does too. opam-nix copies directories of a
                // built output with `/. + unsafeDiscardStringContext dir`.
                // Text that no longer names an entry of that tree is inert,
                // or stays below the root that `dirOf` ascended from. An
                // archive root is inert too if its copy would lack the root
                // hash that Nix keeps in its name.
                match self.lexical_source_path(&text) {
                    Ok(path)
                        if path.target_len() != 0 || self.copy_keeps_root_name(path.target().0) =>
                    {
                        Head::Path(path)
                    }
                    Err(Error::Limit) => return Err(Error::Limit),
                    _ => {
                        self.charge(128 + text.len())?;
                        self.count_text(text.len())?;
                        self.lexical_path(&format!("/{}", text.text), ancestor)?
                    }
                }
            }
            // An absolute literal or an archive root's ancestor on the left
            // joins lexically, as in Nix: /nix + "pkgs" is /nixpkgs and
            // /a + /b is /a/b. Module types inspect option strings with
            // /. + text. A path on the right contributes its store text,
            // uncopied. The result stays inert, without a source tree or
            // the authority to read or copy files. The one exception is
            // lib.fileset, which ascends from an archive root with dirOf
            // and rebuilds its common base (or a confined descendant under
            // that same typed root): only validated paths within that
            // origin tree come back; prefix collisions, other inputs,
            // literal `/.`, escapes, and invalid components remain inert.
            #[cfg(feature = "verified-sources")]
            (Arithmetic::Add, Head::LexicalPath(base, origin), right)
                if self.path_mode()
                    && matches!(
                        right,
                        Head::String(_) | Head::LexicalPath(..) | Head::Path(_)
                    ) =>
            {
                let suffix: Rc<str> = match right {
                    Head::String(text) => text.text.clone(),
                    Head::LexicalPath(text, _) => text,
                    Head::Path(path) if base.as_ref() == "/" => return Ok(Head::Path(path)),
                    Head::Path(path) => {
                        let (tree, relative) = path.target();
                        let root = self.source_root(tree)?;
                        if relative.is_empty() {
                            root.into()
                        } else {
                            format!("{root}/{relative}").into()
                        }
                    }
                    _ => unreachable!("matched above"),
                };
                self.charge(128 + base.len() + suffix.len())?;
                self.count_text(base.len() + suffix.len())?;
                self.lexical_path(&format!("{base}{suffix}"), origin)?
            }
            (Arithmetic::Add, Head::Path(_), _) | (Arithmetic::Add, _, Head::Path(_)) => {
                return Err(Error::Unsupported("path addition"));
            }
            (_, left, right) => {
                return match numeric(left, op, right) {
                    Err(Error::Type(_)) if matches!(op, Arithmetic::Add) => {
                        Err(Error::Type("two numbers or two strings"))
                    }
                    result => result,
                };
            }
        })
    }
}

#[cfg(feature = "verified-sources")]
impl<'a> Eval<'a> {
    /// `path + text` in an archive. Nix joins lexically, resolving `.`,
    /// `..` and empty components of a child suffix as in nix-filter's
    /// `root + ("/" + "nix/")`, and checks names only when it reads. A
    /// parent component that leaves the tree, as when poetry2nix walks up
    /// with `path + "/.."`, gives the inert lexical path that `dirOf` gives
    /// above the root. No file has a component over 255 bytes, so a join
    /// whose only fault is such a component, possibly the base's own name
    /// extended by the text, is an inert lexical path with the text
    /// `toString` shows. Other invalid names inside the tree still fail, as
    /// for short names. An inert path may contain them, as in Nix.
    fn append_to_path(
        &mut self,
        base: Rc<crate::bundle::SourcePath>,
        suffix: &str,
    ) -> Result<Head<'a>> {
        let joined = if suffix.starts_with('/') {
            base.join_lexical(suffix)
        } else {
            base.append_archive_path(suffix)
        };
        let error = match joined {
            Ok(path) => return Ok(Head::Path(Rc::new(path))),
            Err(error @ Error::InvalidSourcePath) => error,
            Err(error) => return Err(error),
        };
        let (tree, relative) = base.target();
        if self.archive_mode()
            && let Some(rest) = suffix.strip_prefix('/')
            && crate::bundle::lexical_join(relative.clone(), rest).is_none()
        {
            let root = self.source_root(tree)?;
            let origin = match &self.identities.records {
                Some(_) => Some(Rc::new(crate::bundle::SourcePath::archive_entry(tree, "")?)),
                None => None,
            };
            return self.lexical_path(&format!("{root}/{relative}{suffix}"), origin);
        }
        let raw = match suffix.strip_prefix('/') {
            Some(rest) => format!("{relative}/{rest}"),
            None if relative.is_empty() => return Err(error),
            None => format!("{relative}{suffix}"),
        };
        if !raw.split('/').any(|part| part.len() > 255) {
            return Err(error);
        }
        let joined = match suffix.strip_prefix('/') {
            Some(rest) => crate::bundle::lexical_join(relative, rest).ok_or(error.clone())?,
            None => crate::bundle::lexical_join(String::new(), &raw).ok_or(error.clone())?,
        };
        if joined.contains(['\0', '\\', ':']) {
            return Err(error);
        }
        // A long component cancelled by `..` leaves a valid archive path.
        if joined.is_empty() || !joined.split('/').any(|part| part.len() > 255) {
            return Ok(Head::Path(Rc::new(
                crate::bundle::SourcePath::archive_entry(tree, &joined)?,
            )));
        }
        if joined.len() > crate::bundle::MAX_PATH {
            return Err(error);
        }
        let root = self.source_root(tree)?;
        let text = format!("{root}/{joined}");
        Ok(Head::LexicalPath(text.into(), None))
    }

    /// The path `text` names once joined lexically. It is inert, unless
    /// `origin` is the root of a source tree and the result is that root or
    /// a valid path below it.
    fn lexical_path(
        &mut self,
        text: &str,
        origin: Option<Rc<crate::bundle::SourcePath>>,
    ) -> Result<Head<'a>> {
        if text.contains('\0') {
            return Err(Error::InvalidSourcePath);
        }
        let joined = crate::parse::canonical_absolute(text);
        // Keep the origin through intermediate joins, such as
        // dirOf ./. + "/" + baseNameOf ./., which pass through /nix/store.
        if let Some(path) = &origin {
            let (tree, relative) = path.target();
            if relative.is_empty() {
                let root = self.source_root(tree)?;
                if joined == root {
                    return Ok(Head::Path(path.clone()));
                }
                if let Some(sub) = joined.strip_prefix(root).and_then(|s| s.strip_prefix('/'))
                    && let Ok(entry) = crate::bundle::SourcePath::archive_entry(tree, sub)
                {
                    return Ok(Head::Path(Rc::new(entry)));
                }
            }
        }
        // A path in the source has its own limit, on the part below the root.
        if joined.len() > crate::bundle::MAX_PATH {
            return Err(Error::InvalidSourcePath);
        }
        Ok(Head::LexicalPath(joined.into(), origin))
    }
}
