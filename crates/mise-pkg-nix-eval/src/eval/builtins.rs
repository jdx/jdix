use super::{Eval, Head, Id, Kind, Thunk};
use crate::{Error, Result};
use std::rc::Rc;

#[derive(Clone, Copy)]
pub(super) enum Primitive {
    FunctionArgs,
    FromJson,
    FromToml,
    GetEnv,
    SplitVersion,
    Match(Option<Id>),
    Split(Option<Id>),
    Substring(Option<Id>),
    Slice {
        start: Id,
        length: Id,
    },
    CompareVersions(Option<Id>),
    LessThan(Option<Id>),
    AddErrorContext,
    ContextBody,
    Seq(Option<Id>),
    DeepSeq(Option<Id>),
    Abort,
    Floor,
    Ceil,
    IntersectAttrs(Option<Id>),
    TypeOf,
    Is(Kind),
    Head,
    Tail,
    Length,
    Elem(Option<Id>),
    ElemAt(Option<Id>),
    Map(Option<Id>),
    GenericClosure,
    GenList(Option<Id>),
    ConcatMap(Option<Id>),
    MapAttrs(Option<Id>),
    RemoveAttrs(Option<Id>),
    BaseNameOf,
    DirOf,
    ReplaceStrings(Option<Id>),
    ReplaceWith {
        from: Id,
        to: Id,
    },
    StringLength,
    ToString,
    Derivation,
    Import,
    #[cfg(feature = "verified-sources")]
    Placeholder,
    #[cfg(feature = "verified-sources")]
    PathExists,
    #[cfg(feature = "verified-sources")]
    ReadDir,
    #[cfg(feature = "verified-sources")]
    Warn(Option<Id>),
    #[cfg(feature = "verified-sources")]
    DiscardStringContext,
    #[cfg(feature = "verified-sources")]
    UnsafeGetAttrPos(Option<Id>),
    ReadFile,
    Throw,
    Fold,
    FoldWith(Id),
    FoldFrom {
        function: Id,
        initial: Id,
    },
    Any(Option<Id>),
    All(Option<Id>),
    Partition(Option<Id>),
    GroupBy(Option<Id>),
    Filter(Option<Id>),
    ConcatLists,
    ConcatStringsSep(Option<Id>),
    AttrNames,
    AttrValues,
    CatAttrs(Option<Id>),
    ZipAttrsWith(Option<Id>),
    HasAttr(Option<Id>),
    GetAttr(Option<Id>),
    ListToAttrs,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Coercion {
    Explicit,
    StringOnly,
}

impl<'a> Eval<'a> {
    pub(super) fn apply_primitive(
        &mut self,
        op: Primitive,
        arg: Id,
        depth: usize,
    ) -> Result<Head<'a>> {
        match op {
            // The public result carries only the primary error. Nix uses the
            // first argument solely for trace rendering. Even a failing
            // context leaves the original error intact.
            Primitive::AddErrorContext => Ok(Head::Primitive(Primitive::ContextBody)),
            Primitive::ContextBody => self.force(arg, depth),
            Primitive::Seq(None) => Ok(Head::Primitive(Primitive::Seq(Some(arg)))),
            Primitive::DeepSeq(None) => Ok(Head::Primitive(Primitive::DeepSeq(Some(arg)))),
            Primitive::Seq(Some(first)) => {
                self.inspect(first, depth)?;
                self.force(arg, depth)
            }
            Primitive::DeepSeq(Some(first)) => {
                self.force_deep(first, depth, &mut Default::default())?;
                self.force(arg, depth)
            }
            Primitive::FromJson => self.decode_json(arg, depth),
            Primitive::GetEnv => {
                // Pure Nix still forces and type-checks the name. Never
                // consult the process environment, even for an empty name.
                let Head::String(_) = self.force(arg, depth)? else {
                    return Err(Error::Type("string argument to getEnv"));
                };
                Ok(Head::String("".into()))
            }
            Primitive::FromToml => self.decode_toml(arg, depth),
            Primitive::SplitVersion => self.split_version(arg, depth),
            Primitive::Substring(None) => Ok(Head::Primitive(Primitive::Substring(Some(arg)))),
            Primitive::Substring(Some(start)) => {
                Ok(Head::Primitive(Primitive::Slice { start, length: arg }))
            }
            Primitive::Slice { start, length } => self.substring(start, length, arg, depth),
            Primitive::Match(None) => Ok(Head::Primitive(Primitive::Match(Some(arg)))),
            Primitive::Match(Some(pattern)) => self.match_string(pattern, arg, depth),
            Primitive::Split(None) => Ok(Head::Primitive(Primitive::Split(Some(arg)))),
            Primitive::Split(Some(pattern)) => self.split(pattern, arg, depth),
            Primitive::LessThan(None) => Ok(Head::Primitive(Primitive::LessThan(Some(arg)))),
            Primitive::LessThan(Some(left)) => {
                let lhs = self.force(left, depth)?;
                let rhs = self.force(arg, depth)?;
                Ok(Head::Bool(self.less(lhs, rhs, depth)?))
            }
            Primitive::CompareVersions(None) => {
                Ok(Head::Primitive(Primitive::CompareVersions(Some(arg))))
            }
            Primitive::CompareVersions(Some(left)) => self.compare_versions(left, arg, depth),
            Primitive::Abort => {
                let value = self.force(arg, depth)?;
                let mut message = String::new();
                self.stringify(
                    value,
                    &mut message,
                    &mut Vec::new(),
                    depth + 1,
                    Coercion::StringOnly,
                )?;
                Err(Error::Abort(message))
            }
            Primitive::Floor | Primitive::Ceil => {
                let rounded = match self.force(arg, depth)? {
                    // Nix 2.36 rejects integers that would lose precision in
                    // binary64. Cast back through i128 so 2^63 cannot
                    // saturate to i64::MAX and pass the check.
                    Head::Int(n) if n as f64 as i128 == i128::from(n) => return Ok(Head::Int(n)),
                    Head::Int(_) => return Err(Error::Unsupported("inexact integer rounding")),
                    Head::Float(n) if matches!(op, Primitive::Floor) => n.floor(),
                    Head::Float(n) => n.ceil(),
                    _ => return Err(Error::Type("number for floor or ceil")),
                };
                // Finite values beyond i128 saturate outside the i64 range.
                Ok(Head::Int(
                    i64::try_from(rounded as i128).map_err(|_| Error::Overflow)?,
                ))
            }
            Primitive::FunctionArgs => self.function_args(arg, depth),
            Primitive::IntersectAttrs(None) => {
                Ok(Head::Primitive(Primitive::IntersectAttrs(Some(arg))))
            }
            Primitive::IntersectAttrs(Some(keys)) => self.intersect_attrs(keys, arg, depth),
            Primitive::TypeOf => Ok(Head::String(self.kind(arg, depth)?.name().into())),
            Primitive::Is(expected) => Ok(Head::Bool(self.kind(arg, depth)? == expected)),
            #[cfg(feature = "verified-sources")]
            Primitive::Placeholder => {
                let Head::String(name) = self.force(arg, depth)? else {
                    return Err(Error::Type("string argument to placeholder"));
                };
                self.charge(128 + name.len())?;
                Ok(Head::String(
                    mise_pkg_store::identity::placeholder(&name).into(),
                ))
            }
            #[cfg(feature = "verified-sources")]
            Primitive::Warn(None) => Ok(Head::Primitive(Primitive::Warn(Some(arg)))),
            #[cfg(feature = "verified-sources")]
            Primitive::Warn(Some(message)) => {
                // Evaluate the message first, without writing untrusted archive
                // text to the embedding application's stderr.
                if !matches!(self.force(message, depth)?, Head::String(_)) {
                    return Err(Error::Type("string warning message"));
                }
                self.force(arg, depth)
            }
            #[cfg(feature = "verified-sources")]
            Primitive::DiscardStringContext => {
                // Archive strings currently carry no store dependencies. Use
                // strict coercion so paths and unresolved outputs still fail.
                let value = self.force(arg, depth)?;
                let mut text = String::new();
                self.stringify(
                    value,
                    &mut text,
                    &mut Vec::new(),
                    depth + 1,
                    Coercion::StringOnly,
                )?;
                Ok(Head::String(text.into()))
            }
            #[cfg(feature = "verified-sources")]
            Primitive::UnsafeGetAttrPos(name) => match name {
                None => Ok(Head::Primitive(Primitive::UnsafeGetAttrPos(Some(arg)))),
                Some(name) => self.attr_position(name, arg, depth),
            },
            #[cfg(feature = "verified-sources")]
            Primitive::PathExists | Primitive::ReadDir => self.archive_query(op, arg, depth),
            Primitive::ReadFile => self.read_file(arg, depth),
            Primitive::Import => self.import(arg, depth),
            #[cfg(feature = "verified-sources")]
            Primitive::Derivation
                if self
                    .imports
                    .as_ref()
                    .and_then(|i| i.archive_root())
                    .is_some() =>
            {
                self.derivation_metadata(arg, depth)
            }
            Primitive::Derivation => Ok(Head::Recipe(arg)),
            Primitive::Map(None) => Ok(Head::Primitive(Primitive::Map(Some(arg)))),
            Primitive::Map(Some(function)) => self.map(function, arg, depth),
            Primitive::GenericClosure => self.generic_closure(arg, depth),
            Primitive::GenList(None) => Ok(Head::Primitive(Primitive::GenList(Some(arg)))),
            Primitive::GenList(Some(function)) => self.gen_list(function, arg, depth),
            Primitive::ConcatMap(None) => Ok(Head::Primitive(Primitive::ConcatMap(Some(arg)))),
            Primitive::ConcatMap(Some(function)) => self.concat_map(function, arg, depth),
            Primitive::MapAttrs(None) => Ok(Head::Primitive(Primitive::MapAttrs(Some(arg)))),
            Primitive::MapAttrs(Some(function)) => self.map_attrs(function, arg, depth),
            Primitive::RemoveAttrs(None) => Ok(Head::Primitive(Primitive::RemoveAttrs(Some(arg)))),
            Primitive::RemoveAttrs(Some(set)) => self.remove_attrs(set, arg, depth),
            Primitive::Fold => Ok(Head::Primitive(Primitive::FoldWith(arg))),
            Primitive::FoldWith(function) => Ok(Head::Primitive(Primitive::FoldFrom {
                function,
                initial: arg,
            })),
            Primitive::FoldFrom { function, initial } => {
                self.fold_left(function, initial, arg, depth)
            }
            Primitive::Any(None) => Ok(Head::Primitive(Primitive::Any(Some(arg)))),
            Primitive::All(None) => Ok(Head::Primitive(Primitive::All(Some(arg)))),
            Primitive::Any(Some(predicate)) | Primitive::All(Some(predicate)) => {
                self.quantify(predicate, arg, matches!(op, Primitive::All(_)), depth)
            }
            Primitive::Partition(None) => Ok(Head::Primitive(Primitive::Partition(Some(arg)))),
            Primitive::Partition(Some(predicate)) => self.partition(predicate, arg, depth),
            Primitive::GroupBy(None) => Ok(Head::Primitive(Primitive::GroupBy(Some(arg)))),
            Primitive::GroupBy(Some(key)) => self.group_by(key, arg, depth),
            Primitive::Filter(None) => Ok(Head::Primitive(Primitive::Filter(Some(arg)))),
            Primitive::Filter(Some(predicate)) => self.filter(predicate, arg, depth),
            Primitive::ConcatLists => self.concat_lists(arg, depth),
            Primitive::ConcatStringsSep(None) => {
                Ok(Head::Primitive(Primitive::ConcatStringsSep(Some(arg))))
            }
            Primitive::ConcatStringsSep(Some(sep)) => self.join(sep, arg, depth),
            Primitive::HasAttr(None) => Ok(Head::Primitive(Primitive::HasAttr(Some(arg)))),
            Primitive::GetAttr(None) => Ok(Head::Primitive(Primitive::GetAttr(Some(arg)))),
            Primitive::HasAttr(Some(key)) | Primitive::GetAttr(Some(key)) => {
                let Head::String(key) = self.force(key, depth)? else {
                    return Err(Error::Type("string attribute name"));
                };
                let set = self.force(arg, depth)?;
                if matches!(op, Primitive::GetAttr(_)) {
                    return self.select(set, &key, depth);
                }
                if !matches!(
                    set,
                    Head::Set(_)
                        | Head::Builtins
                        | Head::Recipe(_)
                        | Head::FlakeSelf(_)
                        | Head::Raw(..)
                ) {
                    return Err(Error::Type("attribute set"));
                }
                Ok(Head::Bool(self.has_field(&set, &key, depth)?))
            }
            Primitive::AttrNames => self.attr_names(arg, depth),
            Primitive::AttrValues => self.attr_values(arg, depth),
            Primitive::CatAttrs(None) => Ok(Head::Primitive(Primitive::CatAttrs(Some(arg)))),
            Primitive::CatAttrs(Some(name)) => self.cat_attrs(name, arg, depth),
            Primitive::ZipAttrsWith(None) => {
                Ok(Head::Primitive(Primitive::ZipAttrsWith(Some(arg))))
            }
            Primitive::ZipAttrsWith(Some(function)) => self.zip_attrs_with(function, arg, depth),
            Primitive::ListToAttrs => self.list_to_attrs(arg, depth),
            Primitive::ReplaceStrings(None) => {
                Ok(Head::Primitive(Primitive::ReplaceStrings(Some(arg))))
            }
            Primitive::ReplaceStrings(Some(from)) => {
                Ok(Head::Primitive(Primitive::ReplaceWith { from, to: arg }))
            }
            Primitive::ReplaceWith { from, to } => self.replace_strings(from, to, arg, depth),
            Primitive::StringLength | Primitive::BaseNameOf | Primitive::DirOf => {
                let value = self.force(arg, depth)?;
                let mut text = String::new();
                self.stringify(
                    value,
                    &mut text,
                    &mut Vec::new(),
                    depth + 1,
                    Coercion::StringOnly,
                )?;
                if matches!(op, Primitive::StringLength) {
                    return Ok(Head::Int(text.len() as i64));
                }
                // Nix splits on literal slashes on every host. Only baseNameOf
                // drops one trailing slash. Neither operation normalizes paths.
                self.charge(text.len() + 1)?;
                let part = if matches!(op, Primitive::BaseNameOf) {
                    let trimmed = text.strip_suffix('/').unwrap_or(&text);
                    trimmed.rsplit_once('/').map_or(trimmed, |(_, name)| name)
                } else {
                    match text.rsplit_once('/') {
                        None => ".",
                        Some(("", _)) => "/",
                        Some((parent, _)) => parent,
                    }
                };
                Ok(Head::String(part.into()))
            }
            Primitive::ToString => {
                let value = self.force(arg, depth)?;
                let mut output = String::new();
                self.stringify(
                    value,
                    &mut output,
                    &mut Vec::new(),
                    depth + 1,
                    Coercion::Explicit,
                )?;
                Ok(Head::String(output.into()))
            }
            Primitive::Head => {
                let Head::List(items) = self.force(arg, depth)? else {
                    return Err(Error::Type("list argument to head"));
                };
                let id = items
                    .first()
                    .ok_or(Error::Type("non-empty list for head"))?;
                self.force(*id, depth)
            }
            Primitive::Tail => self.tail(arg, depth),
            Primitive::Length => {
                let Head::List(items) = self.force(arg, depth)? else {
                    return Err(Error::Type("list argument to length"));
                };
                Ok(Head::Int(items.len() as i64))
            }
            Primitive::Elem(None) => Ok(Head::Primitive(Primitive::Elem(Some(arg)))),
            Primitive::Elem(Some(key)) => self.elem(key, arg, depth),
            Primitive::ElemAt(None) => Ok(Head::Primitive(Primitive::ElemAt(Some(arg)))),
            Primitive::ElemAt(Some(list)) => {
                let Head::List(items) = self.force(list, depth)? else {
                    return Err(Error::Type("list argument to elemAt"));
                };
                let Head::Int(index) = self.force(arg, depth)? else {
                    return Err(Error::Type("integer list index"));
                };
                let id = usize::try_from(index)
                    .ok()
                    .and_then(|i| items.get(i))
                    .ok_or(Error::Index(index))?;
                self.force(*id, depth)
            }
            Primitive::Throw => match self.force(arg, depth)? {
                Head::String(message) => Err(Error::Throw(message.to_string())),
                _ => Err(Error::Type("string argument to throw")),
            },
        }
    }

