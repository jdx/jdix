//! List the checks or packages a flake has for the session's system, without
//! building any of them.
use crate::flakeref::FlakeRef;
use crate::source::Flake;
use crate::{Result, Session};
use jdix_nix_build::{BuildError, FetchedSources};
use jdix_nix_eval::Printed;
use jdix_nix_eval::verified::{Attribute, AttributeRequest};

/// A kind of flake output that has one set of derivations per system.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Category {
    /// `checks.<system>`.
    Checks,
    /// `packages.<system>`, not `legacyPackages`.
    Packages,
}

impl Category {
    fn output(self) -> &'static str {
        match self {
            Self::Checks => "checks",
            Self::Packages => "packages",
        }
    }
}

/// Why nixpkgs refuses to evaluate a package here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Unavailable {
    /// `meta.broken`, and nixpkgs' configuration does not allow broken packages.
    Broken,
    /// `meta.unsupported`: `meta.platforms` or `meta.badPlatforms` rules out
    /// this system, and nixpkgs' configuration does not allow that.
    Unsupported,
}

/// One entry of a [Category].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Output {
    /// The attribute's name, as it is in the flake.
    pub name: String,
    /// The fragment that selects exactly this attribute, for
    /// [Package::attr](crate::batch::Package::attr).
    ///
    /// Fragments cannot express a name that is empty or contains `"` or `^`.
    /// Evaluating this one then fails: it never selects something else.
    pub attr: String,
    /// Set only for [Category::Packages]. A package that is unfree or
    /// insecure is not marked, though nixpkgs refuses it too: only the
    /// flake's author can decide to allow it.
    pub unavailable: Option<Unavailable>,
}

// Pairs rather than a set: a set with a name such as `outPath` prints
// differently.
const NAMES: &str = r#"outputs:
let
  systems = outputs.@OUTPUT@ or { };
  entries = if builtins.hasAttr @SYSTEM@ systems then systems.${@SYSTEM@} else { };
in map (name: [ name null ]) (builtins.attrNames entries)
"#;

// nixpkgs sets these fields itself, and reading them does not fail for a
// package that it refuses to evaluate. `tryEval` covers a package that throws
// before it has any `meta`: building that one reports the error.
const AVAILABILITY: &str = r#"outputs:
let
  systems = outputs.@OUTPUT@ or { };
  entries = if builtins.hasAttr @SYSTEM@ systems then systems.${@SYSTEM@} else { };
  reason = meta:
    if (meta.available or true) != false then null
    else if (meta.broken or false) == true then "broken"
    else if (meta.unsupported or false) == true then "unsupported"
    else null;
  get = package:
    let result = builtins.tryEval (reason (package.meta or { }));
    in if result.success then result.value else null;
  names = builtins.attrNames entries;
  name = i: builtins.elemAt names (i + @START@);
in builtins.genList (i: [ (name i) (get entries.${name i}) ]) (@COUNT@)
"#;

const ALL: &str = "builtins.length names";

impl Session {
    /// The entries of `category` for [Session::system], in name order. None
    /// if the flake does not have that output for this system.
    ///
    /// This opens the flake as [Session::open_available] does and evaluates
    /// the names, and for packages the `meta` fields behind
    /// [Output::unavailable]. An entry that does not evaluate is listed.
    pub fn outputs(&self, flake: &FlakeRef, category: Category) -> Result<Vec<Output>> {
        let (flake, inputs) = self.open_available(flake)?;
        let listed = match category {
            Category::Checks => self.list(&flake, &inputs, category, NAMES),
            Category::Packages => self
                .list(&flake, &inputs, category, &availability(0, ALL))
                .or_else(|_| {
                    let mut entries = self.list(&flake, &inputs, category, NAMES)?;
                    self.classify(&flake, &inputs, category, 0, &mut entries);
                    Ok(entries)
                }),
        };
        let entries = listed.map_err(|err| self.flake_error(&flake, err))?;
        self.warn_skipped(&flake, &inputs);
        let prefix = format!(".{}.{}", category.output(), self.system());
        Ok(entries
            .into_iter()
            .map(|(name, unavailable)| Output {
                attr: fragment(&prefix, &name),
                name,
                unavailable,
            })
            .collect())
    }

    /// Find out which of `entries` are unavailable after that failed for all of
    /// them at once. `tryEval` catches only `throw` and `assert`, so any other
    /// error in one package's `meta` fails the evaluation. Halve the packages to
    /// keep such an error to its own package. `start` is the index of the first.
    fn classify(
        &self,
        flake: &Flake,
        inputs: &FetchedSources,
        category: Category,
        start: usize,
        entries: &mut [(String, Option<Unavailable>)],
    ) {
        if entries.len() < 2 {
            return;
        }
        let (left, right) = entries.split_at_mut(entries.len() / 2);
        let middle = start + left.len();
        for (start, half) in [(start, left), (middle, right)] {
            let lister = availability(start, &half.len().to_string());
            match self.list(flake, inputs, category, &lister) {
                Ok(listed) => half.clone_from_slice(&listed),
                Err(_) => self.classify(flake, inputs, category, start, half),
            }
        }
    }

    fn list(
        &self,
        flake: &Flake,
        inputs: &FetchedSources,
        category: Category,
        lister: &str,
    ) -> std::result::Result<Vec<(String, Option<Unavailable>)>, BuildError> {
        let system = self.system();
        let lister = lister
            .replace("@OUTPUT@", category.output())
            .replace("@SYSTEM@", &quoted(&system));
        let mut request = AttributeRequest::new(Attribute::Outputs);
        request.apply = Some(&lister);
        request.environment = self.environment.as_ref();
        let fetches = self.fetches();
        let evaluated =
            flake
                .snapshot
                .evaluate_attribute(inputs, &system, request, Some(&fetches))?;
        Ok(entries(evaluated.value))
    }
}

/// The lister for `count` packages from the index `start`.
fn availability(start: usize, count: &str) -> String {
    AVAILABILITY
        .replace("@START@", &start.to_string())
        .replace("@COUNT@", count)
}

/// The fragment for `name` below `prefix`. Quotes cannot be escaped in one, so
/// `a"."b` would select `b` in `a`. An open quote is never a valid path.
fn fragment(prefix: &str, name: &str) -> String {
    if name.contains('"') {
        format!("{prefix}.\"")
    } else {
        format!("{prefix}.\"{name}\"")
    }
}

/// `text` as a Nix string literal.
fn quoted(text: &str) -> String {
    let escaped = text
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('$', "\\$");
    format!("\"{escaped}\"")
}

/// The pairs that a lister returns.
fn entries(value: Printed) -> Vec<(String, Option<Unavailable>)> {
    let Printed::List(pairs) = value else {
        unreachable!("a lister returns a list");
    };
    pairs
        .into_iter()
        .map(|pair| {
            let Printed::List(pair) = pair else {
                unreachable!("a lister returns pairs");
            };
            let mut pair = pair.into_iter();
            let (Some(Printed::String(name)), reason) = (pair.next(), pair.next()) else {
                unreachable!("each pair starts with a name");
            };
            let unavailable = match reason {
                Some(Printed::String(reason)) if reason == "broken" => Some(Unavailable::Broken),
                Some(Printed::String(_)) => Some(Unavailable::Unsupported),
                _ => None,
            };
            (name, unavailable)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_system_is_a_literal() {
        assert_eq!(quoted("x86_64-linux"), "\"x86_64-linux\"");
        assert_eq!(quoted("${\"\\"), "\"\\${\\\"\\\\\"");
    }
}
