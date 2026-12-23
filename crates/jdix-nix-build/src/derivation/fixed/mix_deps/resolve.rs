//! Which dependencies `mix deps.get --only <env>` fetches with a complete
//! `mix.lock`.

use super::elixir::{Budget, ITEM};
use super::project::{Dep, From, HexLock, Locked, MIX_LOCK, Names, Project};
use super::{Context, MIX_EXS};
use crate::BuildError;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

/// Dependencies of dependencies.
const MAX_DEPTH: usize = 256;
/// Directories of projects within the source.
const MAX_PATH_DEPS: usize = 10_000;
/// What following all declarations of dependencies costs: about the bytes that it
/// copies and compares.
const MAX_WORK: usize = 256 << 20;

/// Where the projects of dependencies come from.
pub(super) trait Projects {
    /// The project in a directory of the source.
    fn local(&mut self, directory: &str) -> Result<Project, BuildError>;
    /// The names of the directories in one that have a project.
    fn directories(&mut self, directory: &str) -> Result<Vec<String>, BuildError>;
    /// Check out a dependency. Nothing if it has no project.
    fn checkout(&mut self, app: &str, locked: &Locked) -> Result<Option<Project>, BuildError>;
}

/// Find the packages to download, by application, and check out every Git
/// dependency. `env` is the value of `--only`, if any.
pub(super) fn resolve<'l>(
    context: &Context<'_>,
    lock: &'l BTreeMap<String, Locked>,
    env: Option<&str>,
    projects: &mut dyn Projects,
) -> Result<BTreeMap<&'l str, &'l HexLock>, BuildError> {
    let root = Rc::new(projects.local("")?);
    if root.other_lockfile {
        return Err(context.unsupported("mix.exs has another lockfile"));
    }
    let mut resolver = Resolver {
        context,
        lock,
        env,
        projects,
        known: BTreeMap::new(),
        discarded: BTreeMap::new(),
        paths: 0,
        local: BTreeMap::from([(String::new(), root.clone())]),
        work: work(),
        packages: BTreeMap::new(),
    };
    let mut deps = Vec::new();
    if let Some(apps_path) = &root.apps_path {
        let apps_path = resolver.join("", apps_path)?;
        for directory in resolver.projects.directories(&apps_path)? {
            if root
                .apps
                .as_ref()
                .is_none_or(|apps| apps.contains(&directory))
            {
                if deps.len() >= MAX_PATH_DEPS {
                    return Err(resolver.too_many_projects());
                }
                deps.push(Node {
                    from: From::Path(format!("{apps_path}/{directory}").into()),
                    app: directory.into(),
                    only: None,
                    targets: Some(None),
                    skipped: false,
                    optional: false,
                    discarded: false,
                    overrides: false,
                    umbrella: true,
                    env: "".into(),
                });
            }
        }
    }
    deps.extend(resolver.nodes(&root.deps, "", None)?);
    resolver.level(deps, &mut BTreeSet::new(), 0)?;
    Ok(resolver.packages)
}

/// A dependency whose path is relative to the source.
#[derive(Clone)]
struct Node {
    app: Rc<str>,
    from: From,
    /// These are its parent's if it has none itself.
    only: Names,
    targets: Option<Names>,
    /// `only` excludes it.
    skipped: bool,
    optional: bool,
    /// It only counts if something else requires it.
    discarded: bool,
    /// Even for the dependencies that require it.
    overrides: bool,
    /// Mix treats a project of the umbrella like the root.
    umbrella: bool,
    env: Rc<str>,
}

/// The sources of an optional dependency that nothing has required so far.
struct Discarded {
    first: From,
    /// Not all are the same.
    several: bool,
}

fn work() -> Budget {
    Budget::new(MAX_WORK, "has too many declarations of dependencies")
}

fn two_sources(app: &str) -> String {
    format!("has two sources of the dependency {app}")
}

struct Resolver<'a, 'l> {
    context: &'a Context<'a>,
    lock: &'l BTreeMap<String, Locked>,
    env: Option<&'a str>,
    projects: &'a mut dyn Projects,
    /// The dependencies so far.
    known: BTreeMap<Rc<str>, Node>,
    discarded: BTreeMap<Rc<str>, Discarded>,
    paths: usize,
    /// The projects in the source by directory. Any number of dependencies can be
    /// in the same one.
    local: BTreeMap<String, Rc<Project>>,
    work: Budget,
    packages: BTreeMap<&'l str, &'l HexLock>,
}