    fn join(&mut self, separator: Id, list: Id, depth: usize) -> Result<Head<'a>> {
        let Head::String(sep) = self.force(separator, depth)? else {
            return Err(Error::Type("string separator"));
        };
        let Head::List(items) = self.force(list, depth)? else {
            return Err(Error::Type("list argument to concatStringsSep"));
        };
        let mut output = String::new();
        let mut ancestors = Vec::new();
        for (index, &id) in items.iter().enumerate() {
            if index > 0 {
                self.charge(sep.len())?;
                output.push_str(&sep);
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
        Ok(Head::String(output.into()))
    }

    // Explicit toString permits more conversions than string interpolation.
    pub(super) fn float_text(&mut self, n: f64) -> Result<String> {
        // Sign, at most 309 whole digits, decimal point and six places.
        self.charge(317)?;
        Ok(format!("{n:.6}"))
    }

    fn substring(&mut self, start: Id, length: Id, arg: Id, depth: usize) -> Result<Head<'a>> {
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
        let mut text = String::new();
        self.stringify(
            value,
            &mut text,
            &mut Vec::new(),
            depth + 1,
            Coercion::StringOnly,
        )?;
        // Offsets count bytes. Negative lengths take the rest of the string.
        let start = usize::try_from(start).unwrap_or(usize::MAX).min(text.len());
        let count = usize::try_from(length)
            .unwrap_or(usize::MAX)
            .min(text.len() - start);
        if count == 0 {
            return Ok(Head::String("".into()));
        }
        let part = text
            .get(start..start + count)
            .ok_or(Error::Unsupported("non-UTF-8 substring"))?;
        self.charge(count)?;
        Ok(Head::String(part.into()))
    }

