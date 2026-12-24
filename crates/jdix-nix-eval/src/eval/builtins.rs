use super::context::{StringBuffer, contextual};
use super::{Eval, Head, Id, Kind};
use crate::{Error, Result};

/// `builtins.bitAnd`, `bitOr` and `bitXor`.
#[derive(Clone, Copy)]
pub(super) enum BitOp {
    And,
    Or,
    Xor,
}

#[derive(Clone, Copy)]
pub(super) enum Primitive {
    SourceFetcher(&'static str),
    FunctionArgs,
    FromJson,
    ToJson,
    ToXml,
    FromToml,
    GetEnv,
    ParseDrvName,
    SplitVersion,
    Numeric(crate::parse::Arithmetic, Option<Id>),
    Bitwise(BitOp, Option<Id>),
    Match(Option<Id>),
    Split(Option<Id>),
    Substring(Option<Id>),
    Slice {
        start: Id,
        length: Id,
    },
    HashString(Option<Id>),
    HashFile(Option<Id>),
    #[cfg(feature = "verified-sources")]
    ConvertHash,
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
    ToPath,
    ToString,
    Derivation,
    Import,
    #[cfg(feature = "verified-sources")]
    FetchUrl,
    #[cfg(feature = "verified-sources")]
    FetchDefault(super::fetch_url::DefaultField),
    #[cfg(feature = "verified-sources")]
    Placeholder,
    #[cfg(feature = "verified-sources")]
    Path,
    #[cfg(feature = "verified-sources")]
    FilterSource(Option<Id>),
    ScopedImport(Option<Id>),
    #[cfg(feature = "verified-sources")]
    PathExists,
    #[cfg(feature = "verified-sources")]
    ReadDir,
    #[cfg(feature = "verified-sources")]
    ReadFileType,
    #[cfg(feature = "verified-sources")]
    Warn(Option<Id>),
    #[cfg(feature = "verified-sources")]
    ToFile(Option<Id>),
    #[cfg(feature = "verified-sources")]
    GetContext,
    #[cfg(feature = "verified-sources")]
    HasContext,
    #[cfg(feature = "verified-sources")]
    AppendContext(Option<Id>),
    #[cfg(feature = "verified-sources")]
    AddDrvOutputDependencies,
    #[cfg(feature = "verified-sources")]
    DiscardOutputDependency,
    #[cfg(feature = "verified-sources")]
    DiscardStringContext,
    #[cfg(feature = "verified-sources")]
    UnsafeGetAttrPos(Option<Id>),
    ReadFile,
    Throw,
    TryEval,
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
    Sort(Option<Id>),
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
    #[cfg(feature = "verified-sources")]
    Derivation,
    Explicit,
    StringOnly,
    PathName,
}

fn dir_of(text: &str) -> &str {
    match text.rsplit_once('/') {
        None => ".",
        Some(("", _)) => "/",
        Some((parent, _)) => parent,
    }
}

impl<'a> Eval<'a> {
    pub(super) fn apply_primitive(
        &mut self,
        op: Primitive,
        arg: Id,
        depth: usize,
    ) -> Result<Head<'a>> {
        match op {
            // Only the verified flake evaluator can supply trees, and only
            // its caller's fetcher can download one.
            #[cfg(feature = "verified-sources")]
            Primitive::SourceFetcher("fetchTree") if self.identities.records.is_some() => {
                self.fetch_tree(arg, depth)
            }
            #[cfg(feature = "verified-sources")]
            Primitive::SourceFetcher("fetchTarball") if self.identities.records.is_some() => {
                self.fetch_tarball(arg, depth)
            }
            #[cfg(feature = "verified-sources")]
            Primitive::SourceFetcher("fetchGit") if self.identities.records.is_some() => {
                self.fetch_git_builtin(arg, depth)
            }
            #[cfg(feature = "verified-sources")]
            Primitive::SourceFetcher("fetchurl") if self.identities.records.is_some() => {
                self.fetch_url_builtin(arg, depth)
            }
            #[cfg(feature = "verified-sources")]
            Primitive::SourceFetcher("getFlake") if self.identities.records.is_some() => {
                self.get_flake(arg, depth)
            }
            Primitive::SourceFetcher(name) => Err(Error::UnsupportedBuiltin(name.into())),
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
            Primitive::ToJson => self.encode_json(arg, depth),
            Primitive::ToXml => self.encode_xml(arg, depth),
            Primitive::GetEnv => {
                // Pure Nix still forces and type-checks the name. Never
                // consult the process environment, even for an empty name.
                let key = self
                    .force(arg, depth)?
                    .plain_key("string argument to getEnv")?;
                // Only an explicitly impure caller supplies variables.
                let value = key
                    .as_str()
                    .and_then(|name| self.environment.and_then(|vars| vars.get(name)))
                    .map_or("", String::as_str);
                self.charge(value.len())?;
                Ok(Head::String(value.into()))
            }
            Primitive::FromToml => self.decode_toml(arg, depth),
            Primitive::HashString(None) => Ok(Head::Primitive(Primitive::HashString(Some(arg)))),
            Primitive::HashString(Some(algo)) => self.hash_string(algo, arg, depth),
            #[cfg(feature = "verified-sources")]
            Primitive::ConvertHash => self.convert_hash(arg, depth),
            Primitive::HashFile(None) => Ok(Head::Primitive(Primitive::HashFile(Some(arg)))),
            Primitive::HashFile(Some(algo)) => self.hash_file(algo, arg, depth),
            Primitive::ParseDrvName => self.parse_drv_name(arg, depth),
            Primitive::SplitVersion => self.split_version(arg, depth),
            Primitive::Numeric(op, None) => Ok(Head::Primitive(Primitive::Numeric(op, Some(arg)))),
            Primitive::Numeric(op, Some(left)) => {
                let lhs = self.force(left, depth)?;
                let rhs = self.force(arg, depth)?;
                super::arithmetic::numeric(lhs, &op, rhs)
            }
            Primitive::Bitwise(op, None) => Ok(Head::Primitive(Primitive::Bitwise(op, Some(arg)))),
            Primitive::Bitwise(op, Some(left)) => {
                // Like Nix, each argument must be an integer as it is forced:
                // no float coercion, and the left one is checked first.
                let Head::Int(x) = self.force(left, depth)? else {
                    return Err(Error::Type("integer argument to a bitwise builtin"));
                };
                let Head::Int(y) = self.force(arg, depth)? else {
                    return Err(Error::Type("integer argument to a bitwise builtin"));
                };
                Ok(Head::Int(match op {
                    BitOp::And => x & y,
                    BitOp::Or => x | y,
                    BitOp::Xor => x ^ y,
                }))
            }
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
                let mut message = StringBuffer::default();
                self.stringify(
                    value,
                    &mut message,
                    &mut Vec::new(),
                    depth + 1,
                    Coercion::StringOnly,
                )?;
                Err(Error::Abort(
                    String::from_utf8_lossy(message.as_bytes()).into_owned(),
                ))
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
                let name = self
                    .force(arg, depth)?
                    .plain_string("string argument to placeholder")?;
                self.charge(128 + name.len())?;
                Ok(Head::String(
                    jdix_store::identity::placeholder(&name).into(),
                ))
            }
            #[cfg(feature = "verified-sources")]
            Primitive::Warn(None) => Ok(Head::Primitive(Primitive::Warn(Some(arg)))),
            #[cfg(feature = "verified-sources")]
            Primitive::Warn(Some(message)) => {
                // Evaluate the message first, without writing untrusted archive
                // text to the embedding application's stderr.
                if !matches!(
                    self.force(message, depth)?.without_context(),
                    Head::String(_) | Head::ByteString(..)
                ) {
                    return Err(Error::Type("string warning message"));
                }
                self.force(arg, depth)
            }
            #[cfg(feature = "verified-sources")]
            Primitive::ToFile(None) => Ok(Head::Primitive(Primitive::ToFile(Some(arg)))),
            #[cfg(feature = "verified-sources")]
            Primitive::ToFile(Some(name)) => self.text_path(name, arg, depth),
            #[cfg(feature = "verified-sources")]
            Primitive::GetContext | Primitive::HasContext | Primitive::AppendContext(_) => {
                self.string_context(op, arg, depth)
            }
            #[cfg(feature = "verified-sources")]
            Primitive::DiscardStringContext
            | Primitive::DiscardOutputDependency
            | Primitive::AddDrvOutputDependencies => {
                let value = self.force(arg, depth)?;
                let mut text = StringBuffer::default();
                self.stringify(
                    value,
                    &mut text,
                    &mut Vec::new(),
                    depth + 1,
                    Coercion::StringOnly,
                )?;
                match op {
                    Primitive::AddDrvOutputDependencies => {
                        self.identities.add_output_dependencies(&mut text.context)?
                    }
                    Primitive::DiscardOutputDependency => text.context.discard_output_dependency(),
                    // A lexical path string keeps its origin: the text and
                    // its verified tree are unchanged, as crane's
                    // `findCargoFiles` relies on for `readDir`.
                    _ => {
                        let origin = text.origin.clone();
                        let context = std::mem::take(&mut text.context);
                        let head = text.finish();
                        if let Head::String(mut plain) = head {
                            plain.origin = self
                                .discarded_origin(&plain.text, context, depth)?
                                .or(origin);
                            return Ok(Head::String(plain));
                        }
                        return Ok(head);
                    }
                }
                Ok(text.finish())
            }
            #[cfg(feature = "verified-sources")]
            Primitive::UnsafeGetAttrPos(name) => match name {
                None => Ok(Head::Primitive(Primitive::UnsafeGetAttrPos(Some(arg)))),
                Some(name) => self.attr_position(name, arg, depth),
            },
            #[cfg(feature = "verified-sources")]
            Primitive::Path => self.archive_path(arg, depth),
            #[cfg(feature = "verified-sources")]
            Primitive::FilterSource(None) => {
                Ok(Head::Primitive(Primitive::FilterSource(Some(arg))))
            }
            #[cfg(feature = "verified-sources")]
            Primitive::FilterSource(Some(filter)) => self.filter_source(filter, arg, depth),
            #[cfg(feature = "verified-sources")]
            Primitive::PathExists | Primitive::ReadDir | Primitive::ReadFileType => {
                self.archive_query(op, arg, depth)
            }
            Primitive::ReadFile => self.read_file(arg, depth),
            Primitive::Import => self.import(arg, depth),
            Primitive::ScopedImport(None) => {
                Ok(Head::Primitive(Primitive::ScopedImport(Some(arg))))
            }
            Primitive::ScopedImport(Some(scope)) => self.scoped_import(scope, arg, depth),
            #[cfg(feature = "verified-sources")]
            Primitive::FetchUrl => self.fetch_url(arg, depth),
            #[cfg(feature = "verified-sources")]
            Primitive::FetchDefault(field) => self.fetch_default(field, arg, depth),
            #[cfg(feature = "verified-sources")]
            Primitive::Derivation if self.archive_mode() => self.derivation_metadata(arg, depth),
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
            Primitive::Sort(None) => Ok(Head::Primitive(Primitive::Sort(Some(arg)))),
            Primitive::Sort(Some(compare)) => self.sort(compare, arg, depth),
            Primitive::ConcatLists => self.concat_lists(arg, depth),
            Primitive::ConcatStringsSep(None) => {
                Ok(Head::Primitive(Primitive::ConcatStringsSep(Some(arg))))
            }
            Primitive::ConcatStringsSep(Some(sep)) => self.join(sep, arg, depth),
            Primitive::HasAttr(None) => Ok(Head::Primitive(Primitive::HasAttr(Some(arg)))),
            Primitive::GetAttr(None) => Ok(Head::Primitive(Primitive::GetAttr(Some(arg)))),
            Primitive::HasAttr(Some(key)) | Primitive::GetAttr(Some(key)) => {
                let key = self.force(key, depth)?.plain_key("string attribute name")?;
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
                #[cfg(feature = "verified-sources")]
                if matches!(op, Primitive::BaseNameOf)
                    && let Some(name) = self.unobserved_base_name(arg)?
                {
                    return Ok(Head::String(name.into()));
                }
                let value = self.force(arg, depth)?;
                #[cfg(feature = "verified-sources")]
                if matches!(op, Primitive::DirOf) && self.path_mode() {
                    match &value {
                        Head::Path(path) => {
                            self.charge(128 + path.target_len())?;
                            self.count_text(path.target_len())?;
                            return Ok(match path.archive_parent() {
                                Some(parent) => Head::Path(parent.into()),
                                None => {
                                    let (tree, _) = path.target();
                                    let parent = self
                                        .imports
                                        .as_ref()
                                        .and_then(|i| i.bundle.local_root(tree))
                                        .map_or("/nix/store", dir_of);
                                    Head::LexicalPath(
                                        parent.into(),
                                        self.identities.records.as_ref().map(|_| path.clone()),
                                    )
                                }
                            });
                        }
                        Head::LexicalPath(path, origin) => {
                            self.charge(128 + path.len())?;
                            self.count_text(path.len())?;
                            return Ok(Head::LexicalPath(dir_of(path).into(), origin.clone()));
                        }
                        // As for a path, a string from `toString` keeps its
                        // read access in the parent directory. nix-filter
                        // lists the parent of each path it is given.
                        Head::String(plain) if plain.origin.is_some() => {
                            self.charge(128 + plain.len())?;
                            self.count_text(plain.len())?;
                            let mut parent = super::Plain::from(dir_of(&plain.text));
                            parent.origin = plain.origin.clone();
                            // Ascend within the tree until the origin is an
                            // ancestor of the result. Above the root, drop it.
                            while let Some(origin) = parent.origin.clone() {
                                match self.lexical_source_path(&parent) {
                                    Ok(_) => break,
                                    Err(Error::Limit) => return Err(Error::Limit),
                                    Err(_) => {
                                        parent.origin = origin.archive_parent().map(Into::into)
                                    }
                                }
                            }
                            return Ok(Head::String(parent));
                        }
                        _ => {}
                    }
                }
                let mut text = StringBuffer::default();
                self.stringify(
                    value,
                    &mut text,
                    &mut Vec::new(),
                    depth + 1,
                    if matches!(op, Primitive::StringLength) {
                        Coercion::StringOnly
                    } else {
                        Coercion::PathName
                    },
                )?;
                if matches!(op, Primitive::StringLength) {
                    return Ok(Head::Int(text.len() as i64));
                }
                let (text, context) = text.into_text()?;
                // Nix splits on literal slashes on every host. Only baseNameOf
                // drops one trailing slash. Neither operation normalizes paths.
                self.charge(text.len() + 1)?;
                self.count_text(text.len())?;
                let part = if matches!(op, Primitive::BaseNameOf) {
                    let trimmed = text.strip_suffix('/').unwrap_or(&text);
                    trimmed.rsplit_once('/').map_or(trimmed, |(_, name)| name)
                } else {
                    dir_of(&text)
                };
                Ok(contextual(part.into(), context))
            }
            Primitive::ToPath => {
                let value = self.force(arg, depth)?;
                let mut text = StringBuffer::default();
                self.stringify(
                    value,
                    &mut text,
                    &mut Vec::new(),
                    depth + 1,
                    Coercion::PathName,
                )?;
                let (text, context) = text.into_text()?;
                if !text.starts_with('/') || text.contains('\0') {
                    return Err(Error::Type("absolute path"));
                }
                self.charge(text.len() + 1)?;
                self.count_text(text.len())?;
                let canonical = crate::parse::canonical_absolute(&text);
                Ok(contextual(canonical.into(), context))
            }
            Primitive::ToString => {
                let value = self.force(arg, depth)?;
                let mut output = StringBuffer::default();
                #[cfg(feature = "verified-sources")]
                if self.identities.records.is_some()
                    && let Head::Path(path) = &value
                {
                    output.origin = Some(path.clone());
                }
                self.stringify(
                    value,
                    &mut output,
                    &mut Vec::new(),
                    depth + 1,
                    Coercion::Explicit,
                )?;
                Ok(output.finish())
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
            Primitive::TryEval => {
                // Evaluate only to the outer value.
                let (success, value) = match self.recover(|eval| eval.force(arg, depth))? {
                    Some(_) => (true, arg),
                    None => (false, self.push(super::Thunk::Done(Head::Bool(false)))),
                };
                let success = self.push(super::Thunk::Done(Head::Bool(success)));
                Ok(Head::Set(std::rc::Rc::new(
                    vec![("success".into(), success), ("value".into(), value)].into(),
                )))
            }
            Primitive::Throw => match self.force(arg, depth)?.without_context() {
                Head::String(message) => Err(Error::Throw(message.to_string())),
                Head::ByteString(bytes, _) => {
                    Err(Error::Throw(String::from_utf8_lossy(&bytes).into_owned()))
                }
                _ => Err(Error::Type("string argument to throw")),
            },
        }
    }

