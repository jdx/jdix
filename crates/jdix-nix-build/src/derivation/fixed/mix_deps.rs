//! Native realization of nixpkgs' `beamPackages.fetchMixDeps`, without running a
//! builder or giving any sandbox network access.
//!
//! The output is the `deps` directory that `mix deps.get` leaves: a directory for
//! each dependency of one environment. A package of hex.pm is its unpacked
//! archive, which `mix.lock` pins by two checksums, with the two files that Hex
//! adds. A Git dependency is the checkout of the commit in `mix.lock`, of whose
//! `.git` directory only `HEAD` is left. No file is executable.
//!
//! Two details depend on the versions of Erlang and Elixir, which the derivation
//! only has as the paths of its tools. The pinned `outputHash` tells which they
//! were: all four combinations are tried.
//!
//! `mix.lock` alone does not tell which packages those are. The `mix.exs` of the
//! project, of its path and umbrella dependencies and of Git dependencies do, and
//! they are Elixir programs. Nothing here runs them: only literal lists of
//! dependencies are read, as almost all projects have them, and anything else
//! fails closed.

mod elixir;
mod hex;
mod project;
mod resolve;

use super::composer_deps::Context;
use super::npm_deps::{Attributes, normal_url, read_file, read_lock, write_file};
use super::tar::MAX_TEXT;
use super::{
    Json, Kind, Method, Recipe, STDENV_HOOKS, STORE, SourceInput, Upstream, downloadable, set_mode,
    source_input, stdenv_script,
};
use crate::derivation::store::Pool;
use crate::{BuildError, Input};
use hex::Budget;
use jdix_core::redact;
use jdix_store::source::{Entry, LargeSource, TarballLimits};
use project::{HexLock, Locked, MIX_EXS, MIX_LOCK, Project};
use resolve::Projects;
use serde_json::{Map, Value};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

const FETCHER: &str = "fetchMixDeps";
const CONFIGURE_PHASE: &str = r#"runHook preConfigure
export HEX_HOME="$TEMPDIR/.hex";
export MIX_HOME="$TEMPDIR/.mix";
export MIX_DEPS_PATH="$TEMPDIR/deps";

# Rebar
export REBAR_GLOBAL_CONFIG_DIR="$TMPDIR/rebar3"
export REBAR_CACHE_DIR="$TMPDIR/rebar3.cache"
runHook postConfigure"#;
const INSTALL_PHASE: &str = r#"runHook preInstall
mix deps.get ${MIX_ENV:+--only $MIX_ENV}
find "$TEMPDIR/deps" -path '*/.git/*' -a ! -name HEAD -exec rm -rf {} +
cp -r --no-preserve=mode,ownership,timestamps $TEMPDIR/deps $out
runHook postInstall"#;
/// The variables that nixpkgs sets for Mix and Hex. Only the first one changes
/// what is fetched.
const VARIABLES: [&str; 7] = [
    "MIX_ENV",
    "MIX_TARGET",
    "MIX_DEBUG",
    "MIX_REBAR",
    "MIX_REBAR3",
    "HEX_HTTP_CONCURRENCY",
    "HEX_HTTP_TIMEOUT",
];
/// Directories that stdenv's `fixupPhase` moves or changes.
const FIXUP_DIRS: [&str; 10] = [
    "bin", "doc", "info", "lib", "lib32", "lib64", "libexec", "man", "sbin", "share",
];

/// Older versions of Elixir, such as 1.16, leave this empty file in each fetched project.
const FETCHED: &str = ".fetch";

const MAX_PACKAGES: usize = 10_000;
const MAX_DOWNLOADS: u64 = 4 << 30;
const MAX_UNPACKED: u64 = 16 << 30;
/// The contents of all packages' archives, before anything is left out.
const MAX_ARCHIVES: u64 = 16 << 30;
const MAX_ENTRIES: usize = 400_000;
/// The bytes of `sparse` and `subdir`, like those of a path on Linux.
const MAX_PATH: usize = 4096;
/// What reading `mix.lock` and every `mix.exs` takes, see [`elixir::ITEM`].
const MAX_READ: usize = 128 << 20;