    // Append directly into one bounded buffer, even for deeply nested lists.
    pub(super) fn stringify(
        &mut self,
        value: Head<'a>,
        output: &mut String,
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
                if mode == Coercion::StringOnly =>
            {
                return Err(Error::Type("string or string-coercible set"));
            }
            Head::Null | Head::Bool(false) => {}
            Head::Bool(true) => output.push('1'),
            Head::Int(n) => output.push_str(&n.to_string()),
            Head::Float(n) => output.push_str(&self.float_text(n)?),
            Head::String(text) => {
                self.charge(text.len())?;
                output.push_str(&text);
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
            Head::Path(literal) if mode == Coercion::Explicit => {
                // toString preserves the lexical suffix, even for a symlink
                // or missing file. The string grants no import authority.
                self.charge(literal.target_len() + 128)?;
                let root = self
                    .imports
                    .as_ref()
                    .and_then(|i| i.archive_root())
                    .ok_or(Error::Unsupported("path string coercion"))?;
                let (_, path) = literal.target();
                output.push_str(root);
                if !path.is_empty() {
                    output.push('/');
                    output.push_str(&path);
                }
            }
            Head::Path(_) => return Err(Error::Unsupported("path string coercion")),
            Head::Recipe(_) => return Err(Error::Unsupported("derivation string coercion")),
            Head::Builtins => return Err(Error::Unsupported("builtins attribute set")),
            _ => return Err(Error::Type("string-coercible value")),
        }
        Ok(())
    }
}
