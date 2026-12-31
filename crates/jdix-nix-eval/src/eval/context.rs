#[cfg(feature = "verified-sources")]
pub(super) mod output;

use super::{Eval, Head};
use crate::Result;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

// String dependencies describe store identities without authorizing reads.
// Only the evaluator may introduce derivation output references.
// Most contextual strings name a single derivation output or copied path.
// Keep that entry alone until concatenation adds another dependency.
#[derive(Default)]
pub(super) struct Context {
    first: Option<Box<(Rc<str>, Dependencies)>>,
    rest: BTreeMap<Rc<str>, Dependencies>,
}

impl Context {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn len(&self) -> usize {
        usize::from(self.first.is_some()) + self.rest.len()
    }

    fn is_empty(&self) -> bool {
        self.first.is_none()
    }

    #[cfg(feature = "verified-sources")]
    pub(super) fn first_key_value(&self) -> Option<(&Rc<str>, &Dependencies)> {
        self.first.as_deref().map(|(path, deps)| (path, deps))
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&Rc<str>, &Dependencies)> {
        self.first
            .as_deref()
            .map(|(path, deps)| (path, deps))
            .into_iter()
            .chain(&self.rest)
    }

    /// Whether no entry needs a derivation or its outputs.
    #[cfg(feature = "verified-sources")]
    pub(super) fn names_only_paths(&self) -> bool {
        self.iter()
            .all(|(_, deps)| deps.path && !deps.all_outputs && deps.outputs.is_empty())
    }

    // A deep derivation reference becomes a reference to the recipe itself.
    // Explicit output selections on that same recipe are independent.
    #[cfg(feature = "verified-sources")]
    pub(super) fn discard_output_dependency(&mut self) {
        let first = self.first.as_deref_mut().map(|(_, deps)| deps);
        for deps in first.into_iter().chain(self.rest.values_mut()) {
            deps.path |= std::mem::take(&mut deps.all_outputs);
        }
    }

    pub(super) fn dependencies(&mut self, path: Rc<str>) -> &mut Dependencies {
        use std::cmp::Ordering;
        let first = self
            .first
            .get_or_insert_with(|| Box::new((path.clone(), Dependencies::default())));
        match path.cmp(&first.0) {
            Ordering::Less => {
                // Keep iteration in path order even if a smaller key arrives later.
                let (old, deps) =
                    std::mem::replace(first.as_mut(), (path, Dependencies::default()));
                self.rest.insert(old, deps);
                &mut first.1
            }
            Ordering::Equal => &mut first.1,
            Ordering::Greater => self.rest.entry(path).or_default(),
        }
    }
}

impl From<[(Rc<str>, Dependencies); 1]> for Context {
    fn from([entry]: [(Rc<str>, Dependencies); 1]) -> Self {
        Self {
            first: Some(Box::new(entry)),
            rest: BTreeMap::new(),
        }
    }
}

#[cfg(feature = "verified-sources")]
#[derive(Clone)]
pub(super) enum ArchiveCopy {
    Root(crate::bundle::TreeId),
    Subpath(Rc<crate::bundle::SourcePath>),
    /// A directory `builtins.path` copied without a filter, under the name
    /// it gave. The bundle mounts it on first use, once its store path
    /// matches that name.
    Named(Rc<crate::bundle::SourcePath>, Rc<str>),
    /// A directory copied through a path filter. Reads go through a view
    /// of the original tree that the bundle mounts on first use.
    Filtered(Rc<FilteredCopy>),
}

/// What a path filter kept when copying a directory.
#[cfg(feature = "verified-sources")]
pub(crate) struct FilteredCopy {
    pub(crate) tree: crate::bundle::TreeId,
    /// The canonical archive path of the copied directory.
    pub(crate) path: String,
    /// SHA-256 and size of the copy's NAR.
    pub(crate) digest: [u8; 32],
    pub(crate) nar_size: usize,
    /// Canonical archive paths the filter accepted.
    pub(crate) kept: std::collections::BTreeSet<Box<[u8]>>,
}