/// What `fetchMixDeps` reads.
#[derive(Debug)]
pub(super) struct MixDeps {
    src: SourceInput,
    /// `mixEnv`, if it is not empty.
    env: Option<String>,
}

impl MixDeps {
    pub(super) fn sources(&self) -> Vec<&SourceInput> {
        vec![&self.src]
    }
}

/// Recognize nixpkgs' `fetchMixDeps`, with or without structured attributes: a
/// stdenv derivation that runs `mix deps.get`. Anything that could alter the
/// source or `$out` then fails closed.
pub(super) fn recipe(
    json: &Json,
    structured: Option<&Map<String, Value>>,
    method: Method,
    inputs: &BTreeSet<Input>,
    input_outputs: &BTreeMap<Input, String>,
) -> Option<Result<Recipe, String>> {
    stdenv_script(json, "-default-builder.sh", inputs)?;
    let attrs = Attributes {
        env: &json.env,
        structured,
    };
    let phase = attrs.get("installPhase").ok()?;
    phase.contains("mix deps.get").then(|| {
        Ok(Recipe {
            urls: Vec::new(),
            mirrors: None,
            kind: Kind::MixDeps(parse(&attrs, method, inputs, input_outputs)?),
            fallback: false,
        })
    })
}

fn parse(
    attrs: &Attributes<'_>,
    method: Method,
    inputs: &BTreeSet<Input>,
    input_outputs: &BTreeMap<Input, String>,
) -> Result<MixDeps, String> {
    if method != Method::Nar {
        return Err(format!("{FETCHER} requires a recursive output"));
    }
    for (key, phase) in [
        ("configurePhase", CONFIGURE_PHASE),
        ("installPhase", INSTALL_PHASE),
    ] {
        if attrs.get(key)?.trim() != phase {
            return Err(format!("unsupported {FETCHER} {key}"));
        }
    }
    // A default build phase would run make.
    if !attrs.flag("dontBuild")? {
        return Err(format!("{FETCHER} requires dontBuild"));
    }
    for key in [
        "dontUnpack",
        "dontConfigure",
        "dontInstall",
        "doCheck",
        "doInstallCheck",
        "doDist",
    ] {
        if attrs.flag(key)? {
            return Err(format!("{FETCHER} {key} is unsupported"));
        }
    }
    for key in STDENV_HOOKS {
        if !matches!(key, "configurePhase" | "installPhase") && !attrs.get(key)?.is_empty() {
            return Err(format!("{FETCHER} {key} is unsupported"));
        }
    }
    let variable =
        |key: &&str| key.starts_with("MIX_") || key.starts_with("HEX_") || key.starts_with("REBAR");
    let mut variables = attrs.exported_keys().filter(variable);
    if let Some(key) = variables.find(|key| !VARIABLES.contains(key)) {
        return Err(format!("{FETCHER} {key} is unsupported"));
    }
    let env = attrs.exported("MIX_ENV")?;
    if !env.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return Err(format!("unsupported {FETCHER} MIX_ENV {env:?}"));
    }
    Ok(MixDeps {
        src: source_input(&attrs.get("src")?, inputs, input_outputs)
            .ok_or_else(|| format!("{FETCHER} requires src among the inputs"))?,
        env: (!env.is_empty()).then_some(env),
    })
}

