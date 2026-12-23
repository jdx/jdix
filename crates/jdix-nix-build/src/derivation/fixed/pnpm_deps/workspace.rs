//! Which projects of a workspace a project depends on, as pnpm finds them for a
//! filter like `<name>...`. It reads that from the manifests and not from the
//! lockfile, so it differs from what is installed.

use super::{BadLock, LockError, Pnpm, UnsupportedLock, Yaml, section};
use serde_json::Value;
use std::collections::BTreeMap;

const KINDS: [&str; 4] = [
    "peerDependencies",
    "devDependencies",
    "optionalDependencies",
    "dependencies",
];

/// What a filter needs of a project's manifest.
#[derive(Debug, Default)]
pub(super) struct Project {
    pub(super) name: Option<String>,
    version: Option<String>,
    /// The specifiers by name, of all kinds.
    dependencies: BTreeMap<String, String>,
}

impl Project {
    pub(super) fn new(manifest: &Value) -> Self {
        let text = |key: &str| manifest.get(key).and_then(Value::as_str).map(str::to_owned);
        Self {
            name: text("name"),
            version: text("version"),
            // The last kind counts for a name in several.
            dependencies: KINDS
                .iter()
                .filter_map(|kind| manifest.get(kind)?.as_object())
                .flatten()
                .filter_map(|(name, specifier)| Some((name.clone(), specifier.as_str()?.into())))
                .collect(),
        }
    }
}

#[derive(Debug)]
pub(super) struct Workspace {
    /// By their directory, which is `.` for the root one.
    projects: BTreeMap<String, Project>,
    /// The directory of each name, or none if several projects have it.
    names: BTreeMap<String, Option<String>>,
    /// Whether `linkWorkspacePackages` is on.
    links: bool,
    /// Whether this pnpm knows `workspace:../path`.
    paths: bool,
    pnpm: Pnpm,
}

/// What a specifier can name in a workspace.
#[derive(Debug, PartialEq, Eq)]
enum Target<'s> {
    Directory(&'s str),
    /// A project by its name and a range of versions.
    Named(&'s str, &'s str),
}

impl Workspace {
    pub(super) fn new(
        projects: BTreeMap<String, Project>,
        links: bool,
        paths: bool,
        pnpm: Pnpm,
    ) -> Self {
        let mut names = BTreeMap::new();
        for (directory, project) in &projects {
            if let Some(name) = &project.name {
                names
                    .entry(name.clone())
                    .and_modify(|directory| *directory = None)
                    .or_insert_with(|| Some(directory.clone()));
            }
        }
        Self {
            projects,
            names,
            links,
            paths,
            pnpm,
        }
    }

    pub(super) fn name(&self, path: &str) -> Option<&str> {
        self.projects.get(path)?.name.as_deref()
    }

    /// The directories of the projects that the one in `path` depends on.
    pub(super) fn dependencies(&self, path: &str, lock: &Yaml) -> Result<Vec<String>, LockError> {
        let mut found = Vec::new();
        for (name, specifier) in &self.projects[path].dependencies {
            // pnpm 12 looks these up, and resolves a dependency by the same rule.
            if self.pnpm == Pnpm::V12 && specifier.starts_with("catalog:") {
                match linked_project(lock, path, name)? {
                    Some(version) => found.extend(version.project),
                    None if self.names.contains_key(name) => {
                        return Err(UnsupportedLock(format!(
                            "does not have {name}, which {path} takes from a catalog"
                        )));
                    }
                    None => {}
                }
                continue;
            }
            match self.target(name, specifier) {
                Some(Target::Directory(directory)) => {
                    found.extend(directory_from(path, directory));
                }
                Some(Target::Named(target, range)) => {
                    let Some(directory) = self.names.get(target) else {
                        continue;
                    };
                    let matches = directory.as_ref().and_then(|directory| {
                        match &self.projects[directory].version {
                            Some(version) => matches(range, version),
                            None => Some(specifier.starts_with("workspace:")),
                        }
                    });
                    match (directory, matches) {
                        (Some(directory), Some(true)) => found.push(directory.clone()),
                        (_, Some(false)) => {}
                        // pnpm resolves a dependency by the same rule.
                        _ => match linked_project(lock, path, name)?
                            .and_then(|linked| linked.project)
                        {
                            Some(linked) if self.name(&linked) == Some(target) => {
                                found.push(linked);
                            }
                            _ => {
                                return Err(UnsupportedLock(format!(
                                    "does not tell whether {path} needs the project {target} \
                                     for {name} {specifier}"
                                )));
                            }
                        },
                    }
                }
                None => {}
            }
        }
        Ok(found)
    }