#[derive(Default)]
pub(super) struct Dependencies {
    pub path: bool,
    // Provenance of an evaluator-issued reference to a typed copy or
    // locked input's outPath.
    // It is separate from Nix's public path flag. Concatenation keeps it,
    // but getContext and appendContext never recreate it.
    #[cfg(feature = "verified-sources")]
    pub archive_copy: Option<ArchiveCopy>,
    pub all_outputs: bool,
    pub outputs: BTreeSet<Rc<str>>,
}

#[derive(Default)]
pub(super) struct StringBuffer {
    pub text: String,
    bytes: Option<Vec<u8>>,
    #[cfg(feature = "verified-sources")]
    pub origin: Option<Rc<crate::bundle::SourcePath>>,
    pub context: Context,
}

impl StringBuffer {
    pub(super) fn is_empty(&self) -> bool {
        self.as_bytes().is_empty()
    }

    pub(super) fn len(&self) -> usize {
        self.as_bytes().len()
    }

    pub(super) fn as_bytes(&self) -> &[u8] {
        self.bytes.as_deref().unwrap_or(self.text.as_bytes())
    }

    pub(super) fn push(&mut self, ch: char) {
        if let Some(bytes) = &mut self.bytes {
            let mut tmp = [0_u8; 4];
            bytes.extend_from_slice(ch.encode_utf8(&mut tmp).as_bytes());
        } else {
            self.text.push(ch);
        }
    }

    pub(super) fn push_str(&mut self, part: &str) {
        if let Some(bytes) = &mut self.bytes {
            bytes.extend_from_slice(part.as_bytes());
        } else {
            self.text.push_str(part);
        }
    }

    pub(super) fn push_bytes(&mut self, part: &[u8]) {
        #[cfg(feature = "verified-sources")]
        {
            self.origin = None;
        }
        let bytes = self
            .bytes
            .get_or_insert_with(|| std::mem::take(&mut self.text).into_bytes());
        bytes.extend_from_slice(part);
    }

    pub(super) fn into_text(self) -> Result<(String, Context)> {
        match self.bytes {
            Some(bytes) => String::from_utf8(bytes)
                .map(|text| (text, self.context))
                .map_err(|_| crate::Error::Unsupported("non-UTF-8 string")),
            None => Ok((self.text, self.context)),
        }
    }

    pub(super) fn finish<'a>(self) -> Head<'a> {
        if let Some(bytes) = self.bytes {
            return match String::from_utf8(bytes) {
                Ok(text) => contextual(text.into(), self.context),
                Err(err) => contextual_bytes(err.into_bytes().into(), self.context),
            };
        }
        #[cfg(feature = "verified-sources")]
        if self.context.is_empty() && self.origin.is_some() {
            return Head::String(super::Plain {
                text: self.text.into(),
                origin: self.origin,
            });
        }
        contextual(self.text.into(), self.context)
    }
}

pub(super) fn contextual<'a>(text: Rc<str>, context: Context) -> Head<'a> {
    if context.is_empty() {
        Head::String(text.into())
    } else {
        Head::ContextString(text, Rc::new(context))
    }
}

pub(super) fn contextual_bytes<'a>(bytes: Rc<[u8]>, context: Context) -> Head<'a> {
    match std::str::from_utf8(&bytes) {
        Ok(text) => contextual(text.into(), context),
        Err(_) if context.is_empty() => Head::ByteString(bytes, None),
        Err(_) => Head::ByteString(bytes, Some(Rc::new(context))),
    }
}

impl<'a> Head<'a> {
    // Use only where Nix consumes the text independently of its dependencies.
    pub(super) fn without_context(self) -> Self {
        match self {
            Self::ContextString(text, _) => Self::String(text.into()),
            Self::ByteString(bytes, _) => Self::ByteString(bytes, None),
            other => other,
        }
    }

