use super::{Eval, FieldName, Fields, Thunk};
use crate::{Error, Result};
use std::rc::Rc;

// Observed via `builtins.attrNames builtins` in a pure Nix 2.36.0 flake.
// This describes field presence, including fields whose implementation
// we reject. The derivation fixture pins the entire sorted list.
const PURE_NAMES: &[&str] = &[
    "abort",
    "add",
    "addDrvOutputDependencies",
    "addErrorContext",
    "all",
    "any",
    "appendContext",
    "attrNames",
    "attrValues",
    "baseNameOf",
    "bitAnd",
    "bitOr",
    "bitXor",
    "break",
    "builtins",
    "catAttrs",
    "ceil",
    "compareVersions",
    "concatLists",
    "concatMap",
    "concatStringsSep",
    "convertHash",
    "deepSeq",
    "derivation",
    "derivationStrict",
    "dirOf",
    "div",
    "elem",
    "elemAt",
    "false",
    "fetchGit",
    "fetchMercurial",
    "fetchTarball",
    "fetchTree",
    "fetchurl",
    "filter",
    "filterSource",
    "findFile",
    "flakeRefToString",
    "floor",
    "foldl'",
    "fromJSON",
    "fromTOML",
    "functionArgs",
    "genList",
    "genericClosure",
    "getAttr",
    "getContext",
    "getEnv",
    "getFlake",
    "groupBy",
    "hasAttr",
    "hasContext",
    "hashFile",
    "hashString",
    "head",
    "import",
    "intersectAttrs",
    "isAttrs",
    "isBool",
    "isFloat",
    "isFunction",
    "isInt",
    "isList",
    "isNull",
    "isPath",
    "isString",
    "langVersion",
    "length",
    "lessThan",
    "listToAttrs",
    "map",
    "mapAttrs",
    "match",
    "mul",
    "nixPath",
    "nixVersion",
    "null",
    "parseDrvName",
    "parseFlakeRef",
    "partition",
    "path",
    "pathExists",
    "placeholder",
    "readDir",
    "readFile",
    "readFileType",
    "removeAttrs",
    "replaceStrings",
    "scopedImport",
    "seq",
    "sort",
    "split",
    "splitVersion",
    "storeDir",
    "storePath",
    "stringLength",
    "sub",
    "substring",
    "tail",
    "throw",
    "toFile",
    "toJSON",
    "toPath",
    "toString",
    "toXML",
    "trace",
    "traceVerbose",
    "true",
    "tryEval",
    "typeOf",
    "unsafeDiscardOutputDependency",
    "unsafeDiscardStringContext",
    "unsafeGetAttrPos",
    "warn",
    "zipAttrsWith",
];

impl<'a> Eval<'a> {
    // The namespace is immutable. Share the individual lazy selections across
    // overlays, so inspecting a key or overriding it cannot run the builtin.
    /// Whether `builtins` is the whole pure Nix 2.36 set: it can be listed
    /// and updated, and a name it lacks is a missing attribute. True in
    /// verified closures and when printing a value.
    pub(super) fn builtin_namespace(&self) -> bool {
        self.namespace || self.identities.records.is_some()
    }

    pub(super) fn builtin_fields(&mut self) -> Result<Rc<Fields<'a>>> {
        if let Some(fields) = &self.builtin_fields {
            return Ok(fields.clone());
        }
        self.charge(128)?;
        // Nix shares global values with their entries in builtins. Use
        // the original lexical globals, never the caller's visible names.
        let globals = self
            .imports
            .as_ref()
            .ok_or(Error::InvalidSourcePath)?
            .global_fields()?
            .clone();
        let source = self
            .lookup(&globals, "builtins")?
            .ok_or_else(|| Error::Missing("builtins".into()))?;
        let mut fields = Vec::with_capacity(PURE_NAMES.len());
        for &name in PURE_NAMES {
            self.charge(192 + name.len())?;
            let id = if let Some(id) = self.lookup(&globals, name)? {
                id
            } else if let Some(id) = self.lookup(&globals, &format!("__{name}"))? {
                id
            } else {
                self.push(Thunk::Inherited(source, name))
            };
            fields.push((FieldName::from(name), id));
        }
        let fields = Rc::new(Fields::Flat(fields));
        self.builtin_fields = Some(fields.clone());
        Ok(fields)
    }

    pub(super) fn builtin_exists(&mut self, key: &str) -> Result<bool> {
        let fields = self.builtin_fields()?;
        Ok(self.lookup(&fields, key)?.is_some())
    }
}
