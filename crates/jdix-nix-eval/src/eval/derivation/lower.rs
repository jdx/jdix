//! Lower derivations only when a path is forced. No output is
//! realised and no path string grants access to a host file or the store.
use crate::eval::{
    Context, Eval, Head, Id, StringBuffer, builtins::Coercion, context::Dependencies,
};
use crate::{Error, Result};
use jdix_store::derivation::{Derivation, FixedHash, Input};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

mod deep;

/// An all-zero SHA-512 digest in hexadecimal. Shorter digests are prefixes.
const ZERO_HEX: &str = "00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000";

// Cache only the identities needed by dependents, never the full ATerm.
struct Computed {
    drv_path: String,
    outputs: Rc<BTreeMap<String, String>>,
    input_hash: [u8; 32],
}

#[derive(Default)]
pub(in crate::eval) struct Identities {
    recipes: BTreeMap<Id, Rc<Computed>>,
    pub(in crate::eval) text_references: BTreeMap<Rc<str>, Vec<Rc<str>>>,
    hashes: BTreeMap<Rc<str>, [u8; 32]>,
    /// When enabled, every lowered derivation needed to assemble version 4 JSON,
    /// keyed by its `.drv` store path.
    pub(in crate::eval) records: Option<BTreeMap<String, Recorded>>,
    pub(in crate::eval) generated_sources: BTreeMap<String, Vec<u8>>,
    #[cfg(feature = "verified-sources")]
    pub(in crate::eval) generated_texts: BTreeMap<String, crate::verified::GeneratedText>,
    #[cfg(feature = "verified-sources")]
    pub(in crate::eval) persistent_copies: BTreeSet<String>,
    /// Units for the persistent copies recorded before the first imported
    /// output. Only an evaluation that reads one pays them.
    #[cfg(feature = "verified-sources")]
    pub(in crate::eval) uncharged_copies: usize,
    #[cfg(feature = "verified-sources")]
    pub(in crate::eval) copied_subpaths: BTreeMap<String, (crate::bundle::TreeId, String)>,
    /// Copied paths that some tree other than a locked input recorded. Only
    /// the others skip the evaluation-time link check, whichever tree
    /// recorded a path first.
    #[cfg(feature = "verified-sources")]
    pub(in crate::eval) checked_copies: BTreeSet<String>,
    /// Filtered copies by store path, with their names. Their NARs are
    /// rebuilt from the recorded decisions only when the closure needs them.
    #[cfg(feature = "verified-sources")]
    pub(in crate::eval) filtered_copies: BTreeMap<String, (Rc<crate::eval::FilteredCopy>, String)>,
}

impl Identities {
    /// Record a copy of `relative` in `tree` at `path`. The first record
    /// supplies the bytes; `locked` says whether `tree` is a locked input.
    #[cfg(feature = "verified-sources")]
    pub(in crate::eval) fn record_copy(
        &mut self,
        path: &str,
        tree: crate::bundle::TreeId,
        relative: String,
        locked: bool,
    ) {
        if !locked {
            self.checked_copies.insert(path.to_owned());
        }
        self.copied_subpaths
            .entry(path.to_owned())
            .or_insert((tree, relative));
    }

    pub(in crate::eval) fn take_records(&mut self) -> BTreeMap<String, Recorded> {
        // Transfer ownership of shared output paths to the reachable records.
        self.recipes.clear();
        self.hashes.clear();
        self.records.take().unwrap_or_default()
    }
}

/// Defer constructing JSON objects for the environment, outputs and input
/// edges until closure traversal, after the evaluator heap has been released.
#[derive(Clone)]
pub(in crate::eval) struct Recorded {
    name: String,
    system: String,
    builder: String,
    args: Vec<serde_json::Value>,
    env: Vec<(String, serde_json::Value)>,
    structured: Option<serde_json::Map<String, serde_json::Value>>,
    fixed: Option<FixedHash>,
    pub(in crate::eval) outputs: Rc<BTreeMap<String, String>>,
    inputs: Vec<(String, Vec<serde_json::Value>)>,
    pub(in crate::eval) sources: Vec<String>,
    aterm: String,
}

fn bare(path: &str) -> &str {
    path.strip_prefix("/nix/store/").unwrap_or(path)
}

impl Recorded {
    /// The size of its ATerm, which holds every other field.
    pub(in crate::eval) fn size(&self) -> usize {
        self.aterm.len()
    }

