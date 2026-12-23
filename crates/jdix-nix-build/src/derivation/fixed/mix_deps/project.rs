//! The dependencies that a `mix.exs` declares, and the ones that a `mix.lock`
//! pins.

use super::elixir::{Budget, ITEM, Source, Term};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

/// What an error calls the lockfile, which has the same syntax.
pub(super) const MIX_EXS: &str = "mix.exs";
pub(super) const MIX_LOCK: &str = "mix.lock";

/// Options of a dependency that do not change what is fetched.
const IGNORED: &[&str] = &[
    "app",
    "compile",
    "depth",
    "runtime",
    "system_env",
    "warn_if_outdated",
];

/// Options that `mix.lock` repeats for a Git repository.
const GIT_OPTIONS: &[&str] = &["branch", "ref", "tag", "sparse", "subdir"];

/// Characters in an atom of Elixir, such as the name of an application.
const MAX_ATOM: usize = 255;
/// Environments or targets that one option lists.
const MAX_NAMES: usize = 1000;
/// Dependencies of one package in `mix.lock`.
const MAX_DEPS: usize = 1000;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct GitSource {
    pub(super) url: String,
    /// Those of [`GIT_OPTIONS`].
    pub(super) options: BTreeMap<String, String>,
}

/// Many declarations share one of these.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum From {
    /// A package of hex.pm.
    Hex(Rc<str>),
    Git(Rc<GitSource>),
    /// Relative to the project.
    Path(Rc<str>),
}

impl From {
    /// The bytes of its texts.
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Hex(text) | Self::Path(text) => text.len(),
            Self::Git(source) => {
                source.url.len() + source.options.values().map(String::len).sum::<usize>()
            }
        }
    }
}

/// Those that an option lists, or all without the option. Dependencies without
/// an option of their own share their parent's.
pub(super) type Names = Option<Rc<BTreeSet<Rc<str>>>>;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Dep {
    /// Also the name of its directory.
    pub(super) app: Rc<str>,
    pub(super) from: From,
    /// The environments that need it.
    pub(super) only: Names,
    /// The targets that need it. Nothing if the file computes them.
    pub(super) targets: Option<Names>,
    /// Its parent works without it.
    pub(super) optional: bool,
    /// It counts instead of what others declare.
    pub(super) overrides: bool,
    /// The environment for its own dependencies.
    pub(super) env: Rc<str>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Project {
    pub(super) deps: Vec<Dep>,
    /// The directory with the projects of an umbrella.
    pub(super) apps_path: Option<String>,
    /// Some of their directories, instead of all.
    pub(super) apps: Option<BTreeSet<String>>,
    /// Whether it is about another lockfile than `mix.lock`.
    pub(super) other_lockfile: bool,
}

impl Project {
    /// Errors complete a sentence that starts with the name of the file.
    pub(super) fn parse(text: &str, budget: &Budget) -> Result<Self, String> {
        let source = Source::new(text, budget)?;
        if source.mentions("deps.get") {
            return Err("has an alias of deps.get".into());
        }
        let project = source.keywords("project")?;
        let apps_path = match project.get("apps_path")? {
            None => None,
            Some(Term::Str(path)) => Some(path.to_owned()),
            Some(_) => return Err("computes apps_path".into()),
        };
        let apps = match project.get("apps")? {
            None => None,
            Some(apps) if apps.atom() == Some("nil") => None,
            Some(apps) => {
                let apps = apps.list().and_then(|apps| {
                    let names = apps.iter().map(|app| app.atom().map(String::from));
                    names.collect::<Option<_>>()
                });
                Some(apps.ok_or("computes apps")?)
            }
        };
        let deps = project.list("deps")?;
        let deps = deps.iter().map(|dep| Dep::parse(dep, budget));
        Ok(Self {
            deps: deps.collect::<Result<_, _>>()?,
            apps_path,
            apps,
            other_lockfile: project
                .get("lockfile")?
                .is_some_and(|name| name.str() != Some(MIX_LOCK)),
        })
    }
}

/// A name that is one component of a path.
fn app_name<'a>(term: &Term<'a>) -> Result<&'a str, String> {
    let name = term.atom().ok_or("computes the name of a dependency")?;
    let valid = name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    if !valid || matches!(name, "nil" | "true" | "false") {
        return Err(format!("has a dependency named {name:?}"));
    }
    if name.len() > MAX_ATOM {
        return Err("has a dependency with a too long name".into());
    }
    Ok(name)
}