    /// What pnpm looks for in the workspace. It does not know `portal:` and other
    /// protocols here, and only pnpm 12 knows `link:`, `npm:` and `catalog:`.
    fn target<'s>(&self, name: &'s str, specifier: &'s str) -> Option<Target<'s>> {
        // An alias does not start like a path.
        let unalias = |range: &'s str| match range.match_indices('@').find(|(at, _)| *at > 0) {
            Some((at, _)) if !range.starts_with(['.', '_', '/']) => {
                (&range[..at], &range[at + 1..])
            }
            _ => (name, range),
        };
        if let Some(range) = specifier.strip_prefix("workspace:") {
            let (name, range) = unalias(range);
            return match range {
                "" | "^" | "~" => Some(Target::Named(name, "*")),
                _ if is_relative(range) => self.paths.then_some(Target::Directory(range)),
                _ => Some(Target::Named(name, range)),
            };
        }
        if let Some(path) = specifier.strip_prefix("file:") {
            let relative = path.trim_start_matches('/');
            // pnpm 12 does not drop the slashes.
            let is_relative = path.len() == relative.len()
                || (self.pnpm != Pnpm::V12 && relative.starts_with('.'));
            return is_relative.then_some(Target::Directory(relative));
        }
        if self.pnpm == Pnpm::V12 {
            if let Some(path) = specifier.strip_prefix("link:") {
                return (!path.starts_with('/')).then_some(Target::Directory(path));
            }
            if let Some(range) = specifier.strip_prefix("npm:") {
                let (name, range) = unalias(range);
                return self.links.then_some(Target::Named(name, range));
            }
        }
        if specifier.starts_with('.') {
            return Some(Target::Directory(specifier));
        }
        (self.links && !specifier.is_empty() && !specifier.contains([':', '/']))
            .then_some(Target::Named(name, specifier))
    }
}

fn is_relative(path: &str) -> bool {
    matches!(path, "." | "..") || path.starts_with("./") || path.starts_with("../")
}

/// Whether a version is in a range, or nothing for the forms that are not read
/// here. A tag has none.
fn matches(range: &str, version: &str) -> Option<bool> {
    let parse = |text: &str| -> Option<[u64; 3]> {
        let mut parts = text.split('.').map(|part| {
            let digits = !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
            digits.then(|| part.parse().ok()).flatten()
        });
        let parsed = [parts.next()??, parts.next()??, parts.next()??];
        parts.next().is_none().then_some(parsed)
    };
    // It can have a prerelease or a build.
    let is_version = parse(version.split(['-', '+']).next()?).is_some();
    if range == version || range == "*" {
        return is_version.then_some(true);
    }
    if range.starts_with(|c: char| c.is_ascii_alphabetic() && !"vxX".contains(c)) {
        return Some(false);
    }
    let version = parse(version)?;
    let (least, same) = match range.as_bytes().first()? {
        b'^' => {
            let least = parse(&range[1..])?;
            // All up to the first that is not zero stay.
            let first = least.iter().position(|&part| part != 0);
            (least, first.unwrap_or(2) + 1)
        }
        b'~' => (parse(&range[1..])?, 2),
        _ => (parse(range)?, 3),
    };
    Some(version >= least && version[..same] == least[..same])
}

/// What the lockfile has for a dependency.
struct Locked {
    /// The directory of the project, unless it is a package.
    project: Option<String>,
}

fn linked_project(lock: &Yaml, path: &str, name: &str) -> Result<Option<Locked>, LockError> {
    let importer = section(lock, "importers")?
        .and_then(|importers| importers.get(path))
        .ok_or_else(|| BadLock(format!("no project {path:?}")))?;
    for kind in &KINDS[1..] {
        if let Some(version) = section(importer, kind)?
            .and_then(|dependencies| dependencies.get(name)?.get("version")?.text())
        {
            let project = match version.strip_prefix("file:") {
                // A copy is relative to the root and has its peers after it.
                Some(copy) => directory_from(".", copy.split('(').next().unwrap_or_default()),
                None => version
                    .strip_prefix("link:")
                    .and_then(|link| directory_from(path, link)),
            };
            return Ok(Some(Locked { project }));
        }
    }
    Ok(None)
}