    pub(super) fn plain_string(self, expected: &'static str) -> Result<super::Plain> {
        match self {
            Self::String(text) => Ok(text),
            Self::ByteString(_, None) => Err(crate::Error::Unsupported("non-UTF-8 string")),
            _ => Err(crate::Error::Type(expected)),
        }
    }

    pub(super) fn plain_key(self, expected: &'static str) -> Result<super::FieldName<'static>> {
        match self {
            Self::String(text) => Ok(super::FieldName::from(text.text.as_ref())),
            Self::ByteString(bytes, None) => Ok(super::FieldName::from(bytes.as_ref())),
            _ => Err(crate::Error::Type(expected)),
        }
    }
}

impl Eval<'_> {
    /// Whether a grant reaches only a filtered view, which keeps no archive
    /// bytes for its subdirectories.
    #[cfg(feature = "verified-sources")]
    pub(super) fn restricted_grant(&self, copy: &Option<ArchiveCopy>) -> bool {
        let tree = match copy {
            Some(ArchiveCopy::Filtered(_)) => return true,
            Some(ArchiveCopy::Root(tree)) => *tree,
            Some(ArchiveCopy::Subpath(path) | ArchiveCopy::Named(path, _)) => path.target().0,
            None => return false,
        };
        self.imports
            .as_ref()
            .is_some_and(|i| i.bundle.filtered_copy(tree).is_some())
    }

    pub(super) fn merge_context(&mut self, dest: &mut Context, source: &Context) -> Result<()> {
        for (path, deps) in source.iter() {
            // Charge even repeated dependencies and output comparisons.
            self.charge_insert(path.as_ref(), dest.len())?;
            let (len, single) = (dest.len(), dest.rest.is_empty());
            let entry = dest.dependencies(path.clone());
            entry.path |= deps.path;
            // An ordinary grant can copy anything a filtered one with the
            // same store path can, for less work, so it wins whichever
            // came first.
            #[cfg(feature = "verified-sources")]
            if deps.archive_copy.is_some()
                && (entry.archive_copy.is_none()
                    || (self.restricted_grant(&entry.archive_copy)
                        && !self.restricted_grant(&deps.archive_copy)))
            {
                entry.archive_copy = deps.archive_copy.clone();
            }
            entry.all_outputs |= deps.all_outputs;
            for name in &deps.outputs {
                self.charge_insert(name.as_ref(), entry.outputs.len())?;
                entry.outputs.insert(name.clone());
            }
            // About the memory of a new entry, and of the map's first node.
            if dest.len() > len {
                self.count_bulk(160)?;
            }
            if single && !dest.rest.is_empty() {
                self.count_bulk(896)?;
            }
        }
        Ok(())
    }
}

#[cfg(feature = "verified-sources")]
mod operations {
    use super::{Context, Eval, Head, contextual, contextual_bytes};
    use crate::eval::{Fields, Id, Primitive, Thunk};
    use crate::{Error, Result};
    use std::rc::Rc;