/// Realize the output at `out_path`. `matches` tells whether a directory has the
/// pinned hash.
pub(super) fn realize(
    drv: &str,
    deps: &MixDeps,
    pool: &Pool,
    out_path: &Path,
    matches: &dyn Fn(&Path) -> Result<bool, BuildError>,
    upstream: &mut Upstream<'_>,
) -> Result<(), BuildError> {
    let context = Context { drv, hook: FETCHER };
    let src = pool
        .get(&deps.src.name)
        .map(|object| object.path.clone())
        .ok_or_else(|| BuildError::Invalid(format!("missing src {STORE}{}", deps.src.name)))?;
    if !fs::symlink_metadata(&src)?.is_dir() {
        return Err(context.unsupported("requires a directory src"));
    }
    let read = elixir::Budget::new(MAX_READ, "is too large, or all files of Mix together are");
    let bad_lock = |reason| {
        if read.exceeded() {
            return context.unsupported(&format!("{MIX_LOCK} {reason}"));
        }
        context.failed(format!("invalid {MIX_LOCK}: {reason}"))
    };
    let lock = String::from_utf8(read_lock(&src, &[MIX_LOCK], drv)?)
        .map_err(|_| bad_lock("it is not UTF-8".into()))?;
    let lock = project::lock(&lock, &read).map_err(bad_lock)?;
    if lock.len() > MAX_PACKAGES {
        let reason = format!("{MIX_LOCK} has more than {MAX_PACKAGES} packages");
        return Err(context.unsupported(&reason));
    }
    if let Some(app) = lock.keys().find(|app| FIXUP_DIRS.contains(&app.as_str())) {
        return Err(context.unsupported(&format!("{MIX_LOCK} has a dependency named {app}")));
    }

    fs::create_dir(out_path)?;
    let mut fetch = Fetch {
        context: &context,
        src: &src,
        out_path,
        upstream,
        downloads: MAX_DOWNLOADS,
        budget: Budget {
            bytes: MAX_UNPACKED,
            entries: MAX_ENTRIES,
            archives: MAX_ARCHIVES,
        },
        read: &read,
        projects: Vec::new(),
    };
    let packages = resolve::resolve(&context, &lock, deps.env.as_deref(), &mut fetch)?;
    for (app, package) in &packages {
        fetch.package(app, package)?;
    }
    let projects = fetch.projects;
    if matches(out_path)? {
        return Ok(());
    }
    let mut added = Vec::new();
    for project in &projects {
        let path = project.join(FETCHED);
        if fs::symlink_metadata(&path).is_err() {
            write_file(&path, b"")?;
            added.push(path);
        }
    }
    if matches(out_path)? {
        return Ok(());
    }
    for (app, package) in &packages {
        hex::set_old_manifest(&out_path.join(app), package)?;
    }
    if matches(out_path)? {
        return Ok(());
    }
    // The caller checks this last one.
    for path in &added {
        fs::remove_file(path)?;
    }
    Ok(())
}

struct Fetch<'a, 'b> {
    context: &'a Context<'a>,
    src: &'a Path,
    out_path: &'a Path,
    upstream: &'a mut Upstream<'b>,
    /// The bytes that may still be downloaded, from hex.pm and Git servers.
    downloads: u64,
    budget: Budget,
    /// What reading the files of Mix may still take.
    read: &'a elixir::Budget,
    /// The directory of each fetched project.
    projects: Vec<PathBuf>,
}

impl Fetch<'_, '_> {
    /// Download and unpack a package of hex.pm.
    fn package(&mut self, app: &str, package: &HexLock) -> Result<(), BuildError> {
        let HexLock {
            package: name,
            version,
            ..
        } = package;
        let url = format!("https://repo.hex.pm/tarballs/{name}-{version}.tar");
        let fetched = self.unpack(&url, package, &self.out_path.join(app));
        fetched.map_err(|err| match err {
            BuildError::Io(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
                ) =>
            {
                self.context.failed(format!("{url}: {err}"))
            }
            BuildError::Io(err) if err.kind() == io::ErrorKind::Unsupported => {
                self.context.unsupported(&format!("{url}: {err}"))
            }
            err => err,
        })
    }

    fn unpack(&mut self, url: &str, package: &HexLock, path: &Path) -> Result<(), BuildError> {
        let mut body = self
            .upstream
            .get(url)
            .map_err(|source| BuildError::fetch(url, source))?;
        // Beside the output. The caller removes both on failure.
        let tarball = self.out_path.with_file_name(".mix-deps");
        let scratch = self.out_path.with_file_name(".mix-deps-contents");
        let limit = hex::MAX_TARBALL.min(self.downloads);
        let mut file = fs::File::create(&tarball)?;
        let size = io::copy(&mut body.by_ref().take(limit + 1), &mut file)?;
        drop(file);
        if size > limit {
            return Err(super::tar::invalid("exceeds the download size limit").into());
        }
        self.downloads -= size;
        hex::unpack(&tarball, package, &scratch, path, &mut self.budget)?;
        fs::remove_file(&tarball)?;
        self.projects.push(path.to_owned());
        Ok(())
    }