impl<'l> Resolver<'_, 'l> {
    fn too_many_projects(&self) -> BuildError {
        let reason = format!("has more than {MAX_PATH_DEPS} projects");
        self.context.unsupported(&reason)
    }

    /// Count something before it is done.
    fn spend(&self, size: usize) -> Result<(), BuildError> {
        let spent = self.work.spend(size);
        spent.map_err(|reason| self.context.unsupported(&reason))
    }

    /// The project in a directory of the source, which is only read once.
    fn project(&mut self, directory: &str) -> Result<Rc<Project>, BuildError> {
        if let Some(project) = self.local.get(directory) {
            return Ok(project.clone());
        }
        // Each of its parents is looked up from the root.
        self.spend(directory.split('/').count() * directory.len())?;
        let project = Rc::new(self.projects.local(directory)?);
        self.local.insert(directory.to_owned(), project.clone());
        Ok(project)
    }

    /// `path` from the directory `base`, both relative to the source.
    fn join(&self, base: &str, path: &str) -> Result<String, BuildError> {
        let mut parts: Vec<&str> = base.split('/').filter(|part| !part.is_empty()).collect();
        let inside = !path.starts_with(['/', '~'])
            && path.split('/').all(|part| match part {
                "" | "." => true,
                ".." => parts.pop().is_some(),
                part => {
                    parts.push(part);
                    true
                }
            });
        if !inside {
            let reason = format!("{MIX_EXS} has the path {path:?} outside of src");
            return Err(self.context.unsupported(&reason));
        }
        Ok(parts.join("/"))
    }

    /// The dependencies that the project in `directory` declares. Those of the
    /// root and of an umbrella's projects have no `parent`. Others only count if
    /// they are for its environment.
    fn nodes(
        &self,
        deps: &[Dep],
        directory: &str,
        parent: Option<(&Node, &str)>,
    ) -> Result<Vec<Node>, BuildError> {
        let mut nodes = Vec::new();
        for dep in deps {
            self.spend(2 * ITEM + directory.len() + dep.from.len())?;
            let excluded = |env: &str| dep.only.as_ref().is_some_and(|only| !only.contains(env));
            if parent.is_some_and(|(_, env)| excluded(env)) {
                continue;
            }
            nodes.push(Node {
                app: dep.app.clone(),
                from: match &dep.from {
                    From::Path(path) => From::Path(self.join(directory, path)?.into()),
                    from => from.clone(),
                },
                only: match (&dep.only, parent) {
                    (None, Some((parent, _))) => parent.only.clone(),
                    (only, _) => only.clone(),
                },
                targets: match (&dep.targets, parent) {
                    (Some(None), Some((parent, _))) => parent.targets.clone(),
                    (targets, _) => targets.clone(),
                },
                skipped: self.env.is_some_and(excluded),
                optional: dep.optional,
                discarded: dep.optional && parent.is_some(),
                overrides: dep.overrides,
                umbrella: false,
                env: dep.env.clone(),
            });
        }
        Ok(nodes)
    }

    /// Visit `nodes`, which have the same parent, and then what they depend on, in
    /// the order of Mix. `upper` has the names of their ancestors, and of the
    /// siblings of those, and is the same again after a success.
    fn level(
        &mut self,
        nodes: Vec<Node>,
        upper: &mut BTreeSet<Rc<str>>,
        depth: usize,
    ) -> Result<(), BuildError> {
        if depth > MAX_DEPTH {
            return Err(self
                .context
                .unsupported("dependencies are nested too deeply"));
        }
        let mut names = Vec::new();
        let mut visited = Vec::new();
        for node in nodes {
            if node.discarded && self.known.get(&node.app).is_none_or(|known| known.skipped) {
                match self.discarded.entry(node.app) {
                    Entry::Vacant(entry) => {
                        entry.insert(Discarded {
                            first: node.from,
                            several: false,
                        });
                    }
                    Entry::Occupied(mut entry) => {
                        let others = entry.get_mut();
                        others.several |= others.first != node.from;
                    }
                }
                continue;
            }
            names.push(node.app.clone());
            if let Some(known) = self.known.get(&node.app) {
                let merged = self.converge(known, &node, upper.contains(&node.app))?;
                let visit = known.skipped && !merged.skipped;
                self.known.insert(node.app.clone(), merged.clone());
                if visit {
                    visited.push(merged);
                }
                continue;
            }
            self.known.insert(node.app.clone(), node.clone());
            if !node.skipped {
                visited.push(node);
            }
        }
        for node in &visited {
            let others = self.discarded.remove(&node.app);
            if others.is_some_and(|others| others.several || others.first != node.from) {
                return Err(self.context.unsupported(&two_sources(&node.app)));
            }
        }
        // Only these are removed again.
        names.retain(|name| upper.insert(name.clone()));
        for node in visited.iter().rev() {
            let children = self.children(node)?;
            if !children.is_empty() {
                self.level(children, upper, depth + 1)?;
            }
        }
        for name in &names {
            upper.remove(name);
        }
        Ok(())
    }

    /// What two declarations of a dependency amount to. Mix says that they have
    /// diverged if they have different sources, or if the first is `in_upper`, so
    /// that it decides, and is for fewer environments or targets than the second.
    fn converge(&self, known: &Node, node: &Node, in_upper: bool) -> Result<Node, BuildError> {
        if in_upper && known.overrides {
            return Ok(known.clone());
        }
        let app = &node.app;
        for (one, two) in [
            (Some(&known.only), Some(&node.only)),
            (known.targets.as_ref(), node.targets.as_ref()),
        ] {
            if let (Some(Some(one)), Some(Some(two))) = (one, two)
                && !Rc::ptr_eq(one, two)
            {
                self.spend((one.len() + two.len()) * ITEM)?;
            }
        }
        if known.from != node.from && !(known.skipped && node.skipped) {
            return Err(self.context.unsupported(&two_sources(app)));
        }
        if node.optional {
            return Ok(known.clone());
        }
        if in_upper {
            let covers = |known: &Names, node: &Names| {
                known.as_ref().is_none_or(|known| {
                    let covers = |node: &Rc<_>| Rc::ptr_eq(known, node) || node.is_subset(known);
                    node.as_ref().is_some_and(covers)
                })
            };
            let targets = match (&known.targets, &node.targets) {
                (Some(known), Some(node)) => covers(known, node),
                (known, _) => *known == Some(None),
            };
            for (option, covered) in [
                ("only", covers(&known.only, &node.only)),
                ("targets", targets),
            ] {
                if !covered {
                    let reason = format!(
                        "has {option} for {app}, but another dependency requires it for more"
                    );
                    return Err(self.context.unsupported(&reason));
                }
            }
            return Ok(known.clone());
        }
        // Mix takes the first that is not skipped.
        let mut merged = if known.skipped && !node.skipped {
            node
        } else {
            known
        }
        .clone();
        let union = |one: &Names, two: &Names| {
            let (one, two) = (one.as_ref()?, two.as_ref()?);
            Some(if Rc::ptr_eq(one, two) {
                one.clone()
            } else {
                Rc::new(&**one | &**two)
            })
        };
        merged.only = union(&known.only, &node.only);
        merged.targets = match (&known.targets, &node.targets) {
            (Some(known), Some(node)) => Some(union(known, node)),
            (Some(None), None) | (None, Some(None)) => Some(None),
            _ => None,
        };
        Ok(merged)
    }

    /// Fetch a dependency, or record it as a package to download, and return its
    /// own dependencies.
    fn children(&mut self, node: &Node) -> Result<Vec<Node>, BuildError> {
        let app = &node.app;
        let refused = |reason: String| self.context.unsupported(&reason);
        if let From::Path(directory) = &node.from {
            self.paths += 1;
            if self.paths > MAX_PATH_DEPS {
                return Err(self.too_many_projects());
            }
            let project = self.project(directory)?;
            if project.apps_path.is_some() {
                return Err(refused(format!("dependency {app} is an umbrella project")));
            }
            let parent = (!node.umbrella).then_some((node, &*node.env));
            return self.nodes(&project.deps, directory, parent);
        }
        let (name, locked) = self
            .lock
            .get_key_value(&**app)
            .ok_or_else(|| refused(format!("{MIX_LOCK} does not have {app}")))?;
        match (&node.from, locked) {
            (_, Locked::Unsupported(reason)) => Err(refused(format!("{MIX_LOCK} {reason}"))),
            (From::Hex(package), Locked::Hex(locked)) if **package == locked.package => {
                let children = self.nodes(&locked.deps, "", Some((node, "prod")))?;
                if children.iter().any(|child| !child.discarded) && !locked.managed {
                    return Err(refused(format!(
                        "{MIX_LOCK} has no known build tool for {app}"
                    )));
                }
                self.packages.insert(name, locked);
                Ok(children)
            }
            (From::Git(from), Locked::Git { source, .. }) if **from == *source => {
                let Some(project) = self.projects.checkout(app, locked)? else {
                    return Ok(Vec::new());
                };
                let path = |dep: &Dep| matches!(dep.from, From::Path(_));
                if project.apps_path.is_some() || project.deps.iter().any(path) {
                    return Err(refused(format!("dependency {app} has several projects")));
                }
                self.nodes(&project.deps, "", Some((node, &node.env)))
            }
            _ => Err(refused(format!(
                "{MIX_LOCK} has another source of {app} than {MIX_EXS}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::project::lock;
    use super::*;

    /// The text of each `mix.exs`, by directory or by application.
    struct Texts(BTreeMap<&'static str, &'static str>, Vec<String>);

    fn budget() -> Budget {
        Budget::new(1 << 30, "is too large")
    }

    fn parse(text: &str) -> Project {
        Project::parse(text, &budget()).unwrap()
    }

    impl Projects for Texts {
        fn local(&mut self, directory: &str) -> Result<Project, BuildError> {
            Ok(parse(self.0[directory]))
        }
        fn directories(&mut self, directory: &str) -> Result<Vec<String>, BuildError> {
            let prefix = format!("{directory}/");
            let names = self.0.keys().filter_map(|name| name.strip_prefix(&prefix));
            Ok(names.map(String::from).collect())
        }
        fn checkout(&mut self, app: &str, _: &Locked) -> Result<Option<Project>, BuildError> {
            self.1.push(app.to_owned());
            let text = self.0.get(app);
            Ok(text.map(|text| parse(text)))
        }
    }

    /// `name>child,child?` with optional ones.
    fn entries(packages: &[&str]) -> BTreeMap<String, Locked> {
        let sum = "00".repeat(32);
        let mut text = "%{".to_owned();
        for package in packages {
            let (name, children) = package.split_once('>').unwrap_or((package, ""));
            let children = children.split(',').filter(|child| !child.is_empty());
            let children = children.map(|child| {
                let optional = child.ends_with('?');
                let child = child.trim_end_matches('?');
                format!(
                    "{{:{child}, \"1\", [hex: :{child}, repo: \"hexpm\", optional: {optional}]}}"
                )
            });
            let children = children.collect::<Vec<_>>().join(",");
            text += &format!(
                "\"{name}\": {{:hex, :{name}, \"1.0.0\", \"{sum}\", [:mix], [{children}], \"hexpm\", \"{sum}\"}},"
            );
        }
        let rev = "0".repeat(40);
        text += &format!("\"git\": {{:git, \"https://example.invalid/g\", \"{rev}\", []}}}}");
        lock(&text, &budget()).unwrap()
    }

    fn fetched(
        texts: &[(&'static str, &'static str)],
        packages: &[&str],
        env: Option<&str>,
    ) -> Result<String, String> {
        let context = Context {
            drv: "test.drv",
            hook: "fetchMixDeps",
        };
        let mut projects = Texts(texts.iter().copied().collect(), Vec::new());
        let lock = entries(packages);
        let packages = resolve(&context, &lock, env, &mut projects);
        let packages = packages.map_err(|error| error.to_string())?;
        projects.1.extend(packages.into_keys().map(String::from));
        Ok(projects.1.join(" "))
    }

    #[test]
    fn follows_the_lockfile_for_one_environment() {
        let root = r#"def project, do: [deps: [
            {:a, "1"}, {:dev, "1", only: :dev}, {:o, "1", optional: true}]]"#;
        let packages = ["a>b,c?", "b>d", "c", "d>a", "dev>x", "x", "o", "unused"];
        for (env, expected) in [
            (Some("prod"), "a b d o"),
            (Some("dev"), "a b d dev o x"),
            (None, "a b d dev o x"),
        ] {
            assert_eq!(fetched(&[("", root)], &packages, env), Ok(expected.into()));
        }
    }

    #[test]
    fn an_umbrella_has_its_projects_and_their_paths() {
        let texts = [
            (
                "",
                "def project, do: [apps_path: \"apps\", deps: [{:r, \"1\"}]]",
            ),
            (
                "apps/one",
                "def project, do: [deps: [{:two, in_umbrella: true}, {:a, \"1\", only: :test}]]",
            ),
            (
                "apps/two",
                "def project, do: [deps: [{:a, \"1\"}, {:lib, path: \"../../lib\"}]]",
            ),
            (
                "lib",
                "def project, do: [deps: [{:b, \"1\"}, {:t, \"1\", only: :test}]]",
            ),
        ];
        let packages = ["a", "b", "r", "t"];
        // Skipping `a` for one project does not skip it for the other. A path
        // dependency's own test dependencies never count.
        for env in ["prod", "test"] {
            assert_eq!(fetched(&texts, &packages, Some(env)), Ok("a b r".into()));
        }
    }

    #[test]
    fn a_git_dependency_has_dependencies_too() {
        let root = "def project, do: [deps: [{:git, git: \"https://example.invalid/g\"}]]";
        let git = "def project, do: [deps: [{:a, \"1\"}, {:t, \"1\", only: :test}]]";
        assert_eq!(fetched(&[("", root)], &[], None), Ok("git".into()));
        assert_eq!(
            fetched(&[("", root), ("git", git)], &["a", "t"], None),
            Ok("git a".into())
        );
        let several = "def project, do: [deps: [{:a, path: \"a\"}]]";
        let error = fetched(&[("", root), ("git", several)], &["a"], None).unwrap_err();
        assert!(
            error.contains("dependency git has several projects"),
            "{error}"
        );
    }

    #[test]
    fn a_dependency_overrides_the_source_that_others_declare() {
        let git = "{:git, git: \"https://example.invalid/g\", override: true}";
        let root =
            |deps: &str| -> &'static str { format!("def project, do: [deps: [{deps}]]").leak() };
        for deps in [
            format!("{{:a, \"1\"}}, {git}"),
            format!("{git}, {{:a, \"1\"}}"),
        ] {
            let texts = [("", root(&deps))];
            // Directly, and below another package.
            for packages in [&["a>git"][..], &["a>b", "b>git"]] {
                let names: Vec<_> = packages.iter().map(|name| &name[..1]).collect();
                let expected = format!("git {}", names.join(" "));
                assert_eq!(fetched(&texts, packages, Some("prod")), Ok(expected));
            }
        }
        // It also decides that this environment does not have it.
        let test = git.replace("override", "only: :test, override");
        let texts = [("", root(&format!("{{:a, \"1\"}}, {test}")))];
        assert_eq!(fetched(&texts, &["a>git"], Some("prod")), Ok("a".into()));
    }

    #[test]
    fn a_dependency_that_is_excluded_and_required_is_refused() {
        // Mix says that the dependencies have diverged.
        let reason = "has only for x, but another dependency requires it for more";
        let git = "{:git, git: \"https://example.invalid/g\"}";
        let list =
            |deps: &str| -> &'static str { format!("def project, do: [deps: [{deps}]]").leak() };
        let (x, test) = ("{:x, \"1\"}", "{:x, \"1\", only: :test}");
        for (texts, packages) in [
            (
                vec![("", list(&format!("{{:a, \"1\"}}, {test}")))],
                &["a>x", "x"][..],
            ),
            (
                vec![("", list(&format!("{test}, {{:a, \"1\"}}")))],
                &["a>x", "x"],
            ),
            (
                vec![("", list(&format!("{{:a, \"1\"}}, {test}")))],
                &["a>b", "b>x", "x"],
            ),
            (
                vec![("", list(&format!("{git}, {test}"))), ("git", list(x))],
                &["x"],
            ),
            (
                vec![
                    ("", "def project, do: [apps_path: \"apps\"]"),
                    ("apps/one", list(&format!("{{:a, \"1\"}}, {test}"))),
                ],
                &["a>x", "x"],
            ),
        ] {
            // Whether or not this environment has it.
            for env in [Some("prod"), Some("test"), None] {
                let error = fetched(&texts, packages, env).unwrap_err();
                assert!(error.contains(reason), "{error}");
            }
        }
        // Not required, or only by another project of the umbrella.
        let texts = [("", list(&format!("{{:a, \"1\"}}, {test}")))];
        assert_eq!(
            fetched(&texts, &["a>x?", "x"], Some("prod")),
            Ok("a".into())
        );
        for (one, two) in [("{:a, \"1\"}", test), (test, "{:a, \"1\"}")] {
            let texts = [
                ("", "def project, do: [apps_path: \"apps\"]"),
                ("apps/one", list(one)),
                ("apps/two", list(two)),
            ];
            assert_eq!(
                fetched(&texts, &["a>x", "x"], Some("prod")),
                Ok("a x".into())
            );
        }
    }

    /// Mix 1.18.4 did the same for these, except that it can compare computed
    /// targets. It had plug and mime, or ecto and jason for the optional ones,
    /// instead of `a` and `x` or `git`.
    #[test]
    fn declarations_converge_as_in_mix() {
        let git = r#"git: "https://example.invalid/g""#;
        let only = "has only for x, but another dependency requires it for more";
        let targets = "has targets for x, but another dependency requires it for more";
        let two = "has two sources of the dependency git";
        for (deps, env, expected) in [
            (r#"{:a, "1"}, {:x, "1"}"#.into(), "prod", Ok("a x")),
            // The dependencies of `a` are for the environments of `a`.
            (
                r#"{:a, "1", only: :test}, {:x, "1", only: :test}"#.into(),
                "test",
                Ok("a x"),
            ),
            (
                r#"{:a, "1", only: :test}, {:x, "1", only: [:dev, :test]}"#.into(),
                "test",
                Ok("a x"),
            ),
            (
                r#"{:a, "1", only: [:test, :dev]}, {:x, "1", only: :test}"#.into(),
                "test",
                Err(only),
            ),
            (
                r#"{:a, "1"}, {:x, "1", only: :test, override: true}"#.into(),
                "test",
                Ok("a x"),
            ),
            (
                r#"{:a, "1"}, {:x, "1", targets: :rpi}"#.into(),
                "prod",
                Err(targets),
            ),
            (
                r#"{:a, "1", targets: :rpi}, {:x, "1", targets: [:rpi, :host]}"#.into(),
                "prod",
                Ok("a x"),
            ),
            // Computed ones cannot be compared.
            (
                r#"{:a, "1", targets: @t}, {:x, "1", targets: @t}"#.into(),
                "prod",
                Err(targets),
            ),
            (
                r#"{:a, "1", targets: @t}, {:x, "1"}"#.into(),
                "prod",
                Ok("a x"),
            ),
            (format!(r#"{{:b, "1"}}, {{:git, {git}}}"#), "prod", Err(two)),
            (
                format!(r#"{{:b, "1"}}, {{:git, {git}, only: :test}}"#),
                "test",
                Err(two),
            ),
            (
                format!(r#"{{:b, "1"}}, {{:git, {git}, override: true}}"#),
                "prod",
                Ok("git b"),
            ),
            // Optional ones only have to be the same package.
            (
                r#"{:o, "1"}, {:x, "1", only: :test}"#.into(),
                "test",
                Ok("o x"),
            ),
            (r#"{:o, "1"}"#.into(), "test", Ok("o")),
            (format!(r#"{{:p, "1"}}, {{:git, {git}}}"#), "prod", Err(two)),
            (
                format!(r#"{{:p, "1"}}, {{:git, {git}, override: true}}"#),
                "prod",
                Ok("git p"),
            ),
        ] {
            let root = format!("def project, do: [deps: [{deps}]]").leak();
            let packages = ["a>x", "b>git", "o>x?", "p>git?", "x"];
            let found = fetched(&[("", root)], &packages, Some(env));
            match expected {
                Ok(expected) => assert_eq!(found, Ok(expected.into()), "{deps}"),
                Err(reason) => {
                    let error = found.unwrap_err();
                    assert!(error.contains(reason), "{deps}: {error}");
                }
            }
        }
    }

    /// Something that is visited later can require what was only optional.
    #[test]
    fn an_optional_dependency_can_be_required_later() {
        let list =
            |deps: &str| -> &'static str { format!("def project, do: [deps: [{deps}]]").leak() };
        let umbrella = "def project, do: [apps_path: \"apps\"]";
        let texts = |one: &str, two: &str| {
            [
                ("", umbrella),
                ("apps/one", list(one)),
                ("apps/two", list(two)),
            ]
        };
        let git = "{:git, git: \"https://example.invalid/g\", override: true}";
        for (one, two) in [("{:p, \"1\"}", git), (git, "{:p, \"1\"}")] {
            let error = fetched(&texts(one, two), &["p>git?"], None).unwrap_err();
            let reason = "has two sources of the dependency git";
            assert!(error.contains(reason), "{error}");
        }
        for (one, two) in [
            ("{:o, \"1\"}", "{:a, \"1\"}"),
            ("{:a, \"1\"}", "{:o, \"1\"}"),
        ] {
            let found = fetched(&texts(one, two), &["o>x?", "a>x", "x"], None);
            assert_eq!(found, Ok("a o x".into()));
        }
    }

    /// All sources of an optional dependency matter, not only the first or last.
    #[test]
    fn optional_dependencies_with_several_sources_are_refused_once_required() {
        let hex = "def project, do: [deps: [{:z, \"1\", optional: true}]]";
        let git = "def project, do: [deps: [{:z, git: \"u\", optional: true}]]";
        let libraries = "def project, do: [deps: [
            {:one, path: \"../../one\"}, {:two, path: \"../../two\"}]]";
        for (one, two, valid) in [(hex, hex, true), (hex, git, false), (git, hex, false)] {
            let texts = [
                ("", "def project, do: [apps_path: \"apps\"]"),
                (
                    "apps/a",
                    "def project, do: [deps: [{:last, path: \"../../last\"}]]",
                ),
                ("apps/b", libraries),
                ("last", "def project, do: [deps: [{:z, \"1\"}]]"),
                ("one", one),
                ("two", two),
            ];
            let found = fetched(&texts, &["z"], None);
            if valid {
                assert_eq!(found, Ok("z".into()));
            } else {
                let error = found.unwrap_err();
                assert!(
                    error.contains("has two sources of the dependency z"),
                    "{error}"
                );
            }
        }
    }

    #[test]
    fn dependencies_of_every_target_are_fetched() {
        // Only `mix deps.get --target` leaves any out, not MIX_TARGET.
        let root = r#"def project, do: [deps: [
            {:a, "1", targets: :host}, {:b, "1", targets: [:rpi]}]]"#;
        let packages = ["a", "b"];
        assert_eq!(
            fetched(&[("", root)], &packages, Some("prod")),
            Ok("a b".into())
        );
    }

    /// What is below one dependency is not above its siblings, nor above what is
    /// below them.
    #[test]
    fn only_ancestors_and_their_siblings_decide() {
        let root = r#"def project, do: [deps: [{:a, "1"}, {:b, "1", only: :test}]]"#;
        for packages in [
            &["a>x", "b>x", "x"][..],
            &["a>c", "b>d", "c>x", "d>x", "x"],
            &["a>c", "b>x", "c>x", "x"],
        ] {
            let mut expected: Vec<_> = packages.iter().map(|name| &name[..1]).collect();
            expected.sort_unstable();
            let found = fetched(&[("", root)], packages, Some("test"));
            assert_eq!(found, Ok(expected.join(" ")));
        }
        // `b` is one of the root's, also below `a`, and after a repeated name.
        let twice = root
            .replace("[{:a", "[{:b, \"1\", only: :test}, {:a")
            .leak();
        let reason = "has only for b, but another dependency requires it for more";
        for (root, packages) in [
            (root, &["a>c", "b", "c>b"][..]),
            (twice, &["a>c", "b", "c>b"]),
            (root, &["a>b,c", "b", "c>b"]),
        ] {
            let error = fetched(&[("", root)], packages, Some("test")).unwrap_err();
            assert!(error.contains(reason), "{error}");
        }
    }

    #[test]
    fn dependencies_share_the_names_of_their_parent() {
        let context = Context {
            drv: "test.drv",
            hook: "fetchMixDeps",
        };
        let mut texts = Texts(BTreeMap::new(), Vec::new());
        let resolver = Resolver {
            context: &context,
            lock: &BTreeMap::new(),
            env: None,
            projects: &mut texts,
            known: BTreeMap::new(),
            discarded: BTreeMap::new(),
            paths: 0,
            local: BTreeMap::new(),
            work: work(),
            packages: BTreeMap::new(),
        };
        let deps = |text: &str| parse(text).deps;
        let root = "def project, do: [deps: [{:a, \"1\", only: :test, targets: :rpi}]]";
        let root = resolver.nodes(&deps(root), "", None).unwrap();
        let list = deps("def project, do: [deps: [{:b, \"1\"}, {:c, \"1\"}]]");
        let children = resolver.nodes(&list, "", Some((&root[0], "prod")));
        for child in children.unwrap() {
            let shared =
                |one: &Names, two: &Names| Rc::ptr_eq(one.as_ref().unwrap(), two.as_ref().unwrap());
            assert!(shared(&child.only, &root[0].only));
            let targets = (child.targets.unwrap(), root[0].targets.as_ref().unwrap());
            assert!(shared(&targets.0, targets.1));
        }
    }

    /// Counts how often each project is read.
    struct Shared(BTreeMap<String, String>, BTreeMap<String, usize>);

    impl Projects for Shared {
        fn local(&mut self, directory: &str) -> Result<Project, BuildError> {
            *self.1.entry(directory.into()).or_default() += 1;
            Ok(parse(&self.0[directory]))
        }
        fn directories(&mut self, _: &str) -> Result<Vec<String>, BuildError> {
            Ok((0..=MAX_PATH_DEPS).map(|n| format!("a{n}")).collect())
        }
        fn checkout(&mut self, _: &str, _: &Locked) -> Result<Option<Project>, BuildError> {
            unreachable!()
        }
    }

    /// `count` dependencies on the directory `x`, whose project has `deps`.
    fn shared(count: usize, deps: &str) -> (Shared, Result<usize, BuildError>) {
        let root: String = (0..count)
            .map(|n| format!("{{:a{n}, path: \"x\"}},"))
            .collect();
        let text = |deps: &str| format!("def project, do: [deps: [{deps}]]");
        let texts = [(String::new(), text(&root)), ("x".into(), text(deps))];
        let mut projects = Shared(texts.into(), BTreeMap::new());
        let context = Context {
            drv: "test.drv",
            hook: "fetchMixDeps",
        };
        let lock = BTreeMap::new();
        let packages = resolve(&context, &lock, None, &mut projects);
        let packages = packages.map(|packages| packages.len());
        (projects, packages)
    }

    #[test]
    fn a_project_is_read_once() {
        let (projects, packages) = shared(50, "{:z, git: \"u\", optional: true}");
        assert_eq!(packages.unwrap(), 0);
        assert_eq!(projects.1, [(String::new(), 1), ("x".into(), 1)].into());
    }

    /// Each dependency on a project follows all that it declares.
    #[test]
    fn the_work_of_all_declarations_is_limited() {
        let url = "u".repeat(MAX_WORK / 100);
        let optional = format!("{{:z, git: \"{url}\", optional: true}}");
        assert_eq!(shared(90, &optional).1.unwrap(), 0);
        let path = "./".repeat(MAX_WORK / 200);
        for deps in [
            optional,
            format!("{{:z, path: \"{path}\", optional: true}}"),
        ] {
            let error = shared(110, &deps).1.unwrap_err();
            assert!(
                matches!(&error, BuildError::Unsupported(reason)
                    if reason.contains("has too many declarations of dependencies")),
                "{error}"
            );
        }
    }

    #[test]
    fn comparing_names_counts() {
        let context = Context {
            drv: "test.drv",
            hook: "fetchMixDeps",
        };
        let mut texts = Texts(BTreeMap::new(), Vec::new());
        let mut resolver = Resolver {
            context: &context,
            lock: &BTreeMap::new(),
            env: None,
            projects: &mut texts,
            known: BTreeMap::new(),
            discarded: BTreeMap::new(),
            paths: 0,
            local: BTreeMap::new(),
            work: work(),
            packages: BTreeMap::new(),
        };
        let deps = "def project, do: [deps: [{:a, \"1\", only: [:b, :c]}, {:a, \"1\", only: :d}]]";
        let nodes = resolver.nodes(&parse(deps).deps, "", None).unwrap();
        // Looking up a directory costs more the deeper it is.
        resolver.work = Budget::new(10, "");
        assert!(resolver.project("a/b/c/d").is_err());
        let merge = |resolver: &Resolver<'_, '_>, one: usize, two: usize| {
            resolver.converge(&nodes[one], &nodes[two], false)
        };
        resolver.work = Budget::new(3 * ITEM, "");
        assert_eq!(merge(&resolver, 0, 1).unwrap().only.unwrap().len(), 3);
        // Nothing is left, but the same names need no comparison.
        assert!(merge(&resolver, 0, 0).is_ok());
        assert!(merge(&resolver, 0, 1).is_err());
    }

    #[test]
    fn an_umbrella_has_a_limited_number_of_projects() {
        let text = "def project, do: [apps_path: \"apps\"]".to_owned();
        let mut projects = Shared([(String::new(), text)].into(), BTreeMap::new());
        let context = Context {
            drv: "test.drv",
            hook: "fetchMixDeps",
        };
        let error = resolve(&context, &BTreeMap::new(), None, &mut projects).unwrap_err();
        assert!(error.to_string().contains("more than 10000 projects"));
        // Not after reading the others.
        assert_eq!(projects.1.len(), 1);
    }

    #[test]
    fn an_incomplete_lockfile_is_refused() {
        for (deps, packages, reason) in [
            ("{:a, \"1\"}", &[][..], "mix.lock does not have a"),
            ("{:a, \"1\"}", &["a>b"], "mix.lock does not have b"),
            (
                "{:a, \"1\", hex: :b}",
                &["a"],
                "mix.lock has another source of a than mix.exs",
            ),
            (
                "{:git, git: \"https://example.invalid/g\", tag: \"v1\"}",
                &[],
                "mix.lock has another source of git than mix.exs",
            ),
            (
                "{:a, path: \"../a\"}",
                &[],
                "mix.exs has the path \"../a\" outside of src",
            ),
        ] {
            let text = format!("def project, do: [deps: [{deps}]]");
            let error = fetched(&[("", text.leak())], packages, None).unwrap_err();
            assert!(error.contains(reason), "{error}");
        }
    }
}