    impl<'a> Eval<'a> {
        // Logical text paths describe dependencies without materializing
        // files or granting any new read or import capability.
        pub(in crate::eval) fn text_path(
            &mut self,
            name: Id,
            body: Id,
            depth: usize,
        ) -> Result<Head<'a>> {
            let name = self
                .force(name, depth)?
                .plain_string("context-free text object name")?;
            let value = self.force(body, depth)?;
            let (text, context) = match &value {
                Head::String(s) => (&s.text, None),
                Head::ContextString(s, c) => (s, Some(c.as_ref())),
                Head::ByteString(..) => return Err(Error::Unsupported("non-UTF-8 string")),
                _ => return Err(Error::Type("text object contents")),
            };
            self.charge(512 + name.len() + text.len())?;
            let mut references = Vec::new();
            if let Some(context) = context {
                for (path, deps) in context.iter() {
                    self.charge(192 + path.len())?;
                    if !deps.path || deps.all_outputs || !deps.outputs.is_empty() {
                        return Err(Error::Unsupported("text object depends on a derivation"));
                    }
                    references.push(path.as_ref());
                }
            }
            let path: Rc<str> = jdix_store::identity::text(&name, text.as_bytes(), &references)
                .map_err(|_| Error::Type("text object name or reference"))?
                .into();
            if self.identities.records.is_some() {
                if !references.is_empty() {
                    self.identities.text_references.insert(
                        path.clone(),
                        references.iter().map(|&r| Rc::from(r)).collect(),
                    );
                }
                if !path.ends_with(".drv")
                    && text.len() <= jdix_store::MAX_TEXT
                    && !self.identities.generated_texts.contains_key(path.as_ref())
                {
                    let refs_bytes: usize = references.iter().map(|r| r.len() + 32).sum();
                    self.charge(text.len().saturating_add(refs_bytes))?;
                    self.identities.generated_texts.insert(
                        path.to_string(),
                        crate::verified::GeneratedText {
                            contents: text.as_bytes().to_vec(),
                            references: references.into_iter().map(str::to_owned).collect(),
                        },
                    );
                }
            }
            let mut context = Context::new();
            context.dependencies(path.clone()).path = true;
            Ok(contextual(path, context))
        }

        pub(in crate::eval) fn string_context(
            &mut self,
            op: Primitive,
            arg: Id,
            depth: usize,
        ) -> Result<Head<'a>> {
            let (id, append) = match op {
                Primitive::AppendContext(None) => {
                    return Ok(Head::Primitive(Primitive::AppendContext(Some(arg))));
                }
                Primitive::AppendContext(Some(id)) => (id, true),
                _ => (arg, false),
            };
            let value = self.force(id, depth)?;
            let context = match &value {
                Head::String(_) => None,
                Head::ContextString(_, context) => Some(context.as_ref()),
                Head::ByteString(_, context) => context.as_deref(),
                _ => return Err(Error::Type("string for context operation")),
            };
            if !append {
                if matches!(op, Primitive::HasContext) {
                    return Ok(Head::Bool(context.is_some()));
                }
                return self.context_fields(context.unwrap_or(&Context::new()));
            }
            let Head::Set(entries) = self.force(arg, depth)? else {
                return Err(Error::Type("context attribute set"));
            };
            let mut roots = Vec::new();
            for (path, id) in self.observed(&entries)? {
                self.charge(128 + path.len())?;
                // Nix checks store validity even for a false path flag. The
                // complete archives are our only verified objects, never
                // one of their files.
                let complete = path
                    .as_str()
                    .and_then(|path| self.archive_tree_of(path))
                    .is_some_and(|(_, rest)| rest.is_empty());
                if !complete {
                    return Err(Error::Unsupported("unverified string context"));
                }
                let Head::Set(attrs) = self.force(*id, depth)? else {
                    return Err(Error::Type("context entry"));
                };
                if self.context_flag(&attrs, "path", depth)? {
                    roots.push(path.clone());
                }
                if self.context_flag(&attrs, "allOutputs", depth)? {
                    return Err(Error::Unsupported("derivation context on archive"));
                }
                if let Some(id) = self.lookup(&attrs, "outputs")? {
                    let Head::List(outputs) = self.force(id, depth)? else {
                        return Err(Error::Type("context outputs list"));
                    };
                    if !outputs.is_empty() {
                        return Err(Error::Unsupported("derivation context on archive"));
                    }
                }
            }
            if roots.is_empty() {
                return Ok(value);
            }
            let mut result = Context::new();
            for root in roots {
                self.charge(128 + root.len())?;
                let root = root.try_str()?;
                result.dependencies(root.into()).path = true;
            }
            if let Some(old) = context {
                self.merge_context(&mut result, old)?;
            }
            Ok(match value {
                Head::String(text) => contextual(text.text, result),
                Head::ContextString(text, _) => contextual(text, result),
                Head::ByteString(bytes, _) => contextual_bytes(bytes, result),
                _ => unreachable!("matched above"),
            })
        }

        fn context_flag(&mut self, fields: &Fields<'a>, name: &str, depth: usize) -> Result<bool> {
            let Some(id) = self.lookup(fields, name)? else {
                return Ok(false);
            };
            let Head::Bool(flag) = self.force(id, depth)? else {
                return Err(Error::Type("boolean context flag"));
            };
            Ok(flag)
        }

        fn context_fields(&mut self, context: &Context) -> Result<Head<'a>> {
            let mut result = Vec::new();
            for (path, deps) in context.iter() {
                self.charge(5 * 128 + path.len())?;
                let mut attrs = Vec::new();
                if deps.all_outputs {
                    attrs.push((
                        "allOutputs".into(),
                        self.push(Thunk::Done(Head::Bool(true))),
                    ));
                }
                if !deps.outputs.is_empty() {
                    let mut names = Vec::new();
                    for name in &deps.outputs {
                        self.charge(128)?;
                        names.push(self.push(Thunk::Done(Head::String(name.clone().into()))));
                    }
                    attrs.push(("outputs".into(), self.push(Thunk::Done(self.list(names)))));
                }
                if deps.path {
                    attrs.push(("path".into(), self.push(Thunk::Done(Head::Bool(true)))));
                }
                result.push((
                    path.to_string().into(),
                    self.push(Thunk::Done(Head::Set(Rc::new(attrs.into())))),
                ));
            }
            Ok(Head::Set(Rc::new(result.into())))
        }
    }
}

