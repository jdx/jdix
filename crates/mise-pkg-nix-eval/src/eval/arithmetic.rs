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
                x @ (Head::String(_) | Head::ContextString(..)),
                y @ (Head::String(_) | Head::ContextString(..)),
            ) => {
                let mut output = StringBuffer::default();
                self.append_string(&mut output, x)?;
                self.append_string(&mut output, y)?;
                output.finish()
            }
            #[cfg(feature = "verified-sources")]
            (
                Arithmetic::Add,
                x @ (Head::String(_) | Head::ContextString(..) | Head::Set(_)),
                y @ (Head::String(_) | Head::ContextString(..) | Head::Set(_) | Head::Path(_)),
            ) if self.archive_mode() => {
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
            #[cfg(feature = "verified-sources")]
            (Arithmetic::Add, Head::LexicalPath(base, origin), Head::String(suffix))
                if base.as_ref() == "/" =>
            {
                self.charge(128 + suffix.len())?;
                // Module types inspect absolute option strings with
                // /. + text. Keep only lexical components, without a
                // source tree or the authority to read or copy files.
                if origin.is_none()
                    && self.identities.records.is_some()
                    && suffix.starts_with('/')
                    && !suffix.contains('\0')
                    && suffix.len() <= crate::bundle::MAX_PATH
                {
                    let mut components = Vec::new();
                    for part in suffix.split('/') {
                        match part {
                            "" | "." => (),
                            ".." => {
                                components.pop();
                            }
                            _ => components.push(part),
                        }
                    }
                    return Ok(Head::LexicalPath(
                        format!("/{}", components.join("/")).into(),
                        None,
                    ));
                }
                let name = suffix.strip_prefix("/.").unwrap_or(&suffix);
                // lib.fileset ascends to / with dirOf, then reconstructs
                // its common base. Recover only the original typed path.
                // The suffix cannot select another input or a descendant.
                if let Some(path) = origin {
                    let (tree, relative) = path.target();
                    if relative.is_empty() && self.archive(tree)?.1 == name {
                        return Ok(Head::Path(path));
                    }
                }
                let Some((tree, "")) = self.archive_tree_of(name) else {
                    return Err(Error::InvalidSourcePath);
                };
                let (_, root) = self.archive(tree)?;
                if root != name {
                    return Err(Error::InvalidSourcePath);
                }
                Head::LexicalPath(root.into(), None)
            }
            #[cfg(feature = "verified-sources")]
            (Arithmetic::Add, Head::Path(base), Head::String(suffix)) if self.archive_mode() => {
                if suffix.is_empty() {
                    Head::Path(base)
                } else {
                    self.charge(128 + base.target_len() + suffix.len())?;
                    Head::Path(Rc::new(base.append_archive_path(&suffix)?))
                }
            }
            // Nix appends the right path's text without copying it, so
            // ./patches + /a/b.patch names ./patches/a/b.patch.
            #[cfg(feature = "verified-sources")]
            (Arithmetic::Add, Head::Path(base), Head::LexicalPath(suffix, _))
                if self.archive_mode() =>
            {
                if suffix.as_ref() == "/" {
                    Head::Path(base)
                } else {
                    self.charge(128 + base.target_len() + suffix.len())?;
                    Head::Path(Rc::new(base.append_archive_path(&suffix)?))
                }
            }
            // An absolute literal on the left joins lexically, as in Nix:
            // /nix + "pkgs" is /nixpkgs and /a + /b is /a/b. A path on the
            // right contributes its store text, uncopied. The result stays
            // inert unless it is exactly that path.
            #[cfg(feature = "verified-sources")]
            (Arithmetic::Add, Head::LexicalPath(base, None), right)
                if self.archive_mode()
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
                        let (_, root) = self.archive(tree)?;
                        if relative.is_empty() {
                            root.into()
                        } else {
                            format!("{root}/{relative}").into()
                        }
                    }
                    _ => unreachable!("matched above"),
                };
                self.charge(128 + base.len() + suffix.len())?;
                if suffix.contains('\0') || base.len() + suffix.len() > crate::bundle::MAX_PATH {
                    return Err(Error::InvalidSourcePath);
                }
                Head::LexicalPath(
                    crate::parse::canonical_absolute(&format!("{base}{suffix}")).into(),
                    None,
                )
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