    pub(in crate::eval) fn finish(
        self,
        pending: &mut Vec<String>,
        sources: &mut BTreeSet<String>,
    ) -> ((BTreeMap<String, String>, serde_json::Value), String) {
        use serde_json::{Map, Value, json};
        let mut drvs = Map::new();
        for (path, outputs) in self.inputs {
            let mut input = json!({ "dynamicOutputs": {} });
            input["outputs"] = Value::Array(outputs);
            drvs.insert(bare(&path).to_owned(), input);
            pending.push(path);
        }
        let mut env: Map<String, Value> = self.env.into_iter().collect();
        let mut paths = Map::new();
        for (name, path) in self.outputs.iter() {
            env.insert(name.clone(), path.as_str().into());
            paths.insert(
                name.clone(),
                match self.fixed {
                    Some(hash) => json!({ "hash": hash.sri(), "method": hash.method() }),
                    None => json!({ "path": bare(path) }),
                },
            );
        }
        let srcs: Vec<&str> = self.sources.iter().map(|path| bare(path)).collect();
        let mut json = json!({ "version": 4, "inputs": { "srcs": srcs } });
        sources.extend(self.sources);
        json["name"] = Value::String(self.name);
        json["system"] = Value::String(self.system);
        json["builder"] = Value::String(self.builder);
        json["args"] = Value::Array(self.args);
        json["inputs"]["drvs"] = Value::Object(drvs);
        // Move the completed subtrees into place. json! would serialize them again.
        json["env"] = Value::Object(env);
        json["outputs"] = Value::Object(paths);
        if let Some(attrs) = self.structured {
            json["structuredAttrs"] = Value::Object(attrs);
        }
        ((Rc::unwrap_or_clone(self.outputs), json), self.aterm)
    }

    // Version 4 names store objects by their base names. Structured
    // attributes appear as an object, with only the outputs left in env.
    fn new(
        recipe: &Derivation<'_>,
        structured: Option<serde_json::Map<String, serde_json::Value>>,
        outputs: Rc<BTreeMap<String, String>>,
        fixed: Option<FixedHash>,
        aterm: String,
    ) -> Self {
        use serde_json::Value;
        let env = match structured {
            Some(_) => Vec::new(),
            None => recipe
                .env
                .iter()
                .map(|(k, v)| ((*k).to_owned(), Value::from(*v)))
                .collect(),
        };
        Self {
            name: recipe.name.to_owned(),
            system: recipe.system.to_owned(),
            builder: recipe.builder.to_owned(),
            args: recipe.args.iter().map(|v| Value::from(*v)).collect(),
            structured,
            fixed,
            env,
            outputs,
            inputs: recipe
                .inputs
                .iter()
                .map(|(path, input)| {
                    (
                        (*path).to_owned(),
                        input
                            .outputs
                            .iter()
                            .map(|name| Value::from(*name))
                            .collect(),
                    )
                })
                .collect(),
            sources: recipe
                .sources
                .iter()
                .map(|path| (*path).to_owned())
                .collect(),
            aterm,
        }
    }
}

