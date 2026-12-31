//! Pure recipe metadata for the archive-only fetchurl import. The URL is
//! data. This module neither resolves it nor implements a builder.

use super::{Eval, Fields, Head, Id, Primitive, Thunk};
use crate::{Error, Result};
use std::rc::Rc;

// Sorted for functionArgs and argument validation. Only url is required.
pub(super) const PARAMETERS: [&str; 13] = [
    "executable",
    "hash",
    "impure",
    "md5",
    "name",
    "outputHash",
    "outputHashAlgo",
    "sha1",
    "sha256",
    "sha512",
    "system",
    "unpack",
    "url",
];

#[derive(Clone, Copy)]
pub(super) enum DefaultField {
    Algorithm,
    Hash,
    Mode,
}

impl<'a> Eval<'a> {
    pub(super) fn fetch_url(&mut self, arg: Id, depth: usize) -> Result<Head<'a>> {
        let Head::Set(args) = self.force(arg, depth)? else {
            return Err(Error::Type("fetchurl arguments"));
        };
        let url = self
            .lookup(&args, "url")?
            .ok_or_else(|| Error::Missing("url".into()))?;
        for (name, _) in self.observed(&args)? {
            self.charge(64 + name.len())?;
            if name
                .as_str()
                .is_none_or(|key| PARAMETERS.binary_search(&key).is_err())
            {
                return Err(Error::Unexpected(name.to_string()));
            }
        }
        if self.fetch_flag(&args, "impure", depth)? {
            return Err(Error::Unsupported("impure fetchurl"));
        }
        // Fixed field names, the proxy-name list and at most four delayed
        // default computations. The proxy variables themselves are never read.
        self.charge(32 * 128)?;
        let proxies: Vec<_> = [
            "http_proxy",
            "https_proxy",
            "ftp_proxy",
            "all_proxy",
            "no_proxy",
        ]
        .into_iter()
        .map(|name| self.push(Thunk::Done(Head::String(name.into()))))
        .collect();
        let name = if self.lookup(&args, "name")?.is_some() {
            Thunk::Inherited(arg, "name")
        } else {
            let text = self.deferred_call(Primitive::ToString, url);
            let id = self.push(text);
            self.deferred_call(Primitive::BaseNameOf, id)
        };
        let mut fields = Vec::new();
        // Fields must be sorted for the evaluator's metered binary search.
        for (key, thunk) in [
            (
                "builder",
                Thunk::Done(Head::String("builtin:fetchurl".into())),
            ),
            (
                "executable",
                self.fetch_option(&args, arg, "executable", None)?,
            ),
            ("impureEnvVars", Thunk::Done(self.list(proxies))),
            ("name", name),
            (
                "outputHash",
                self.fetch_option(&args, arg, "outputHash", Some(DefaultField::Hash))?,
            ),
            (
                "outputHashAlgo",
                self.fetch_option(&args, arg, "outputHashAlgo", Some(DefaultField::Algorithm))?,
            ),
            (
                "outputHashMode",
                self.deferred_call(Primitive::FetchDefault(DefaultField::Mode), arg),
            ),
            ("preferLocalBuild", Thunk::Done(Head::Bool(true))),
            // The legacy system argument is accepted but ignored.
            ("system", Thunk::Done(Head::String("builtin".into()))),
            ("unpack", self.fetch_option(&args, arg, "unpack", None)?),
            ("url", Thunk::Inherited(arg, "url")),
            ("urls", Thunk::Done(self.list(vec![url]))),
        ] {
            fields.push((key.into(), self.internal_field(thunk)?));
        }
        let recipe = self.push(Thunk::Done(Head::Set(Rc::new(fields.into()))));
        self.derivation_metadata(recipe, depth)
    }

    fn fetch_option(
        &mut self,
        args: &Fields<'a>,
        arg: Id,
        key: &'static str,
        default: Option<DefaultField>,
    ) -> Result<Thunk<'a>> {
        if self.lookup(args, key)?.is_some() {
            Ok(Thunk::Inherited(arg, key))
        } else if let Some(field) = default {
            Ok(self.deferred_call(Primitive::FetchDefault(field), arg))
        } else {
            Ok(Thunk::Done(Head::Bool(false)))
        }
    }

    fn deferred_call(&mut self, op: Primitive, argument: Id) -> Thunk<'a> {
        let function = self.push(Thunk::Done(Head::Primitive(op)));
        Thunk::Mapped { function, argument }
    }

    fn fetch_flag(&mut self, args: &Fields<'a>, key: &str, depth: usize) -> Result<bool> {
        let Some(id) = self.lookup(args, key)? else {
            return Ok(false);
        };
        let Head::Bool(flag) = self.force(id, depth)? else {
            return Err(Error::Type("boolean fetchurl flag"));
        };
        Ok(flag)
    }

    pub(super) fn fetch_default(
        &mut self,
        field: DefaultField,
        arg: Id,
        depth: usize,
    ) -> Result<Head<'a>> {
        let Head::Set(args) = self.force(arg, depth)? else {
            return Err(Error::Type("fetchurl arguments"));
        };
        if matches!(field, DefaultField::Mode) {
            let recursive = self.fetch_flag(&args, "unpack", depth)?
                || self.fetch_flag(&args, "executable", depth)?;
            return Ok(Head::String(
                if recursive { "recursive" } else { "flat" }.into(),
            ));
        }
        // Nix 2.36 chooses the first nonempty shorthand in this order.
        // The fallback sha256 need not be forced to report its algorithm.
        let algorithm = matches!(field, DefaultField::Algorithm);
        for key in ["hash", "sha512", "sha1", "md5"] {
            if let Some(id) = self.lookup(&args, key)? {
                let value = self.force(id, depth)?;
                if !matches!(&value, Head::String(super::Plain { text: s, .. }) | Head::ContextString(s,_) if s.is_empty())
                {
                    return Ok(if algorithm {
                        Head::String(if key == "hash" { "" } else { key }.into())
                    } else {
                        value
                    });
                }
            }
        }
        if algorithm {
            Ok(Head::String("sha256".into()))
        } else if let Some(id) = self.lookup(&args, "sha256")? {
            self.force(id, depth)
        } else {
            Ok(Head::String("".into()))
        }
    }
}