    /// A directory of the source, without following links.
    fn directory(&self, directory: &str) -> Result<PathBuf, BuildError> {
        let mut path = self.src.to_owned();
        for part in directory.split('/').filter(|part| !part.is_empty()) {
            path.push(part);
            if !fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir()) {
                let reason = format!("requires a directory {directory:?} in src");
                return Err(self.context.unsupported(&reason));
            }
        }
        Ok(path)
    }

    fn parse(&self, name: &str, text: &[u8]) -> Result<Project, BuildError> {
        std::str::from_utf8(text)
            .map_err(|_| "is not UTF-8".to_owned())
            .and_then(|text| Project::parse(text, self.read))
            .map_err(|reason| self.context.unsupported(&format!("{name} {reason}")))
    }
}

impl Projects for Fetch<'_, '_> {
    fn local(&mut self, directory: &str) -> Result<Project, BuildError> {
        let name = match directory {
            "" => MIX_EXS.to_owned(),
            directory => format!("{directory}/{MIX_EXS}"),
        };
        let path = self.directory(directory)?.join(MIX_EXS);
        let text = read_file(&path, &name, self.context.drv)?
            .ok_or_else(|| self.context.unsupported(&format!("requires {name} in src")))?;
        self.parse(&name, &text)
    }

    fn directories(&mut self, directory: &str) -> Result<Vec<String>, BuildError> {
        let mut names = Vec::new();
        for entry in fs::read_dir(self.directory(directory)?)? {
            let entry = entry?;
            // Mix follows links, and leaves out hidden directories.
            if entry.file_name().as_encoded_bytes().starts_with(b".")
                || !entry.path().join(MIX_EXS).exists()
            {
                continue;
            }
            let name = entry.file_name().into_string().map_err(|name| {
                let reason = format!("has the project {} in src", name.display());
                self.context.unsupported(&reason)
            })?;
            names.push(name);
        }
        names.sort_unstable();
        Ok(names)
    }