#[cfg(all(test, feature = "verified-sources"))]
mod tests {
    use super::{Context, Dependencies, Eval, StringBuffer, contextual};
    use crate::eval::{Primitive, Thunk};
    use crate::{Error, Value, parse};

    #[test]
    fn dependencies_stay_sorted_when_the_first_path_changes() {
        let mut context = Context::new();
        context.dependencies("c".into()).path = true;
        context.dependencies("a".into()).all_outputs = true;
        context.dependencies("b".into()).path = true;
        context.dependencies("c".into()).all_outputs = true;
        assert_eq!(context.len(), 3);
        assert_eq!(
            context
                .iter()
                .map(|(key, deps)| (key.as_ref(), deps.path, deps.all_outputs))
                .collect::<Vec<_>>(),
            [("a", false, true), ("b", true, false), ("c", true, true)]
        );
    }

    #[test]
    fn internal_derivation_dependencies_are_sorted_merged_and_metered() {
        let (expr, order) = parse::parse("null").unwrap();
        let (mut eval, _) = Eval::new(&expr, &order, false, None).unwrap();
        let drv = "/nix/store/00000000000000000000000000000000-example.drv";
        let mut buffer = StringBuffer::default();
        for output in [Some("out"), None, Some("dev"), Some("out")] {
            let deps = Dependencies {
                all_outputs: output.is_none(),
                outputs: output.into_iter().map(Into::into).collect(),
                ..Default::default()
            };
            let value = contextual("x".into(), Context::from([(drv.into(), deps)]));
            eval.append_string(&mut buffer, value).unwrap();
        }
        let head = buffer.finish();
        let id = eval.push(Thunk::Done(head.clone()));
        let attrs = eval.string_context(Primitive::GetContext, id, 0).unwrap();
        let expected = Value::Attrs(
            [
                ("allOutputs".into(), Value::Bool(true)),
                (
                    "outputs".into(),
                    Value::List(vec![
                        Value::String("dev".into()),
                        Value::String("out".into()),
                    ]),
                ),
            ]
            .into(),
        );
        assert_eq!(
            eval.materialize(attrs, &mut Vec::new()),
            Ok(Value::Attrs([(drv.into(), expected)].into()))
        );

        let mut result = StringBuffer::default();
        eval.append_string(&mut result, head.clone()).unwrap();
        eval.budget = 4;
        assert_eq!(eval.append_string(&mut result, head), Err(Error::Limit));
    }
}
