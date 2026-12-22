//! Which dependencies `mix deps.get --only <env>` fetches with a complete
//! `mix.lock`.

use super::project::{Dep, From, HexLock, Locked, MIX_LOCK, Project};
use super::{Context, MIX_EXS};
use crate::BuildError;
use std::collections::BTreeMap;

/// Dependencies of dependencies.
const MAX_DEPTH: usize = 256;
/// Directories of projects within the source.
const MAX_PATH_DEPS: usize = 10_000;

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
pub(super) fn resolve(
    context: &Context<'_>,
    lock: &BTreeMap<String, Locked>,
    env: Option<&str>,
    projects: &mut dyn Projects,
) -> Result<BTreeMap<String, HexLock>, BuildError> {
    let root = projects.local("")?;
    if root.other_lockfile {
        return Err(context.unsupported("mix.exs has another lockfile"));
    }
    let mut resolver = Resolver {
        context,
        lock,
        env,
        projects,
        known: BTreeMap::new(),
        paths: 0,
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
                deps.push(Node {
                    from: From::Path(format!("{apps_path}/{directory}")),
                    app: directory,
                    skipped: false,
                    overrides: false,
                    umbrella: true,
                    env: String::new(),
                });
            }
        }
    }
    deps.extend(resolver.nodes(&root.deps, "", None)?);
    resolver.level(deps, &BTreeMap::new(), 0)?;
    Ok(resolver.packages)
}

/// A dependency whose path is relative to the source.
struct Node {
    app: String,
    from: From,
    /// `only` excludes it.
    skipped: bool,
    /// Even for the dependencies that require it.
    overrides: bool,
    /// Mix treats a project of the umbrella like the root.
    umbrella: bool,
    env: String,
}

struct Resolver<'a> {
    context: &'a Context<'a>,
    lock: &'a BTreeMap<String, Locked>,
    env: Option<&'a str>,
    projects: &'a mut dyn Projects,
    /// The dependencies so far, and whether they are skipped.
    known: BTreeMap<String, (From, bool)>,
    paths: usize,
    packages: BTreeMap<String, HexLock>,
}