    fn checkout(&mut self, app: &str, locked: &Locked) -> Result<Option<Project>, BuildError> {
        let Locked::Git { source, rev } = locked else {
            unreachable!("only Git dependencies have a checkout")
        };
        let context = self.context;
        let refused = |reason: String| context.unsupported(&format!("{MIX_LOCK} {reason}"));
        if !normal_url(&source.url) || !downloadable(&source.url) {
            return Err(refused(format!(
                "has the URL {:?} for {app}",
                redact::url(&source.url)
            )));
        }
        for key in ["sparse", "subdir"] {
            if source
                .options
                .get(key)
                .is_some_and(|path| path.len() > MAX_PATH)
            {
                return Err(refused(format!("has a too long {key} for {app}")));
            }
        }
        let selected = match source.options.get("sparse") {
            None => None,
            Some(pattern) => Some(
                Sparse::parse(pattern)
                    .ok_or_else(|| refused(format!("has sparse: {pattern:?} for {app}")))?,
            ),
        };
        let Upstream::Send(send) = &mut *self.upstream else {
            return Err(context.unsupported("requires Fetcher::with_requests for Git"));
        };
        let limits = TarballLimits {
            nar_bytes: LargeSource::MAX_NAR,
            ..TarballLimits::default()
        };
        let left = Cell::new(self.downloads);
        let archive = crate::sources::fetch_git_fixed(
            &mut |request| {
                let response = send(request)?;
                Ok(Counted {
                    response,
                    left: &left,
                })
            },
            &source.url,
            rev,
            false,
            None,
            limits,
            context.drv,
        )?;
        self.downloads = left.get();
        let tree = archive
            .index()
            .map_err(|err| context.failed(err.to_string()))?;

        let spend = |budget: &mut Budget, bytes: usize, entries: usize| {
            let spent = budget.spend(bytes as u64, entries);
            spent.map_err(|err| context.failed(format!("{}: {err}", redact::url(&source.url))))
        };
        let path = self.out_path.join(app);
        let head = format!("{rev}\n");
        // The directory itself, .git with HEAD, and the file that older versions
        // of Elixir add.
        spend(&mut self.budget, head.len(), 4)?;
        fs::create_dir(&path)?;
        // Where the project is.
        let home = ["sparse", "subdir"].map(|key| source.options.get(key));
        let home = home.into_iter().flatten().flat_map(|path| path.split('/'));
        let home: Vec<&str> = home.filter(|part| !part.is_empty()).collect();
        let project = |file: &str| [&home[..], &[file]].concat().join("/");
        let (mix, rebar) = (
            project(MIX_EXS),
            ["rebar", "rebar.config", "rebar.config.script"].map(project),
        );
        let home = home.join("/");
        // A name in the tree has no `..`.
        let mut found = home.is_empty();
        let mut text = None;
        let mut uses_rebar = false;
        let mut links = Links::default();
        for (name, entry) in tree.entries() {
            let name = std::str::from_utf8(name)
                .map_err(|_| refused(format!("has {app}, with a path that is not UTF-8")))?;
            let directory = matches!(entry, Entry::Directory);
            found |= directory && name == home;
            // The parents of a selected file are created below.
            if name.is_empty()
                || selected
                    .as_ref()
                    .is_some_and(|sparse| directory || !sparse.selects(name))
            {
                continue;
            }
            let to = path.join(name);
            if selected.is_some()
                && let Some(parent) = to.parent()
            {
                create_parents(parent, &mut self.budget).map_err(|err| {
                    context.failed(format!("{}: {err}", redact::url(&source.url)))
                })?;
            }
            let size = match entry {
                Entry::Regular { contents, .. } => contents.len(),
                _ => 0,
            };
            spend(&mut self.budget, size, 1)?;
            if name == mix && size as u64 > MAX_TEXT {
                return Err(refused(format!("has {app}, whose {mix} exceeds 16 MiB")));
            }
            match entry {
                Entry::Directory => fs::create_dir(&to)?,
                Entry::Regular { contents, .. } => {
                    let bytes = contents.bytes()?;
                    fs::File::create_new(&to)?.write_all(bytes)?;
                    set_mode(&to, 0o444)?;
                    if name == mix {
                        text = Some(bytes);
                    }
                }
                Entry::Symlink { target } => {
                    let target = std::str::from_utf8(target).map_err(|_| {
                        refused(format!("has {app}, with a link that is not UTF-8"))
                    })?;
                    links.0.push((to, target));
                }
            }
            if name == mix && !matches!(entry, Entry::Regular { .. }) {
                return Err(refused(format!("has {app}, whose {mix} is not a file")));
            }
            uses_rebar |= rebar.iter().any(|file| file == name);
        }
        // Mix only looks for Rebar's files if there is no mix.exs.
        if uses_rebar && text.is_none() {
            return Err(refused(format!("has {app}, which uses Rebar")));
        }
        let project = match home.as_str() {
            "" => path.clone(),
            home => path.join(home),
        };
        if !found || !project.is_dir() {
            return Err(refused(format!("has {app}, without its directory {home}")));
        }
        self.projects.push(project);
        fs::create_dir(path.join(".git"))?;
        write_file(&path.join(".git/HEAD"), head.as_bytes())?;
        links.create()?;
        text.map(|text| self.parse(&format!("{MIX_EXS} of {app}"), text))
            .transpose()
    }
}

/// The links of a checkout and their targets. They are created after everything
/// else, so no path leads through one, also if the file system takes two names
/// for the same one because it ignores case.
#[derive(Default)]
struct Links<'a>(Vec<(PathBuf, &'a str)>);

impl Links<'_> {
    fn create(self) -> io::Result<()> {
        self.0
            .into_iter()
            .try_for_each(|(path, target)| hex::symlink(target, &path))
    }
}

/// A pattern of Git's sparse checkout without any special characters.
struct Sparse<'a> {
    parts: Vec<&'a str>,
    /// It is a path from the root, not just any name.
    anchored: bool,
    /// It does not select a file with this name.
    directory: bool,
}

impl<'a> Sparse<'a> {
    fn parse(pattern: &'a str) -> Option<Self> {
        let plain = |b: u8| b.is_ascii_alphanumeric() || b"._/-".contains(&b);
        let path = pattern.strip_suffix('/').unwrap_or(pattern);
        let parts: Vec<_> = path.strip_prefix('/').unwrap_or(path).split('/').collect();
        let valid = pattern.bytes().all(plain)
            && !parts.iter().any(|part| matches!(*part, "" | "." | ".."));
        valid.then_some(Self {
            parts,
            anchored: path.contains('/'),
            directory: pattern.ends_with('/'),
        })
    }