    /// The base name of an observed path below a traced root, without
    /// recording the root's identity: the last component of a path inside
    /// the tree never contains its store hash. Anything else is forced.
    #[cfg(feature = "verified-sources")]
    fn unobserved_base_name(&mut self, mut id: Id) -> Result<Option<std::rc::Rc<str>>> {
        use super::Thunk;
        while let Thunk::Alias(target) = self.heap[id] {
            id = target;
        }
        let Thunk::Observed {
            tree,
            value,
            metadata: false,
        } = self.heap[id]
        else {
            return Ok(None);
        };
        // Only a plain string: a string with context, such as a nested
        // flake's outPath, is forced so its result keeps that context.
        let Thunk::Done(Head::String(plain)) = &self.heap[value] else {
            return Ok(None);
        };
        let text = plain.text.clone();
        let (_, root) = self.archive_unobserved(tree)?;
        let Some(rest) = text
            .strip_prefix(root)
            .and_then(|rest| rest.strip_prefix('/'))
        else {
            return Ok(None);
        };
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        if rest.is_empty() {
            return Ok(None);
        }
        self.charge(text.len() + 1)?;
        self.count_text(text.len())?;
        Ok(Some(rest.rsplit('/').next().unwrap_or(rest).into()))
    }
}

#[cfg(feature = "verified-sources")]
impl<'a> Eval<'a> {
    /// The text of a granted copy, or of an imported output this evaluation
    /// already read, still names the same verified tree without its context,
    /// as in crane's `unsafeDiscardStringContext (toString src + "/${name}")`
    /// over a `builtins.path` copy or a generated source. The copy may be the
    /// one that coercing the argument just made: opam-nix passes `./.`.
    /// Nix 2.36 refuses an output it has not realized yet, so that stays
    /// plain text.
    fn discarded_origin(
        &mut self,
        text: &std::rc::Rc<str>,
        context: super::context::Context,
        depth: usize,
    ) -> Result<Option<std::rc::Rc<crate::bundle::SourcePath>>> {
        let granted = context.len() == 1
            && context.first_key_value().is_some_and(|(drv, deps)| {
                if deps.path {
                    deps.archive_copy.is_some()
                } else {
                    !deps.all_outputs
                        && deps.outputs.len() == 1
                        && deps.outputs.first().is_some_and(|output| {
                            self.imports
                                .as_ref()
                                .is_some_and(|imports| imports.bundle.output_was_read(drv, output))
                        })
                }
            });
        if !granted {
            return Ok(None);
        }
        // The origin is the copy's root: a read resolves the whole text
        // against it again. A full archive capacity falls back to plain
        // text, while work-budget exhaustion still stops the evaluation.
        let value = Head::ContextString(text.clone(), std::rc::Rc::new(context));
        match self.archive_string_path(value, depth) {
            Ok(origin) => Ok(origin.and_then(|path| {
                crate::bundle::SourcePath::archive_entry(path.target().0, "")
                    .ok()
                    .map(std::rc::Rc::new)
            })),
            Err(Error::Limit) => Err(Error::Limit),
            Err(_) => Ok(None),
        }
    }
}