fn package_name<'a>(term: &Term<'a>) -> Option<&'a str> {
    let name = term.atom().or(term.str())?;
    let valid = name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    valid.then_some(name)
}

impl Dep {
    /// `{:app, "1.0"}`, `{:app, options}` or `{:app, "1.0", options}`.
    fn parse(term: &Term<'_>, budget: &Budget) -> Result<Self, String> {
        let Term::Tuple(parts) = term else {
            return Err("computes a dependency".into());
        };
        let none = Vec::new();
        let (app, options) = match &parts[..] {
            [app, Term::Str(_) | Term::Text] => (app_name(app)?, none),
            [app, options] | [app, _, options] => {
                let app = app_name(app)?;
                let options = options
                    .keywords()
                    .ok_or_else(|| format!("computes the options of {app}"))?;
                (app, options)
            }
            _ => return Err("computes a dependency".into()),
        };
        Self::new(app, &options, budget)
    }

    fn new(app: &str, options: &[(&str, &Term<'_>)], budget: &Budget) -> Result<Self, String> {
        // A function's list is one source text, but it can be read many times.
        let size = |term: &Term<'_>| match term {
            Term::Atom(text) | Term::Str(text) => text.len(),
            Term::List(names) => {
                let text = |name: &Term<'_>| ITEM + name.atom().map_or(0, str::len);
                names.iter().map(text).sum()
            }
            _ => 0,
        };
        let texts: usize = options.iter().map(|(_, value)| size(value)).sum();
        budget.spend(2 * ITEM + app.len() + texts)?;

        let computed = |key: &str| format!("computes {key} of {app}");
        let get = |key: &str| {
            let mut options = options.iter();
            options
                .find(|(name, _)| *name == key)
                .map(|(_, term)| *term)
        };
        let text = |key: &str| match get(key) {
            None => Ok(None),
            Some(Term::Str(text)) => Ok(Some(*text)),
            Some(_) => Err(computed(key)),
        };
        let flag = |key: &str| match get(key).map(Term::atom) {
            None | Some(Some("false" | "nil")) => Ok(false),
            Some(Some("true")) => Ok(true),
            Some(_) => Err(computed(key)),
        };
        for (key, _) in options {
            let known = [
                "env",
                "git",
                "github",
                "hex",
                "in_umbrella",
                "manager",
                "only",
                "optional",
                "override",
                "path",
                "repo",
                "submodules",
                "targets",
            ];
            if ![IGNORED, GIT_OPTIONS, &known].concat().contains(key) {
                return Err(format!("has the unsupported option {key} for {app}"));
            }
        }
        let git = match text("github")? {
            Some(github) => Some(format!("https://github.com/{github}.git")),
            None => text("git")?.map(String::from),
        };
        let path = match text("path")? {
            None if flag("in_umbrella")? => Some(format!("../{app}")),
            path => path.map(String::from),
        };
        let app: Rc<str> = app.into();
        let from = if let Some(url) = git {
            if flag("submodules")? {
                return Err(format!("has submodules of {app}"));
            }
            let mut options = BTreeMap::new();
            for key in GIT_OPTIONS {
                if let Some(value) = text(key)? {
                    options.insert((*key).to_owned(), value.to_owned());
                }
            }
            From::Git(Rc::new(GitSource { url, options }))
        } else if let Some(path) = path {
            From::Path(path.into())
        } else {
            if get("repo").is_some_and(|repo| repo.str() != Some("hexpm")) {
                return Err(format!("has another repository than hex.pm for {app}"));
            }
            From::Hex(match get("hex") {
                None => app.clone(),
                Some(name) => package_name(name).ok_or_else(|| computed("hex"))?.into(),
            })
        };
        // A package's own metadata has its build tool.
        if !matches!(from, From::Hex(_))
            && get("manager").is_some_and(|manager| manager.atom() != Some("mix"))
        {
            return Err(format!("has another build tool than Mix for {app}"));
        }
        let names = |key: &str| -> Result<Option<Names>, String> {
            let Some(value) = get(key) else {
                return Ok(Some(None));
            };
            let one = std::slice::from_ref(value);
            let names = value.list().unwrap_or(one);
            if names.len() > MAX_NAMES {
                return Err(format!("has more than {MAX_NAMES} names in {key} of {app}"));
            }
            let names = names.iter().map(|name| match name.atom() {
                None | Some("nil" | "true" | "false") => None,
                Some(name) => Some(Rc::from(name)),
            });
            let names = names.collect::<Option<BTreeSet<Rc<str>>>>();
            let long = |name: &Rc<str>| name.chars().nth(MAX_ATOM).is_some();
            if names.iter().flatten().any(long) {
                return Err(format!("has a too long name in {key} of {app}"));
            }
            Ok(names.map(|names| Some(Rc::new(names))))
        };
        let env = match get("env") {
            None => "prod",
            Some(env) => env.atom().ok_or_else(|| computed("env"))?,
        };
        Ok(Self {
            from,
            only: names("only")?.ok_or_else(|| computed("only"))?,
            targets: names("targets")?,
            optional: flag("optional")?,
            overrides: flag("override")?,
            env: env.into(),
            app,
        })
    }
}

/// A package's entry in `mix.lock`.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct HexLock {
    pub(super) package: String,
    pub(super) version: String,
    pub(super) inner: [u8; 32],
    /// Older versions of Hex do not write it.
    pub(super) outer: Option<[u8; 32]>,
    /// Whether Mix loads its dependencies.
    pub(super) managed: bool,
    pub(super) deps: Vec<Dep>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Locked {
    Hex(HexLock),
    Git {
        source: GitSource,
        /// A commit.
        rev: String,
    },
    /// An entry that is only an error for a dependency that needs it.
    Unsupported(String),
}

/// The entries of a `mix.lock` by application.
pub(super) fn lock(text: &str, budget: &Budget) -> Result<BTreeMap<String, Locked>, String> {
    let source = Source::new(text, budget)?;
    let Term::Map(entries) = source.term()? else {
        return Err("is not a map".into());
    };
    let mut lock = BTreeMap::new();
    for (app, entry) in entries {
        let app = Term::Atom(app.atom().or(app.str()).unwrap_or_default());
        let app = app_name(&app)?;
        let entry = locked(app, &entry, budget).unwrap_or_else(Locked::Unsupported);
        // Then the entry may have failed only because of that.
        budget.spend(0)?;
        if lock.insert(app.to_owned(), entry).is_some() {
            return Err(format!("has {app} twice"));
        }
    }
    Ok(lock)
}

fn locked(app: &str, entry: &Term<'_>, budget: &Budget) -> Result<Locked, String> {
    let Term::Tuple(fields) = entry else {
        return Err(format!("has an unknown entry for {app}"));
    };
    let unknown = |what: &str| format!("has an unknown {what} for {app}");
    let digest = |term: &Term<'_>| {
        let mut digest = [0; 32];
        let text = term.str().filter(|text| text.len() == 64)?;
        let lower = !text.bytes().any(|b| b.is_ascii_uppercase());
        (lower && hex::decode_to_slice(text, &mut digest).is_ok()).then_some(digest)
    };
    match &fields[..] {
        [
            Term::Atom(scm),
            package,
            Term::Str(version),
            inner,
            Term::List(managers),
            Term::List(deps),
            Term::Str(repo),
            outer @ ..,
        ] if *scm == "hex" => {
            if *repo != "hexpm" {
                return Err(format!("has another repository than hex.pm for {app}"));
            }
            let valid = version.starts_with(|c: char| c.is_ascii_digit())
                && version
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b));
            if !valid {
                return Err(unknown("version"));
            }
            if deps.len() > MAX_DEPS {
                return Err(format!("has more than {MAX_DEPS} dependencies of {app}"));
            }
            let outer = match outer {
                [] => None,
                [outer, ..] => Some(digest(outer).ok_or_else(|| unknown("checksum"))?),
            };
            let mix = |tool: &Term<'_>| matches!(tool.atom(), Some("mix" | "rebar" | "rebar3"));
            let deps = deps.iter().map(|dep| Dep::parse(dep, budget));
            Ok(Locked::Hex(HexLock {
                package: package_name(package)
                    .ok_or_else(|| unknown("package"))?
                    .to_owned(),
                version: (*version).to_owned(),
                inner: digest(inner).ok_or_else(|| unknown("checksum"))?,
                outer,
                managed: managers.iter().any(mix),
                deps: deps.collect::<Result<_, _>>()?,
            }))
        }
        [Term::Atom(scm), Term::Str(url), Term::Str(rev), options] if *scm == "git" => {
            if rev.len() != 40 || !rev.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
                return Err(unknown("commit"));
            }
            let mut known = BTreeMap::new();
            for (key, value) in options.keywords().ok_or_else(|| unknown("option"))? {
                if GIT_OPTIONS.contains(&key) {
                    let value = value.str().ok_or_else(|| unknown("option"))?;
                    known.insert(key.to_owned(), value.to_owned());
                } else if key != "depth" {
                    return Err(format!("has the unsupported option {key} for {app}"));
                }
            }
            Ok(Locked::Git {
                source: GitSource {
                    url: (*url).to_owned(),
                    options: known,
                },
                rev: (*rev).to_owned(),
            })
        }
        _ => Err(unknown("entry")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn budget() -> Budget {
        Budget::new(1 << 30, "is too large")
    }

    fn lock(text: &str) -> Result<BTreeMap<String, Locked>, String> {
        super::lock(text, &budget())
    }

    fn hex(app: &str) -> Dep {
        Dep {
            app: app.into(),
            from: From::Hex(app.into()),
            only: None,
            targets: Some(None),
            optional: false,
            overrides: false,
            env: "prod".into(),
        }
    }

    fn deps(list: &str) -> Result<Vec<Dep>, String> {
        let text = format!("def project do [deps: deps()] end defp deps do {list} end");
        Project::parse(&text, &budget()).map(|project| project.deps)
    }

    #[test]
    fn dependencies_of_every_kind() {
        let git = |url: &str, options: &[(&str, &str)]| {
            let pairs = options.iter().map(|(k, v)| ((*k).into(), (*v).into()));
            From::Git(Rc::new(GitSource {
                url: url.into(),
                options: pairs.collect(),
            }))
        };
        let only = |names: &[&str]| Some(Rc::new(names.iter().map(|&name| name.into()).collect()));
        let with = |app: &str, from: From| Dep { from, ..hex(app) };
        for (text, expected) in [
            (r#"{:a, "~> 1.0"}"#, hex("a")),
            (r#"{:a, "~> #{v}"}"#, hex("a")),
            (r#"{:a, @v, runtime: Mix.env() == :dev}"#, hex("a")),
            (r#"a: ">= 0.0.0""#, hex("a")),
            (
                r#"{:a, ">= 0.0.0", hex: :b}"#,
                with("a", From::Hex("b".into())),
            ),
            (
                r#"{:a, "1.0", only: [:dev, :test], optional: true, env: :dev, override: true}"#,
                Dep {
                    only: only(&["dev", "test"]),
                    optional: true,
                    overrides: true,
                    env: "dev".into(),
                    ..hex("a")
                },
            ),
            (
                r#"{:a, "1.0", only: :dev}"#,
                Dep {
                    only: only(&["dev"]),
                    ..hex("a")
                },
            ),
            (
                r#"{:a, "1.0", targets: [:rpi]}"#,
                Dep {
                    targets: Some(only(&["rpi"])),
                    ..hex("a")
                },
            ),
            (
                r#"{:a, "1.0", targets: @targets}"#,
                Dep {
                    targets: None,
                    ..hex("a")
                },
            ),
            (
                r#"{:a, github: "o/r", tag: "v1", sparse: "x", compile: false, depth: 1}"#,
                with(
                    "a",
                    git(
                        "https://github.com/o/r.git",
                        &[("tag", "v1"), ("sparse", "x")],
                    ),
                ),
            ),
            (
                r#"{:a, "1.0", git: "https://example.invalid/r"}"#,
                with("a", git("https://example.invalid/r", &[])),
            ),
            (
                r#"{:a, path: "../a"}"#,
                with("a", From::Path("../a".into())),
            ),
            (
                r#"{:a, in_umbrella: true}"#,
                with("a", From::Path("../a".into())),
            ),
        ] {
            assert_eq!(deps(&format!("[{text}]")), Ok(vec![expected]), "{text}");
        }
    }

    #[test]
    fn dependencies_that_need_elixir_are_refused() {
        for (text, reason) in [
            ("[dep()]", "computes a dependency"),
            ("[{:a, @v}]", "computes the options of a"),
            ("[{:a, \"1\", only: envs()}]", "computes only of a"),
            ("[{:a, \"1\", only: nil}]", "computes only of a"),
            ("[{:a, git: @url}]", "computes git of a"),
            ("[{:\"../a\", \"1\"}]", "has a dependency named \"../a\""),
            (
                "[{:a, \"1\", organization: \"acme\"}]",
                "has the unsupported option organization for a",
            ),
            (
                "[{:a, \"1\", repo: \"acme\"}]",
                "has another repository than hex.pm for a",
            ),
            (
                "[{:a, git: \"x\", submodules: true}]",
                "has submodules of a",
            ),
            (
                "[{:a, git: \"x\", manager: :rebar3}]",
                "has another build tool than Mix for a",
            ),
            ("if x do [] else [] end", "computes deps"),
        ] {
            assert_eq!(deps(text), Err(reason.into()), "{text}");
        }
    }

    #[test]
    fn long_lists_are_refused() {
        for key in ["only", "targets"] {
            let names = |count: usize| {
                let names = "e ".repeat(count);
                deps(&format!("[{{:a, \"1\", {key}: ~w({names})a}}]"))
            };
            assert!(names(MAX_NAMES).is_ok());
            let reason = format!("has more than 1000 names in {key} of a");
            assert_eq!(names(MAX_NAMES + 1), Err(reason));
        }
        let sum = "ab".repeat(32);
        let entry = |count: usize| {
            let deps = "{:b, \"1\"},".repeat(count);
            let text = format!(
                "%{{\"a\": {{:hex, :a, \"1.0.0\", \"{sum}\", [:mix], [{deps}], \"hexpm\", \"{sum}\"}}}}"
            );
            lock(&text).unwrap().remove("a").unwrap()
        };
        assert!(matches!(entry(MAX_DEPS), Locked::Hex(_)));
        let reason = "has more than 1000 dependencies of a".into();
        assert_eq!(entry(MAX_DEPS + 1), Locked::Unsupported(reason));
    }

    #[test]
    fn long_names_are_refused() {
        for (count, valid) in [(MAX_ATOM, true), (MAX_ATOM + 1, false)] {
            let name = "a".repeat(count);
            assert_eq!(deps(&format!("[{{:{name}, \"1\"}}]")).is_ok(), valid);
            // Characters, not bytes.
            let name = "\u{e9}".repeat(count);
            let only = deps(&format!("[{{:a, \"1\", only: :{name}}}]"));
            assert_eq!(only.is_ok(), valid);
        }
    }

    /// Each call of a function copies the texts of its dependencies.
    #[test]
    fn repeated_texts_count() {
        let parse = |calls: usize| {
            let budget = Budget::new(100_000, "is too large");
            let (calls, url) = (vec!["d()"; calls].join(" ++ "), "u".repeat(10_000));
            let text =
                format!("def project, do: [deps: {calls}] defp d, do: [{{:a, git: \"{url}\"}}]");
            Project::parse(&text, &budget).map(|project| project.deps.len())
        };
        assert_eq!(parse(5), Ok(5));
        assert_eq!(parse(10), Err("is too large".into()));
    }

    /// Too little is left for an entry, which then is not just unsupported.
    #[test]
    fn a_large_lockfile_is_refused_as_a_whole() {
        let sum = "ab".repeat(32);
        let text = format!(
            "%{{\"a\": {{:hex, :a, \"1.0.0\", \"{sum}\", [:mix], [{{:b, \"1\"}}], \"hexpm\", \"{sum}\"}}}}"
        );
        let mut refused = 0;
        for limit in 0.. {
            let budget = Budget::new(limit * ITEM, "is too large");
            match super::lock(&text, &budget) {
                Ok(lock) => {
                    assert!(matches!(lock["a"], Locked::Hex(_)));
                    break;
                }
                Err(reason) => assert_eq!(reason, "is too large"),
            }
            assert!(budget.exceeded());
            refused += 1;
        }
        assert!(refused > 20);
    }

    #[test]
    fn umbrellas_and_other_settings() {
        let parse = |fields: &str| {
            let text = format!("def project, do: [{fields}]");
            Project::parse(&text, &budget())
        };
        assert_eq!(parse("app: :a"), Ok(Project::default()));
        assert_eq!(parse("lockfile: \"mix.lock\""), Ok(Project::default()));
        let umbrella = parse("apps_path: \"apps\", apps: [:a], lockfile: \"x\"").unwrap();
        assert_eq!(umbrella.apps_path.as_deref(), Some("apps"));
        assert_eq!(umbrella.apps, Some(["a".to_owned()].into()));
        assert!(umbrella.other_lockfile);
        assert_eq!(parse("apps_path: x"), Err("computes apps_path".into()));
        assert_eq!(
            parse("aliases: [\"deps.get\": [\"x\"]]"),
            Err("has an alias of deps.get".into())
        );
    }

    #[test]
    fn lockfiles() {
        let sum = "ab".repeat(32);
        let rev = "0123456789".repeat(4);
        let text = format!(
            r#"%{{
              "a": {{:hex, :a, "1.0.0-rc.1", "{sum}", [:mix], [{{:b, "~> 1.0", [hex: :c, repo: "hexpm", optional: true]}}], "hexpm", "{sum}"}},
              "b": {{:hex, :c, "1.0.0", "{sum}", [:make], [], "hexpm"}},
              "g": {{:git, "https://example.invalid/g", "{rev}", [tag: "v1", depth: 1]}},
              "o": {{:hex, :o, "1.0.0", "{sum}", [:mix], [], "acme", "{sum}"}},
              "p": {{:git, "https://example.invalid/g", "main", []}},
              "q": {{:hex, :q, "../1", "{sum}", [:mix], [], "hexpm", "{sum}"}},
            }}"#
        );
        let lock = lock(&text).unwrap();
        let Locked::Hex(a) = &lock["a"] else { panic!() };
        assert_eq!(a.version, "1.0.0-rc.1");
        assert_eq!((a.inner, a.outer), ([0xab; 32], Some([0xab; 32])));
        assert!(a.managed && a.deps[0].optional);
        assert_eq!(a.deps[0].from, From::Hex("c".into()));
        let Locked::Hex(b) = &lock["b"] else { panic!() };
        assert_eq!((b.package.as_str(), b.outer, b.managed), ("c", None, false));
        let options = [("tag".to_owned(), "v1".to_owned())].into();
        let source = GitSource {
            url: "https://example.invalid/g".into(),
            options,
        };
        assert_eq!(lock["g"], Locked::Git { source, rev });
        for (app, reason) in [
            ("o", "has another repository than hex.pm for o"),
            ("p", "has an unknown commit for p"),
            ("q", "has an unknown version for q"),
        ] {
            assert_eq!(lock[app], Locked::Unsupported(reason.into()));
        }
        for text in [
            "",
            "[]",
            "%{<<<<",
            "%{\"a\": {}, \"a\": {}}",
            "%{\"..\": {}}",
        ] {
            assert!(super::lock(text, &budget()).is_err(), "{text}");
        }
    }
}