    /// Whether it selects the file `name` or a directory above.
    fn selects(&self, name: &str) -> bool {
        let mut names: Vec<_> = name.split('/').collect();
        if self.directory {
            names.pop();
        }
        if self.anchored {
            names.starts_with(&self.parts)
        } else {
            names.contains(&self.parts[0])
        }
    }
}

/// A response whose bytes count towards the downloads that are `left`.
pub(super) struct Counted<'a, R> {
    pub(super) response: R,
    pub(super) left: &'a Cell<u64>,
}

impl<R: Read> Read for Counted<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let size = self.response.read(buffer)?;
        let left = self.left.get().checked_sub(size as u64);
        let left = left.ok_or_else(|| super::tar::invalid("exceeds the download size limit"))?;
        self.left.set(left);
        Ok(size)
    }
}

/// Create `path` with its parents, which all count.
fn create_parents(path: &Path, budget: &mut Budget) -> io::Result<()> {
    let new = path.ancestors().take_while(|path| !path.exists());
    budget.spend(0, new.count())?;
    fs::create_dir_all(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_parents_count() {
        let directory = tempfile::tempdir().unwrap();
        let mut budget = Budget {
            bytes: 0,
            entries: 4,
            archives: 0,
        };
        let mut create = |path: &str| create_parents(&directory.path().join(path), &mut budget);
        create("a/b").unwrap();
        create("a/b").unwrap();
        create("a/c").unwrap();
        assert!(create("d/e").is_err());
        create("d").unwrap();
        create("a").unwrap();
        assert!(create("f").is_err());
        assert!(!directory.path().join("f").exists());
    }

    /// A file system that ignores case can take a directory for a link.
    #[test]
    fn nothing_is_written_through_a_link() {
        let directory = tempfile::tempdir().unwrap();
        let path = |name: &str| directory.path().join(name);
        fs::create_dir(path("outside")).unwrap();
        let outside = path("outside");
        let links = || Links(vec![(path("link"), outside.to_str().unwrap())]);

        let conflicting = links();
        let mut budget = Budget {
            bytes: 0,
            entries: 1,
            archives: 0,
        };
        create_parents(&path("link"), &mut budget).unwrap();
        write_file(&path("link/file"), b"").unwrap();
        assert!(conflicting.create().is_err());
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);

        fs::remove_dir_all(path("link")).unwrap();
        links().create().unwrap();
        assert_eq!(fs::read_link(path("link")).unwrap(), outside);
    }

    #[test]
    fn responses_share_the_downloads() {
        let left = Cell::new(5);
        let response = |size: usize| Counted {
            response: io::repeat(0).take(size as u64),
            left: &left,
        };
        io::copy(&mut response(3), &mut io::sink()).unwrap();
        assert_eq!(left.get(), 2);
        let error = io::copy(&mut response(3), &mut io::sink()).unwrap_err();
        assert_eq!(error.to_string(), "exceeds the download size limit");
        io::copy(&mut response(2), &mut io::sink()).unwrap();
        assert_eq!(left.get(), 0);
    }

    #[test]
    fn sparse_patterns() {
        for (pattern, selected, others) in [
            ("a", &["a", "a/b", "c/a", "c/a/b"][..], &["ab", "c/b"][..]),
            ("a/", &["a/b", "c/a/b"], &["a", "c/a"]),
            ("/a", &["a", "a/b"], &["c/a"]),
            ("a/b", &["a/b", "a/b/c"], &["a/c", "c/a/b"]),
        ] {
            let sparse = Sparse::parse(pattern).unwrap();
            assert!(
                selected.iter().all(|name| sparse.selects(name)),
                "{pattern}"
            );
            assert!(!others.iter().any(|name| sparse.selects(name)), "{pattern}");
        }
        for pattern in ["", "/", "*.ex", "!a", "a//b", "../a", "a b", "#a"] {
            assert!(Sparse::parse(pattern).is_none(), "{pattern}");
        }
    }
}