#[cfg(all(test, feature = "verified-sources"))]
#[test]
fn discard_string_context_falls_back_to_plain_text_on_archive_capacity() {
    use crate::archive::Limits;
    use crate::bundle::Bundle;
    use jdix_store::source::{LargeSource, nar_from_files, nar_hash};

    let nar = nar_from_files([
        (
            "flake.nix",
            br#"builtins.unsafeDiscardStringContext "${./sub}""#.as_slice(),
            false,
        ),
        ("sub/default.nix", b"1".as_slice(), false),
    ])
    .unwrap();
    let source = LargeSource::verify(&nar, &nar_hash(&nar)).unwrap();
    let expected = source.copied_path("sub").unwrap();
    let limits = Limits::verified_closure();
    let (bundle, _) = Bundle::from_archives("1", &[&source], &limits).unwrap();
    bundle.set_copy_index_for_test(1);
    let expr = bundle.root().unwrap();
    let (mut eval, globals) =
        Eval::new_archive(expr, &bundle, crate::CompatibilityTarget::Nix2_36, &limits).unwrap();
    match eval.evaluate(expr, &globals, 0).unwrap() {
        Head::String(plain) => {
            assert_eq!(plain.text.as_ref(), expected);
            assert!(plain.origin.is_none());
        }
        _ => panic!("expected plain string"),
    }
}
