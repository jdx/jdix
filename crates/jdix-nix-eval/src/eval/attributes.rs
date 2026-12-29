use super::{Env, Eval, Head, Kind, Primitive};
use crate::CompatibilityTarget;
use crate::parse::{Expr, Name};
use crate::{Error, Result};

pub(super) enum Access<'a> {
    Required,
    Fallback(&'a Expr),
    Presence,
}

impl<'a> Eval<'a> {
    /// The error for a selection of `name`, which `set` does not have.
    fn absent(&mut self, set: &Head<'a>, name: &[u8]) -> Error {
        #[cfg(feature = "verified-sources")]
        self.missed(set);
        match set {
            Head::Set(_) | Head::Builtins | Head::FlakeSelf(_) | Head::Raw(..) => {
                Error::Missing(String::from_utf8_lossy(name).into_owned())
            }
            _ => Error::Type("attribute set"),
        }
    }

    pub(super) fn access(
        &mut self,
        mut head: Head<'a>,
        path: &'a [Name],
        mode: Access<'a>,
        env: &Env<'a>,
        depth: usize,
    ) -> Result<Head<'a>> {
        for (index, name) in path.iter().enumerate() {
            let computed;
            let key: &[u8] = match name {
                Name::Static(key) => key.as_bytes(),
                Name::Dynamic(expr) => {
                    computed = self
                        .evaluate(expr, env, depth + 1)?
                        .plain_key("string attribute name")?;
                    computed.as_bytes()
                }
            };
            head = match mode {
                Access::Required => match self.try_select(&head, key, depth)? {
                    Some(value) => value,
                    None => {
                        let error = self.absent(&head, key);
                        // Not for an error from inside of a value or a fallback.
                        #[cfg(feature = "verified-sources")]
                        if matches!(error, Error::Missing(_)) {
                            self.locate_use(crate::parse::uses::selection(path));
                        }
                        return Err(error);
                    }
                },
                Access::Presence if index + 1 == path.len() => {
                    return Ok(Head::Bool(self.has_field(&head, key, depth)?));
                }
                _ => {
                    let Some(value) = self.try_select(&head, key, depth)? else {
                        return match mode {
                            Access::Fallback(default) => self.evaluate(default, env, depth + 1),
                            _ => Ok(Head::Bool(false)),
                        };
                    };
                    value
                }
            };
        }
        Ok(head)
    }

    pub(super) fn has_field(
        &mut self,
        set: &Head<'a>,
        key: impl AsRef<[u8]>,
        depth: usize,
    ) -> Result<bool> {
        let key = key.as_ref();
        if let Head::FlakeSelf(flake) = set {
            self.charge(1 + key.len())?;
            return match std::str::from_utf8(key) {
                Ok(key) => Ok(self.flake_field(flake, key)?.is_some()),
                Err(_) => Ok(false),
            };
        }
        if let Head::Set(fields) = set {
            self.charge(1 + key.len())?;
            return Ok(self.lookup(fields, key)?.is_some());
        }
        #[cfg(feature = "verified-sources")]
        if matches!(set, Head::Builtins) && self.builtin_namespace() {
            return match std::str::from_utf8(key) {
                Ok(key) => self.builtin_exists(key),
                Err(_) => Ok(false),
            };
        }
        Ok(self.try_select(set, key, depth)?.is_some())
    }

    pub(super) fn select(
        &mut self,
        set: Head<'a>,
        name: impl AsRef<[u8]>,
        depth: usize,
    ) -> Result<Head<'a>> {
        let name = name.as_ref();
        self.try_select(&set, name, depth)?
            .ok_or_else(|| self.absent(&set, name))
    }

    // Only failure to traverse the path permits a fallback. Forcing an existing
    // field can itself fail with Missing or Type, which must propagate.
    pub(super) fn try_select(
        &mut self,
        set: &Head<'a>,
        name: impl AsRef<[u8]>,
        depth: usize,
    ) -> Result<Option<Head<'a>>> {
        let name = name.as_ref();
        self.charge(1 + name.len())?;
        if let Head::Set(fields) = set {
            return self
                .lookup(fields, name)?
                .map(|id| self.force(id, depth))
                .transpose();
        }
        if let Head::Recipe(_) = set {
            return Err(Error::Unsupported("derivation attribute selection"));
        }
        let Ok(name) = std::str::from_utf8(name) else {
            return match set {
                Head::Raw(..) => Err(Error::Unsupported("raw source metadata")),
                Head::FlakeSelf(_) => Ok(None),
                Head::Builtins => {
                    #[cfg(feature = "verified-sources")]
                    if self.builtin_namespace() {
                        return Ok(None);
                    }
                    Err(Error::UnsupportedBuiltin(
                        String::from_utf8_lossy(name).into_owned(),
                    ))
                }
                _ => Ok(None),
            };
        };
        match set {
            Head::Raw(tree, nar_hash) => match name {
                "narHash" => {
                    let id = nar_hash.ok_or(Error::Unsupported("raw source metadata"))?;
                    self.force(id, depth).map(Some)
                }
                "outPath" => Ok(Some(Head::RawPath(*tree, "".into()))),
                "inputs" | "outputs" => Ok(None),
                _ => Err(Error::Unsupported("raw source metadata")),
            },
            Head::FlakeSelf(flake) => self
                .flake_field(flake, name)?
                .map(|id| self.force(id, depth))
                .transpose(),
            Head::Builtins => Ok(Some(Head::Primitive(match name {
                #[cfg(feature = "verified-sources")]
                "builtins" if self.builtin_namespace() => return Ok(Some(Head::Builtins)),
                #[cfg(feature = "verified-sources")]
                "null" if self.builtin_namespace() => return Ok(Some(Head::Null)),
                #[cfg(feature = "verified-sources")]
                "true" | "false" if self.builtin_namespace() => {
                    return Ok(Some(Head::Bool(name == "true")));
                }
                // Only the explicit pure target defines these queries.
                // Other unsupported names must not trigger a fallback.
                "currentSystem" | "currentTime"
                    if self.target == Some(CompatibilityTarget::Nix2_36) =>
                {
                    return Ok(None);
                }
                "getEnv" if self.target == Some(CompatibilityTarget::Nix2_36) => Primitive::GetEnv,
                #[cfg(feature = "verified-sources")]
                "storeDir" if self.path_mode() => {
                    return Ok(Some(Head::String("/nix/store".into())));
                }
                "langVersion" if self.target == Some(CompatibilityTarget::Nix2_36) => {
                    return Ok(Some(Head::Int(6)));
                }
                "nixVersion" if self.target == Some(CompatibilityTarget::Nix2_36) => {
                    return Ok(Some(Head::String("2.36.0".into())));
                }
                "addErrorContext" => Primitive::AddErrorContext,
                // Without trace-verbose, Nix never forces the message and
                // returns the second argument, just as addErrorContext does.
                "traceVerbose" => Primitive::AddErrorContext,
                "seq" => Primitive::Seq(None),
                // Nix 2.36 evaluates the message to its outer value, prints it
                // to stderr and returns the body. Printing is left out, as for
                // `warn`, and what remains is `seq`.
                "trace" => Primitive::Seq(None),
                "deepSeq" => Primitive::DeepSeq(None),
                "abort" => Primitive::Abort,
                #[cfg(feature = "verified-sources")]
                "throw" if self.builtin_namespace() => Primitive::Throw,
                "typeOf" => Primitive::TypeOf,
                "isAttrs" => Primitive::Is(Kind::Set),
                "isBool" => Primitive::Is(Kind::Bool),
                "isFloat" => Primitive::Is(Kind::Float),
                "isFunction" => Primitive::Is(Kind::Lambda),
                "isInt" => Primitive::Is(Kind::Int),
                "isList" => Primitive::Is(Kind::List),
                "isNull" => Primitive::Is(Kind::Null),
                "isPath" => Primitive::Is(Kind::Path),
                "isString" => Primitive::Is(Kind::String),
                "head" => Primitive::Head,
                "tail" => Primitive::Tail,
                "length" => Primitive::Length,
                "elem" => Primitive::Elem(None),
                "elemAt" => Primitive::ElemAt(None),
                "map" => Primitive::Map(None),
                "genericClosure" => Primitive::GenericClosure,
                "genList" => Primitive::GenList(None),
                "concatMap" => Primitive::ConcatMap(None),
                "mapAttrs" => Primitive::MapAttrs(None),
                "removeAttrs" => Primitive::RemoveAttrs(None),
                "baseNameOf" => Primitive::BaseNameOf,
                "dirOf" => Primitive::DirOf,
                "replaceStrings" => Primitive::ReplaceStrings(None),
                "stringLength" => Primitive::StringLength,
                "toPath" => Primitive::ToPath,
                "toString" => Primitive::ToString,
                "foldl'" => Primitive::Fold,
                "any" => Primitive::Any(None),
                "all" => Primitive::All(None),
                "partition" => Primitive::Partition(None),
                "groupBy" => Primitive::GroupBy(None),
                "filter" => Primitive::Filter(None),
                "sort" => Primitive::Sort(None),
                "concatLists" => Primitive::ConcatLists,
                "concatStringsSep" => Primitive::ConcatStringsSep(None),
                "fromJSON" => Primitive::FromJson,
                "toJSON" => Primitive::ToJson,
                "toXML" => Primitive::ToXml,
                "fromTOML" => Primitive::FromToml,
                "match" => Primitive::Match(None),
                "split" => Primitive::Split(None),
                "substring" => Primitive::Substring(None),
                "parseDrvName" => Primitive::ParseDrvName,
                "splitVersion" => Primitive::SplitVersion,
                "add" => Primitive::Numeric(crate::parse::Arithmetic::Add, None),
                "sub" => Primitive::Numeric(crate::parse::Arithmetic::Subtract, None),
                "mul" => Primitive::Numeric(crate::parse::Arithmetic::Multiply, None),
                "div" => Primitive::Numeric(crate::parse::Arithmetic::Divide, None),
                "bitAnd" => Primitive::Bitwise(super::builtins::BitOp::And, None),
                "bitOr" => Primitive::Bitwise(super::builtins::BitOp::Or, None),
                "bitXor" => Primitive::Bitwise(super::builtins::BitOp::Xor, None),
                "lessThan" => Primitive::LessThan(None),
                #[cfg(feature = "verified-sources")]
                "convertHash" => Primitive::ConvertHash,
                "hashFile" => Primitive::HashFile(None),
                "hashString" => Primitive::HashString(None),
                "compareVersions" => Primitive::CompareVersions(None),
                "floor" => Primitive::Floor,
                "ceil" => Primitive::Ceil,
                "functionArgs" => Primitive::FunctionArgs,
                "intersectAttrs" => Primitive::IntersectAttrs(None),
                "attrNames" => Primitive::AttrNames,
                "attrValues" => Primitive::AttrValues,
                "catAttrs" => Primitive::CatAttrs(None),
                "zipAttrsWith" => Primitive::ZipAttrsWith(None),
                "hasAttr" => Primitive::HasAttr(None),
                "getAttr" => Primitive::GetAttr(None),
                "listToAttrs" => Primitive::ListToAttrs,
                "tryEval" => Primitive::TryEval,
                #[cfg(feature = "verified-sources")]
                "placeholder" if self.path_mode() => Primitive::Placeholder,
                #[cfg(feature = "verified-sources")]
                "path" if self.archive_mode() => Primitive::Path,
                #[cfg(feature = "verified-sources")]
                "filterSource" if self.archive_mode() => Primitive::FilterSource(None),
                #[cfg(feature = "verified-sources")]
                "pathExists" if self.archive_mode() => Primitive::PathExists,
                #[cfg(feature = "verified-sources")]
                "warn" if self.path_mode() => Primitive::Warn(None),
                #[cfg(feature = "verified-sources")]
                "toFile" if self.path_mode() => Primitive::ToFile(None),
                #[cfg(feature = "verified-sources")]
                "getContext" if self.path_mode() => Primitive::GetContext,
                #[cfg(feature = "verified-sources")]
                "hasContext" if self.path_mode() => Primitive::HasContext,
                #[cfg(feature = "verified-sources")]
                "appendContext" if self.path_mode() => Primitive::AppendContext(None),
                #[cfg(feature = "verified-sources")]
                "addDrvOutputDependencies" if self.path_mode() => {
                    Primitive::AddDrvOutputDependencies
                }
                #[cfg(feature = "verified-sources")]
                "unsafeDiscardOutputDependency" if self.path_mode() => {
                    Primitive::DiscardOutputDependency
                }
                #[cfg(feature = "verified-sources")]
                "unsafeDiscardStringContext" if self.path_mode() => Primitive::DiscardStringContext,
                #[cfg(feature = "verified-sources")]
                "unsafeGetAttrPos" if self.path_mode() => Primitive::UnsafeGetAttrPos(None),
                #[cfg(feature = "verified-sources")]
                "readDir" if self.archive_mode() => Primitive::ReadDir,
                #[cfg(feature = "verified-sources")]
                "readFileType" if self.archive_mode() => Primitive::ReadFileType,
                "readFile" if self.imports.is_some() => Primitive::ReadFile,
                "import" if self.imports.is_some() => Primitive::Import,
                "scopedImport" if self.imports.is_some() => Primitive::ScopedImport(None),
                "derivation" if self.derivations => Primitive::Derivation,
                "fetchurl" => Primitive::SourceFetcher("fetchurl"),
                #[cfg(feature = "verified-sources")]
                "getFlake" if self.identities.records.is_some() => {
                    Primitive::SourceFetcher("getFlake")
                }
                _ => match super::GLOBAL_FETCHERS.into_iter().find(|&key| key == name) {
                    Some(key) => Primitive::SourceFetcher(key),
                    #[cfg(feature = "verified-sources")]
                    None if self.builtin_namespace() && !self.builtin_exists(name)? => {
                        return Ok(None);
                    }
                    None => return Err(Error::UnsupportedBuiltin(name.into())),
                },
            }))),
            Head::Recipe(_) => Err(Error::Unsupported("derivation attribute selection")),
            Head::Set(fields) => self
                .lookup(fields, name)?
                .map(|id| self.force(id, depth))
                .transpose(),
            _ => Ok(None),
        }
    }
}