/// The directory that a project in `path` calls `relative`, if it is not outside.
fn directory_from(path: &str, relative: &str) -> Option<String> {
    let mut parts: Vec<&str> = path.split('/').filter(|part| *part != ".").collect();
    for part in relative.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            _ => parts.push(part),
        }
    }
    Some(if parts.is_empty() {
        ".".into()
    } else {
        parts.join("/")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The projects that a filter finds for one with a dependency on `name`,
    /// which the lockfile `links` to `one` or not at all.
    fn found(
        kind: &str,
        [name, specifier]: [&str; 2],
        [links, paths]: [bool; 2],
        pnpm: Pnpm,
        linked: bool,
    ) -> Result<String, LockError> {
        let project = |manifest: Value| Project::new(&manifest);
        let projects = BTreeMap::from([
            (
                "p/a".into(),
                project(json!({"name": "a", kind: {name: specifier}})),
            ),
            (
                "p/one".into(),
                project(json!({"name": "one", "version": "1.2.3"})),
            ),
            (
                "p/scoped".into(),
                project(json!({"name": "@s/one", "version": "1.0.0"})),
            ),
            (
                "p/pre".into(),
                project(json!({"name": "pre", "version": "1.0.0-rc.1"})),
            ),
            ("p/no".into(), project(json!({"name": "no"}))),
            (
                "p/bad".into(),
                project(json!({"name": "bad", "version": "1"})),
            ),
            (
                "p/twin1".into(),
                project(json!({"name": "twin", "version": "1.0.0"})),
            ),
            (
                "p/twin2".into(),
                project(json!({"name": "twin", "version": "2.0.0"})),
            ),
            (".".into(), project(json!({"name": "root"}))),
        ]);
        let workspace = Workspace::new(projects, links, paths, pnpm);
        let mut lock = String::from("importers:\n  p/a:");
        if linked {
            lock += &format!(
                "\n    dependencies:\n      {name}:\n        version: link:../{}\n",
                if name == "twin" { "twin2" } else { "one" }
            );
        } else {
            lock += " {}\n";
        }
        workspace
            .dependencies("p/a", &Yaml::parse(&lock).unwrap())
            .map(|found| found.join(" "))
    }

    /// Each row is what pnpm 9.0 to 11.27 do, both for a dependency and for a peer
    /// that the lockfile does not have.
    #[test]
    fn finds_projects_by_every_form_of_a_specifier() {
        for (name, specifier, off, on) in [
            ("one", "workspace:*", "p/one", "p/one"),
            ("one", "workspace:^", "p/one", "p/one"),
            ("one", "workspace:~", "p/one", "p/one"),
            ("one", "workspace:", "p/one", "p/one"),
            ("one", "workspace:1.2.3", "p/one", "p/one"),
            ("one", "workspace:^1.0.0", "p/one", "p/one"),
            ("one", "workspace:~1.1.0", "", ""),
            ("one", "workspace:^2.0.0", "", ""),
            ("one", "workspace:latest", "", ""),
            ("x", "workspace:*", "", ""),
            ("x", "workspace:one@*", "p/one", "p/one"),
            ("x", "workspace:@s/one@^1.0.0", "p/scoped", "p/scoped"),
            ("one", "file:../one", "p/one", "p/one"),
            ("one", "file://../one", "p/one", "p/one"),
            ("one", "file:/one", "", ""),
            ("one", "../one", "p/one", "p/one"),
            ("one", "./../one", "p/one", "p/one"),
            ("root", "file:../..", ".", "."),
            ("one", "../../../one", "", ""),
            ("one", "link:../one", "", ""),
            ("one", "portal:../one", "", ""),
            ("one", "catalog:", "", ""),
            ("one", "catalog:named", "", ""),
            ("one", "github:s/one", "", ""),
            ("one", "s/one", "", ""),
            ("one", "npm:one@^1.0.0", "", ""),
            ("one", "npm:^1.0.0", "", ""),
            ("one", "^1.0.0", "", "p/one"),
            ("one", "~1.2.0", "", "p/one"),
            ("one", "1.2.3", "", "p/one"),
            ("one", "*", "", "p/one"),
            ("one", "", "", ""),
            ("one", "latest", "", ""),
            ("one", "^1.3.0", "", ""),
            ("one", "^0.2.0", "", ""),
            ("pre", "workspace:*", "p/pre", "p/pre"),
            ("pre", "1.0.0-rc.1", "", "p/pre"),
            ("no", "workspace:*", "p/no", "p/no"),
            ("no", "workspace:^1.0.0", "p/no", "p/no"),
            ("no", "*", "", ""),
        ] {
            for kind in ["peerDependencies", "devDependencies", "dependencies"] {
                let find = |links| found(kind, [name, specifier], [links, false], Pnpm::V11, false);
                assert_eq!(find(false).as_deref(), Ok(off), "{name} {specifier}");
                assert_eq!(find(true).as_deref(), Ok(on), "{name} {specifier}, links");
            }
        }
        // Since pnpm 11.19.
        for specifier in ["workspace:../one", "workspace:./../one"] {
            let find = |paths| {
                found(
                    "dependencies",
                    ["one", specifier],
                    [false, paths],
                    Pnpm::V11,
                    true,
                )
            };
            assert_eq!(find(false).as_deref(), Ok(""));
            assert_eq!(find(true).as_deref(), Ok("p/one"));
        }
    }

    /// The rows in which pnpm 12.9 differs.
    #[test]
    fn finds_projects_by_more_forms_with_pnpm_12() {
        for (name, specifier, off, on) in [
            ("one", "workspace:*", "p/one", "p/one"),
            ("one", "workspace:../one", "p/one", "p/one"),
            ("one", "link:../one", "p/one", "p/one"),
            ("one", "link:/work/one", "", ""),
            ("one", "file:../one", "p/one", "p/one"),
            ("one", "file://../one", "", ""),
            ("one", "portal:../one", "", ""),
            ("x", "npm:one@^1.0.0", "", "p/one"),
            ("one", "npm:^1.0.0", "", "p/one"),
            ("x", "npm:one", "", ""),
            ("one", "npm:x@^1.0.0", "", ""),
            ("x", "catalog:", "", ""),
        ] {
            let find = |links| {
                let settings = [links, true];
                found(
                    "dependencies",
                    [name, specifier],
                    settings,
                    Pnpm::V12,
                    false,
                )
            };
            assert_eq!(find(false).as_deref(), Ok(off), "{name} {specifier}");
            assert_eq!(find(true).as_deref(), Ok(on), "{name} {specifier}, links");
        }
        // It resolves a dependency from a catalog by the same rule.
        for (name, linked, projects) in [
            ("one", true, Some("p/one")),
            ("x", true, Some("p/one")),
            ("one", false, None),
        ] {
            let find = found(
                "dependencies",
                [name, "catalog:a"],
                [true; 2],
                Pnpm::V12,
                linked,
            );
            assert_eq!(find.ok().as_deref(), projects, "{name}");
        }
    }

    #[test]
    fn asks_the_lockfile_about_other_ranges() {
        for (name, specifier) in [
            ("one", "workspace:>=1 <3"),
            ("one", "1.x"),
            ("one", "^1.0.0 || ^2.0.0"),
            ("pre", "^1.0.0-rc.0"),
            ("bad", "workspace:*"),
            ("twin", "workspace:*"),
        ] {
            let find = |linked| {
                found(
                    "dependencies",
                    [name, specifier],
                    [true; 2],
                    Pnpm::V11,
                    linked,
                )
            };
            let error = find(false).unwrap_err();
            assert!(
                matches!(&error, UnsupportedLock(reason) if reason.contains("does not tell")),
                "{error:?}"
            );
            match name {
                "one" => assert_eq!(find(true).as_deref(), Ok("p/one"), "{specifier}"),
                "twin" => assert_eq!(find(true).as_deref(), Ok("p/twin2")),
                // The link is to another project.
                _ => assert!(find(true).is_err()),
            }
        }
        // With the setting off a range is no question.
        let off = found(
            "peerDependencies",
            ["one", "1.x"],
            [false; 2],
            Pnpm::V11,
            false,
        );
        assert_eq!(off.as_deref(), Ok(""));
    }

    #[test]
    fn compares_simple_ranges() {
        for (range, version, matches) in [
            ("^0.2.3", "0.2.9", Some(true)),
            ("^0.2.3", "0.3.0", Some(false)),
            ("^0.0.3", "0.0.3", Some(true)),
            ("^0.0.3", "0.0.4", Some(false)),
            ("^0.0.0", "0.0.1", Some(false)),
            ("~1.2.3", "1.2.2", Some(false)),
            ("1.2.3", "1.2.4", Some(false)),
            ("v1.2.3", "1.2.3", None),
            ("^1.2", "1.2.3", None),
            ("^1.0.0", "1.2.3-rc.1", None),
            ("*", "1.2.3+b", Some(true)),
            ("*", "1", None),
        ] {
            assert_eq!(super::matches(range, version), matches, "{range} {version}");
        }
    }
}