impl<'a> Eval<'a> {
    pub(in crate::eval) fn logical_path(
        &mut self,
        args: Id,
        output: Option<Id>,
        depth: usize,
    ) -> Result<Head<'a>> {
        if depth >= self.depth_limit {
            return Err(Error::Limit);
        }
        self.charge(1024)?;
        let computed = if let Some(value) = self.identities.recipes.get(&args) {
            value.clone()
        } else {
            let value = Rc::new(self.lower(args, depth)?);
            self.identities
                .hashes
                .insert(value.drv_path.as_str().into(), value.input_hash);
            self.identities.recipes.insert(args, value.clone());
            value
        };
        let mut deps = Dependencies::default();
        let text = if let Some(id) = output {
            let name = self
                .force(id, depth)?
                .plain_string("derivation output name")?;
            let path = computed
                .outputs
                .get(name.as_ref())
                .ok_or(Error::Type("unknown output"))?;
            deps.outputs.insert(name.text);
            path
        } else {
            deps.all_outputs = true;
            &computed.drv_path
        };
        let context = Context::from([(computed.drv_path.as_str().into(), deps)]);
        Ok(Head::ContextString(text.as_str().into(), Rc::new(context)))
    }

    fn lower(&mut self, id: Id, depth: usize) -> Result<Computed> {
        let Head::Set(fields) = self.force(id, depth)? else {
            return Err(Error::Type("derivation arguments"));
        };
        let skip_null = match self.lookup(&fields, "__ignoreNulls")? {
            None => false,
            Some(id) => match self.force(id, depth)? {
                Head::Bool(value) => value,
                _ => return Err(Error::Type("__ignoreNulls boolean")),
            },
        };
        let structured = match self.lookup(&fields, "__structuredAttrs")? {
            None => false,
            Some(id) => match self.force(id, depth)? {
                Head::Bool(value) => value,
                _ => return Err(Error::Type("__structuredAttrs boolean")),
            },
        };
        let mut json = serde_json::Map::new();
        let mut env = BTreeMap::new();
        let mut args = Vec::new();
        let mut context = Context::new();
        let mut outputs = BTreeSet::new();
        for (key, id) in fields.iter() {
            self.charge(256 + key.len().saturating_mul(8))?;
            let key = key.try_str()?;
            // Nix 2.36 consumes the enabled flag and stores builder args
            // separately. Neither appears in the structured JSON.
            if key == "__ignoreNulls" || (structured && key == "__structuredAttrs") {
                continue;
            }
            // Other double-underscore names are ordinary environment data.
            // The builder applies its own restrictions at execution time.
            if matches!(key, "__functor" | "__toString") {
                return Err(Error::Unsupported("special derivation attributes"));
            }
            let value = self.force(*id, depth)?;
            if skip_null && matches!(value, Head::Null) {
                continue;
            }
            // Nix keeps __noChroot as ordinary data, read only by the
            // builder. Disabled, as nixpkgs writes isDarwin on Linux, it
            // asks for nothing; any other value would leave the sandbox.
            if key == "__noChroot" && !matches!(value, Head::Bool(false)) {
                return Err(Error::Unsupported("special derivation attributes"));
            }
            // These experimental flags are consumed by Nix itself. Even
            // when false, they must not enter the derivation record.
            if matches!(key, "__contentAddressed" | "__impure") {
                if matches!(value, Head::Bool(false)) {
                    continue;
                }
                return Err(Error::Unsupported("special derivation attributes"));
            }
            match (key, &value) {
                ("args", Head::List(items)) => {
                    for &id in items.iter() {
                        let arg = self.force(id, depth)?;
                        args.push(self.lower_string(arg, &mut context, depth)?);
                    }
                    continue;
                }
                ("args", _) => return Err(Error::Type("derivation argument list")),
                ("outputs", Head::List(items)) => {
                    for &id in items.iter() {
                        self.charge(1024)?;
                        let name = self.force(id, depth)?.plain_string("output name")?;
                        if name.as_ref() == "drvPath" || !outputs.insert(name.text) {
                            return Err(Error::Type("invalid derivation outputs"));
                        }
                    }
                }
                (
                    "name" | "system" | "outputHash" | "outputHashMode" | "outputHashAlgo",
                    Head::String(_),
                ) => {}
                // Null becomes the empty string here, as for any variable.
                ("outputHash", Head::Null) if !structured => {}
                (
                    "name" | "system" | "outputHash" | "outputHashMode" | "outputHashAlgo",
                    Head::ByteString(_, None),
                ) => {
                    return Err(Error::Unsupported("non-UTF-8 string"));
                }
                ("name" | "system" | "outputHash" | "outputHashMode" | "outputHashAlgo", _) => {
                    return Err(Error::Type("plain name, system and hash fields"));
                }
                _ => {}
            }
            if structured {
                self.charge(key.len().saturating_mul(16))?;
                json.insert(
                    key.to_owned(),
                    self.structured_value(value.clone(), &mut context, depth + 1, 0)?,
                );
                if !matches!(
                    key,
                    "name"
                        | "system"
                        | "builder"
                        | "outputHash"
                        | "outputHashMode"
                        | "outputHashAlgo"
                ) {
                    continue;
                }
            }
            env.insert(key, self.lower_string(value, &mut context, depth)?);
        }
        if outputs.is_empty() {
            outputs.insert(Rc::from("out"));
        }
        if context.iter().any(|(_, deps)| deps.all_outputs) {
            self.identities
                .expand_deep(&mut context, &mut self.budget)?;
        }
        let mut inputs = BTreeMap::new();
        let mut sources = BTreeSet::new();
        for (path, deps) in context.iter() {
            if deps.path {
                sources.insert(path.as_ref());
            }
            if !deps.outputs.is_empty() {
                let input_hash = *self
                    .identities
                    .hashes
                    .get(path)
                    .ok_or(Error::Unsupported("unknown input derivation"))?;
                inputs.insert(
                    path.as_ref(),
                    Input {
                        input_hash,
                        outputs: deps.outputs.iter().map(AsRef::as_ref).collect(),
                    },
                );
            }
        }
        let field = |key: &str| {
            env.get(key)
                .map(String::as_str)
                .ok_or(Error::Unsupported("incomplete derivation"))
        };
        let name = field("name")?;
        if name.ends_with(".drv") {
            return Err(Error::Type("reserved derivation name suffix"));
        }
        let encoded;
        let variables = if structured {
            encoded = crate::eval::json::encode_object(&json);
            BTreeMap::from([("__json", encoded.as_str())])
        } else {
            // Nix evaluates shadowed fields for their dependencies before
            // replacing their values with the paths of the named outputs.
            env.iter()
                .filter(|(key, _)| !outputs.contains(**key))
                .map(|(&key, value)| (key, value.as_str()))
                .collect()
        };
        let recipe = Derivation {
            name,
            outputs: outputs.iter().map(AsRef::as_ref).collect(),
            inputs,
            sources,
            system: field("system")?,
            builder: field("builder")?,
            args: args.iter().map(String::as_str).collect(),
            env: variables,
        };
        let algo = env.get("outputHashAlgo").map(String::as_str);
        let mode = env.get("outputHashMode").map(String::as_str);
        let structured = structured.then_some(json);
        if let Some(hash) = env.get("outputHash") {
            // Nix skips only '\n' on unpadded SRI hashes (for example devbox's
            // trailing '\n'), and on padded SRI hashes accepts trailing ASCII
            // whitespace as well as one extra '=' in SHA-256 SRI (for example
            // nixpkgs' Python 3.13.16) or single '=' padding on 2-pad SHA-512/MD5
            // SRI (for example nixpkgs' ghostscript-10.02.1). Keep the original
            // spelling in the recipe. Only the output digest uses the canonical
            // form.
            let digest = if hash.starts_with("sha256-")
                || hash.starts_with("sha512-")
                || hash.starts_with("sha1-")
                || hash.starts_with("md5-")
            {
                let trimmed = hash.trim_end_matches(|c: char| c.is_ascii_whitespace());
                if trimmed.ends_with('=') {
                    trimmed
                } else {
                    hash.trim_end_matches('\n')
                }
            } else {
                hash.as_str()
            };
            let digest = digest
                .strip_suffix('=')
                .filter(|s| {
                    (s.starts_with("sha256-")
                        && s.len() == "sha256-".len() + 44
                        && s.ends_with('='))
                        || (s.starts_with("sha512-")
                            && s.len() == "sha512-".len() + 86
                            && !s.ends_with('='))
                        || (s.starts_with("md5-")
                            && s.len() == "md5-".len() + 22
                            && !s.ends_with('='))
                })
                .unwrap_or(digest);
            // Nix reads an empty hash with an explicit algorithm as that
            // algorithm's all-zero digest, for example an unfilled `mvnHash`.
            // The recipe keeps the empty string, and since no real output has
            // that digest, realizing the derivation still fails.
            let digest = match (digest, algo) {
                ("", Some("sha256")) => &ZERO_HEX[..64],
                ("", Some("sha1")) => &ZERO_HEX[..40],
                ("", Some("sha512")) => ZERO_HEX,
                ("", Some("md5")) => &ZERO_HEX[..32],
                _ => digest,
            };
            let hash = FixedHash::parse(digest, algo, mode)
                .map_err(|_| Error::Unsupported("invalid or unsupported output hash"))?;
            let fixed = recipe
                .compute_fixed(hash)
                .map_err(|_| Error::Unsupported("invalid fixed derivation fields"))?;
            let outputs = Rc::new(BTreeMap::from([("out".to_owned(), fixed.output.path)]));
            if let Some(records) = &mut self.identities.records {
                self.budget = self
                    .budget
                    .checked_sub(fixed.aterm.len().saturating_mul(4))
                    .ok_or(Error::Limit)?;
                records.insert(
                    fixed.drv_path.clone(),
                    Recorded::new(
                        &recipe,
                        structured,
                        outputs.clone(),
                        Some(hash),
                        fixed.aterm,
                    ),
                );
            }
            Ok(Computed {
                drv_path: fixed.drv_path,
                outputs,
                input_hash: fixed.output.input_hash,
            })
        } else {
            if algo.is_some() || mode.is_some() {
                return Err(Error::Unsupported("hash attributes without an output hash"));
            }
            let ordinary = recipe
                .compute()
                .map_err(|_| Error::Unsupported("invalid derivation fields"))?;
            let outputs = Rc::new(ordinary.outputs);
            if let Some(records) = &mut self.identities.records {
                self.budget = self
                    .budget
                    .checked_sub(ordinary.aterm.len().saturating_mul(4))
                    .ok_or(Error::Limit)?;
                records.insert(
                    ordinary.drv_path.clone(),
                    Recorded::new(&recipe, structured, outputs.clone(), None, ordinary.aterm),
                );
            }
            Ok(Computed {
                drv_path: ordinary.drv_path,
                outputs,
                input_hash: ordinary.input_hash,
            })
        }
    }

    pub(super) fn lower_string(
        &mut self,
        value: Head<'a>,
        context: &mut Context,
        depth: usize,
    ) -> Result<String> {
        let mut buffer = StringBuffer::default();
        self.stringify(
            value,
            &mut buffer,
            &mut Vec::new(),
            depth + 1,
            Coercion::Derivation,
        )?;
        // Bound the extra serialization copies, including escaped ATerm data.
        let (text, buf_context) = buffer.into_text()?;
        self.charge(text.len().saturating_mul(8))?;
        self.merge_context(context, &buf_context)?;
        Ok(text)
    }
}