impl Resolver<'_> {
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
    /// root and of an umbrella's projects have no `env`. Others only count if
    /// they are for that environment.
    fn nodes(
        &self,
        deps: &[Dep],
        directory: &str,
        env: Option<&str>,
    ) -> Result<Vec<Node>, BuildError> {
        let mut nodes = Vec::new();
        for dep in deps {
            let excluded = |env: &str| dep.only.as_ref().is_some_and(|only| !only.contains(env));
            if env.is_some_and(|env| dep.optional || excluded(env)) {
                continue;
            }
            nodes.push(Node {
                app: dep.app.clone(),
                from: match &dep.from {
                    From::Path(path) => From::Path(self.join(directory, path)?),
                    from => from.clone(),
                },
                skipped: self.env.is_some_and(excluded),
                overrides: dep.overrides,
                umbrella: false,
                env: dep.env.clone(),
            });
        }
        Ok(nodes)
    }

    /// Visit `nodes`, which have the same parent, and then what they depend on.
    /// An ancestor or a sibling of one overrides any dependency below. `upper` has
    /// their names, and whether Mix fails if a dependency below requires one of
    /// them because `only` excludes it here.
    fn level(
        &mut self,
        nodes: Vec<Node>,
        upper: &BTreeMap<String, bool>,
        depth: usize,
    ) -> Result<(), BuildError> {
        if depth > MAX_DEPTH {
            return Err(self
                .context
                .unsupported("dependencies are nested too deeply"));
        }
        let mut names = upper.clone();
        for node in &nodes {
            let excluded = node.skipped && !node.overrides;
            names.entry(node.app.clone()).or_insert(excluded);
        }
        let mut visited = Vec::new();
        for node in nodes {
            if let Some(excluded) = upper.get(&node.app) {
                if *excluded && !node.skipped {
                    let app = &node.app;
                    let reason =
                        format!("has {app} excluded by only, but another dependency requires it");
                    return Err(self.context.unsupported(&reason));
                }
                continue;
            }
            if let Some((from, skipped)) = self.known.get(&node.app)
                && (node.skipped || !skipped)
            {
                if !node.skipped && *from != node.from {
                    let reason = format!("has two sources of the dependency {}", node.app);
                    return Err(self.context.unsupported(&reason));
                }
                continue;
            }
            let state = (node.from.clone(), node.skipped);
            self.known.insert(node.app.clone(), state);
            if !node.skipped {
                visited.push(node);
            }
        }
        for node in visited {
            let children = self.children(&node)?;
            if !children.is_empty() {
                self.level(children, &names, depth + 1)?;
            }
        }
        Ok(())
    }

    /// Fetch a dependency, or record it as a package to download, and return its
    /// own dependencies.
    fn children(&mut self, node: &Node) -> Result<Vec<Node>, BuildError> {
        let app = &node.app;
        let refused = |reason: String| self.context.unsupported(&reason);
        if let From::Path(directory) = &node.from {
            self.paths += 1;
            if self.paths > MAX_PATH_DEPS {
                return Err(refused(format!("has more than {MAX_PATH_DEPS} projects")));
            }
            let project = self.projects.local(directory)?;
            if project.apps_path.is_some() {
                return Err(refused(format!("dependency {app} is an umbrella project")));
            }
            let env = (!node.umbrella).then_some(node.env.as_str());
            return self.nodes(&project.deps, directory, env);
        }
        let locked = self
            .lock
            .get(app)
            .ok_or_else(|| refused(format!("{MIX_LOCK} does not have {app}")))?;
        match (&node.from, locked) {
            (_, Locked::Unsupported(reason)) => Err(refused(format!("{MIX_LOCK} {reason}"))),
            (From::Hex(package), Locked::Hex(locked)) if *package == locked.package => {
                let children = self.nodes(&locked.deps, "", Some("prod"))?;
                if !children.is_empty() && !locked.managed {
                    return Err(refused(format!(
                        "{MIX_LOCK} has no known build tool for {app}"
                    )));
                }
                self.packages.insert(app.clone(), locked.clone());
                Ok(children)
            }
            (From::Git(from), Locked::Git { source, .. }) if from == source => {
                let Some(project) = self.projects.checkout(app, locked)? else {
                    return Ok(Vec::new());
                };
                let path = |dep: &Dep| matches!(dep.from, From::Path(_));
                if project.apps_path.is_some() || project.deps.iter().any(path) {
                    return Err(refused(format!("dependency {app} has several projects")));
                }
                self.nodes(&project.deps, "", Some(&node.env))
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

    impl Projects for Texts {
        fn local(&mut self, directory: &str) -> Result<Project, BuildError> {
            Ok(Project::parse(self.0[directory]).unwrap())
        }
        fn directories(&mut self, directory: &str) -> Result<Vec<String>, BuildError> {
            let prefix = format!("{directory}/");
            let names = self.0.keys().filter_map(|name| name.strip_prefix(&prefix));
            Ok(names.map(String::from).collect())
        }
        fn checkout(&mut self, app: &str, _: &Locked) -> Result<Option<Project>, BuildError> {
            self.1.push(app.to_owned());
            let text = self.0.get(app);
            Ok(text.map(|text| Project::parse(text).unwrap()))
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
        lock(&text).unwrap()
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
        let packages = resolve(&context, &entries(packages), env, &mut projects)
            .map_err(|error| error.to_string())?;
        projects.1.extend(packages.into_keys());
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
        let reason = "has x excluded by only, but another dependency requires it";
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
            let error = fetched(&texts, packages, Some("prod")).unwrap_err();
            assert!(error.contains(reason), "{error}");
            for env in [Some("test"), None] {
                assert!(fetched(&texts, packages, env).is_ok());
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
