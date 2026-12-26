//! Which Go modules a build may ask the public Go proxy for. Nobody is asked: it
//! gets public ones like any other source, and says so. The user's own Go
//! settings can keep a module from it, whose name is then never sent. A
//! `go-proxy` grant in the shared store overrules them: for one exact `go.sum`,
//! for one version of a module, or for module paths.
use super::trust::{Named, base_args, fail, foreign, shell_word, standing, store, visible};
use super::{Error, Result, dirs};
use jdix_flake::source::{self, Flake};
use jdix_nix_build::{GoProxyRequest, GoRefusal, GoSettings, PublicGoProxy};
use jdix_store::source::Entry;
use jdix_trust::{Grant, ProjectGrants, sha256_hex};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::Read;
use std::path::{Path, PathBuf};

/// The size of a list of [Asked] modules, and of a `go.sum`.
const MAX_ASKED: u64 = 64 << 20;
const MAX_SUM: u64 = 1 << 20;

type Module = (String, String);

/// Modules that one `go.sum` lists.
struct Sum {
    text: Vec<u8>,
    /// All that it lists, which is what a grant for it covers.
    listed: BTreeSet<Module>,
    /// The modules that a build needs from it: all of them, or the ones that
    /// derivations without a `go.sum` of their own name.
    modules: BTreeSet<Module>,
    /// Where the project has this very file, below its root.
    file: Option<PathBuf>,
}

/// What a derivation asks for: its `go.sum`, and all modules.
type Request<'a> = (Option<&'a [u8]>, BTreeSet<Module>);

/// What a build needs from the public Go proxy.
#[derive(Default)]
struct Needs {
    /// By SHA-256.
    sums: BTreeMap<String, Sum>,
    /// What no `go.sum` lists.
    modules: BTreeSet<Module>,
    /// What the project's grants cover by name or in another `go.sum`.
    granted: BTreeSet<Module>,
}

fn owned<'a>(modules: impl Iterator<Item = (&'a str, &'a str)>) -> BTreeSet<Module> {
    modules.map(owned_module).collect()
}

fn owned_module((path, version): (&str, &str)) -> Module {
    (path.to_owned(), version.to_owned())
}

fn listed(go_sum: &[u8]) -> Result<BTreeSet<Module>> {
    Ok(owned(PublicGoProxy::from_go_sum(go_sum)?.modules()))
}

impl Needs {
    /// `own` has the project's `go.sum` files. A module without a `go.sum` of
    /// its own counts to the first of them that lists it.
    fn new<'a>(requests: impl Iterator<Item = Request<'a>>, own: &[(PathBuf, Vec<u8>)]) -> Self {
        let mut needs = Self::default();
        let mut own_lists = None;
        for (go_sum, modules) in requests {
            if let Some(text) = go_sum {
                needs.add(text, &modules, modules.clone(), own);
                continue;
            }
            let lists = own_lists.get_or_insert_with(|| {
                own.iter()
                    .filter_map(|(_, text)| Some((text, listed(text).ok()?)))
                    .collect::<Vec<_>>()
            });
            match lists.iter().find(|(_, list)| modules.is_subset(list)) {
                Some((text, list)) => needs.add(text, list, modules, own),
                None => needs.modules.extend(modules),
            }
        }
        needs
    }

    fn add(
        &mut self,
        text: &[u8],
        listed: &BTreeSet<Module>,
        modules: BTreeSet<Module>,
        own: &[(PathBuf, Vec<u8>)],
    ) {
        let sum = self.sums.entry(sha256_hex(text)).or_insert_with(|| Sum {
            text: text.to_owned(),
            listed: listed.clone(),
            modules: BTreeSet::new(),
            file: own
                .iter()
                .find(|(_, other)| other == text)
                .map(|(path, _)| path.clone()),
        });
        sum.modules.extend(modules);
    }

    /// Leave only what the project's grants do not cover.
    fn retain_ungranted(&mut self, grants: &ProjectGrants) {
        let granted = &mut self.granted;
        self.sums.retain(|sha256, sum| {
            let modules: Vec<String> = sum.modules.iter().map(name).collect();
            let covered = grants.go_proxy(Some(sha256), &modules).is_some();
            if covered {
                // Without modules, only a grant for the whole file counts.
                let whole = grants.go_proxy(Some(sha256), &[""; 0]).is_some();
                let names = if whole { &sum.listed } else { &sum.modules };
                granted.extend(names.iter().cloned());
            }
            !covered
        });
        let listed = self.sums.values().flat_map(|sum| &sum.listed);
        let by_name = listed
            .chain(&self.modules)
            .filter(|module| grants.go_proxy(None, &[name(module)]).is_some());
        granted.extend(by_name.cloned());
        self.modules
            .retain(|module| grants.go_proxy(None, &[name(module)]).is_none());
    }

    /// Forget the place of a `go.sum` that is not the same there now, as in a
    /// flake of another revision: `jdix trust` would show and pin the other.
    fn keep_current_files(&mut self, root: &Path) {
        for sum in self.sums.values_mut() {
            sum.file.take_if(|file| {
                !read_limited(&root.join(file), MAX_SUM)
                    .is_ok_and(|text| text.is_some_and(|text| text == sum.text))
            });
        }
    }
}

fn name((path, version): &Module) -> String {
    format!("{path}@{version}")
}

/// Every `go.sum` in the flake's snapshot, by its path there. The flake's own directory comes first, then those above.
fn own_sums(flake: &Flake) -> Result<Vec<(PathBuf, Vec<u8>)>> {
    let source = flake.snapshot.source()?;
    let mut sums = Vec::new();
    for (name, entry) in source.entries() {
        let Ok(name) = std::str::from_utf8(name) else {
            continue;
        };
        if let Entry::Regular { contents, .. } = entry
            && name.rsplit('/').next() == Some("go.sum")
            && contents.len() as u64 <= MAX_SUM
        {
            sums.push((PathBuf::from(name), contents.bytes()?.to_owned()));
        }
    }
    sums.sort_by_key(|(file, _)| {
        let dir = file.parent().unwrap_or(Path::new(""));
        let holds_flake = Path::new(&flake.flake_dir).starts_with(dir);
        (!holds_flake, std::cmp::Reverse(dir.components().count()))
    });
    Ok(sums)
}

/// What a build of `flake` may ask the public Go proxy for: every module that
/// the user's Go settings don't keep from it, and what the project's grants name.
/// Fail before anything is sent if the build needs another one. A project that
/// the user ignores gets none. `said` tells whether this run said already that it
/// fetches modules. Until then nothing was sent, and this says so before the first
/// request, but not `offline`, where there is none.
pub fn allowed(
    cache_dir: &Path,
    flake: &Flake,
    requests: &[GoProxyRequest],
    said: &std::cell::Cell<bool>,
    offline: bool,
) -> Result<PublicGoProxy> {
    super::decide::still(flake).map_err(|err| {
        Error::msg(format!(
            "this build needs Go modules from the public Go proxy. {} {err}",
            sent(said.get())
        ))
    })?;
    let granted = match flake.is_remote() {
        true => Granted::default(),
        false => Granted::new(flake, requests)?,
    };
    let chosen = approve(requests, &granted.modules, &user_settings);
    let chosen = chosen.map_err(|refusal| {
        let refusal = match refusal {
            Refused::Go(refusal) => refusal,
            Refused::Unknown(err) => return err,
        };
        let mut text = visible(&format!(
            "{}. {} {}",
            refusal.reason(),
            sent(said.get()),
            refusal.advice()
        ));
        if let (GoRefusal::Private { others, .. }, false) = (&refusal, flake.is_remote()) {
            let command = match granted.command(cache_dir, flake, requests) {
                Ok(command) => command,
                Err(err) => return err,
            };
            if let Some(foreign) = foreign(&flake.root, flake_dir(flake)) {
                text = format!("{foreign}. {text}");
            }
            let names = if *others == 0 {
                "this name"
            } else {
                "these names"
            };
            text = format!("{text} If the public proxy may learn {names}, run:\n  {command}");
        }
        Error::msg(text)
    })?;
    note_withheld(flake, requests, &chosen, &granted)?;
    if !said.get() && !offline {
        said.set(tell(requests));
    }
    Ok(chosen)
}

/// A private module that is only listed in a `go.sum`, so that a build goes on
/// without it, until it turns out to need it after all.
struct Withheld {
    module: Module,
    setting: &'static str,
    /// What allows its name. None for a flake that is no local project.
    command: Option<String>,
}

static WITHHELD: std::sync::Mutex<Vec<Withheld>> = std::sync::Mutex::new(Vec::new());

fn withheld() -> std::sync::MutexGuard<'static, Vec<Withheld>> {
    let list = WITHHELD.lock();
    list.unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Keep what `chosen` leaves out of `requests`, for [explain].
fn note_withheld(
    flake: &Flake,
    requests: &[GoProxyRequest],
    chosen: &PublicGoProxy,
    granted: &Granted,
) -> Result<()> {
    let mut left_out = owned(requests.iter().flat_map(GoProxyRequest::modules));
    for module in owned(chosen.modules()) {
        left_out.remove(&module);
    }
    if left_out.is_empty() {
        return Ok(());
    }
    let setting = user_settings()?.private_setting();
    let mut list = withheld();
    for module in left_out {
        let grant = Grant::go_proxy_module(&name(&module)).map_err(fail)?;
        let grants = [(grant, None)];
        let command = (!flake.is_remote())
            .then(|| allow_commands(&flake.root, &named(flake), &grants, &granted.first));
        list.push(Withheld {
            module,
            setting,
            command,
        });
    }
    Ok(())
}

/// What to add to an error about a Go module or package that a build doesn't
/// have, if the user's settings kept its name from the proxy.
pub fn explain(error: &str) -> Option<String> {
    explain_from(&withheld(), error)
}

fn explain_from(list: &[Withheld], error: &str) -> Option<String> {
    let word = |before: &str| {
        let (_, rest) = error.split_once(before)?;
        rest.split([' ', '\n', ',', ';', ':']).next()
    };
    if let Some(asked) = word("requires host approval to get ") {
        let found = list.iter().find(|one| name(&one.module) == asked)?;
        let mut text = format!(
            "{asked} is only listed in a go.sum, and your {} keeps it private, so jdix did not \
             ask for it.",
            found.setting
        );
        if let Some(command) = &found.command {
            text += &format!(" If the public proxy may learn this name, run:\n  {command}");
        }
        return Some(visible(&text));
    }
    // No grant helps here, as the module isn't used at all.
    let package = word("no required module has the package ")?;
    let holds = |path: &str| {
        let rest = package.strip_prefix(path);
        rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    };
    let paths = list.iter().map(|one| &*one.module.0);
    // As Go does, the module with the longest path that fits.
    let path = paths
        .filter(|path| holds(path))
        .max_by_key(|path| path.len())?;
    Some(visible(&format!(
        "{path} is only listed in a go.sum. For a build to use it, go.mod must require it."
    )))
}

/// Why nothing may be sent.
enum Refused {
    Go(GoRefusal),
    /// Nobody can tell what the user has set.
    Unknown(Error),
}

fn approve(
    requests: &[GoProxyRequest],
    granted: &BTreeSet<Module>,
    settings: Settings,
) -> std::result::Result<PublicGoProxy, Refused> {
    let granted = |path: &str, version: &str| granted.contains(&owned_module((path, version)));
    let mut all = requests.iter().flat_map(GoProxyRequest::modules);
    let settings = match all.all(|(path, version)| granted(path, version)) {
        // No setting can matter, also none that can't be read.
        true => GoSettings::default(),
        false => settings().map_err(Refused::Unknown)?,
    };
    settings.approve(requests, granted).map_err(Refused::Go)
}

/// One line about what the proxy gets to know. A module counts once, and only if
/// it seems to be needed. Every such module is allowed, or the build stopped.
/// If none is needed, nothing is requested, and this returns false.
fn tell(requests: &[GoProxyRequest]) -> bool {
    let required = requests.iter().flat_map(GoProxyRequest::required);
    let paths: BTreeSet<&str> = required.map(|(path, _)| path).collect();
    let (count, names) = match paths.len() {
        0 => return false,
        1 => ("1 Go module".into(), "its name"),
        count => (format!("{count} Go modules"), "their names"),
    };
    jdix_ui::progress::eprintln(&format!(
        "jdix: getting {count} from proxy.golang.org, which learns {names}. GOPRIVATE keeps names private."
    ));
    true
}

/// What the grants of a local project cover.
#[derive(Default)]
struct Granted {
    modules: BTreeSet<Module>,
    /// The rest.
    needs: Needs,
    /// What has to be trusted before a new grant counts.
    first: Vec<(Named, &'static str)>,
}

fn flake_dir(flake: &Flake) -> &str {
    match &*flake.flake_dir {
        "" => ".",
        dir => dir,
    }
}

/// How a grant for `flake` names it.
fn named(flake: &Flake) -> Named {
    // Only `path:` leaves Git out at the top of a worktree.
    Named::source(&flake.root, flake_dir(flake), flake.git.is_none())
}

impl Granted {
    fn new(flake: &Flake, requests: &[GoProxyRequest]) -> Result<Self> {
        let requests = requests
            .iter()
            .map(|request| (request.go_sum(), owned(request.modules())));
        let mut needs = Needs::new(requests, &own_sums(flake)?);
        needs.keep_current_files(&flake.root);
        let named = named(flake);
        // Without a store that can be read there are no grants, which allows
        // less. [super::decide::still] refused what could be an ignore.
        let Ok(standing) = store().and_then(|store| standing(&store, &flake.root)) else {
            return Ok(Self {
                needs,
                first: vec![(named, base_args())],
                ..Self::default()
            });
        };
        if let Some(grants) = standing.grants() {
            needs.retain_ungranted(grants);
        }
        Ok(Self {
            modules: std::mem::take(&mut needs.granted),
            first: standing.first(&named),
            needs,
        })
    }

    /// The command that allows the private modules which the build needs. It
    /// keeps what the build needs for `jdix trust`, which evaluates nothing.
    fn command(
        &self,
        cache_dir: &Path,
        flake: &Flake,
        requests: &[GoProxyRequest],
    ) -> Result<String> {
        Asked::new(&self.needs).write(cache_dir, &flake.root)?;
        let required = requests.iter().flat_map(GoProxyRequest::required);
        let mut modules = owned(required);
        modules.retain(|module| !self.modules.contains(module));
        let settings = user_settings()?;
        let private = settings.private_modules(pairs(&modules));
        let private = private.map_err(|refusal| Error::msg(visible(&refusal.to_string())))?;
        let grants = private
            .into_iter()
            .map(|module| Ok((Grant::go_proxy_module(&name(&owned_module(module)))?, None)))
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(fail)?;
        Ok(allow_commands(
            &flake.root,
            &named(flake),
            &grants,
            &self.first,
        ))
    }
}

/// What `jdix trust` says about a new `go-proxy` grant.
pub const NEEDLESS: &str = "public Go modules need no grant any more: a go-proxy grant counts only \
                            for modules that GOPRIVATE or GONOPROXY keeps private, and if GOPROXY \
                            names another proxy first";

/// Whether to say that about `--allow arg`: not where the user's settings show
/// that the grant matters, or can't be read.
pub fn needless(arg: &str, settings: Settings) -> bool {
    let Some(rest) = arg.strip_prefix("go-proxy") else {
        return false;
    };
    let Ok(settings) = settings() else {
        return false;
    };
    let pattern = rest.strip_prefix(":module=").unwrap_or_default();
    let path = pattern.split_once('@').map_or(pattern, |(path, _)| path);
    let private = settings.private_modules([(path, "")]);
    settings.check_proxy(1).is_ok() && private.is_ok_and(|private| private.is_empty())
}

/// A `go.sum` of a dependency, or of another revision of the project.
const ELSEWHERE: &str = "a go.sum that is not among the project's files";

fn sent(earlier: bool) -> &'static str {
    match earlier {
        // What was allowed before may have been fetched.
        true => "The build stopped before it asked for these.",
        false => "No module name was sent.",
    }
}

/// Who learns the names, as [PublicGoProxy::HOSTS]. Redirects to others fail.
const LEARNERS: &str = "proxy.golang.org and storage.googleapis.com, where it keeps large modules,";

type Settings<'a> = &'a dyn Fn() -> Result<GoSettings>;

/// The Go settings of the user, for everything but unit tests.
pub fn user_settings() -> Result<GoSettings> {
    Ok(GoSettings::from_env()?)
}

fn pairs<'a>(modules: impl IntoIterator<Item = &'a Module>) -> Vec<(&'a str, &'a str)> {
    let modules = modules.into_iter();
    modules
        .map(|(path, version)| (&**path, &**version))
        .collect()
}

/// The commands that record `wanted`, all in one line. Each names the
/// directory with the `go.sum`, so that it also works where no build has run.
fn allow_commands(
    root: &Path,
    named: &Named,
    wanted: &[(Grant, Option<&Path>)],
    first: &[(Named, &str)],
) -> String {
    let mut by_dir = BTreeMap::<PathBuf, Vec<&Grant>>::new();
    for (grant, file) in wanted {
        let dir = file
            .and_then(Path::parent)
            .map(|dir| root.join(dir))
            // Another flake in between has grants of its own.
            .filter(|dir| source::project_root(dir).is_ok_and(|other| other == root))
            .unwrap_or_else(|| root.to_owned());
        // `join("")` ends in a slash.
        by_dir
            .entry(dir.components().collect())
            .or_default()
            .push(grant);
    }
    let mut commands: Vec<String> = first
        .iter()
        .map(|(named, args)| named.trust(args))
        .collect();
    for (dir, grants) in by_dir {
        let grants: String = grants
            .iter()
            .map(|grant| format!("--allow {} ", shell_word(&grant.to_string())))
            .collect();
        commands.push(match dir == root {
            true => named.trust(&grants),
            false => Named::path(&dir).trust(&grants),
        });
    }
    commands.join(" && ")
}

/// What the last build of a project that was refused would have asked the
/// proxy for. Only a list to show and to check a pin against: it allows nothing.
#[derive(Default, Serialize, Deserialize)]
struct Asked {
    /// The project's own files, below its root.
    files: Vec<PathBuf>,
    /// The text of any other `go.sum`.
    sums: Vec<String>,
    modules: Vec<Module>,
}

impl Asked {
    fn new(needs: &Needs) -> Self {
        let mut asked = Self::default();
        for sum in needs.sums.values() {
            match &sum.file {
                Some(file) => asked.files.push(file.clone()),
                // It was parsed, so it is UTF-8.
                None => asked
                    .sums
                    .push(String::from_utf8_lossy(&sum.text).into_owned()),
            }
        }
        asked.modules = needs.modules.iter().cloned().collect();
        asked
    }

    fn file(cache_dir: &Path, root: &Path) -> PathBuf {
        let id = sha256_hex(root.as_os_str().as_encoded_bytes());
        cache_dir.join("go-proxy").join(format!("{id}.json"))
    }

    /// Readable for this user only, as the names can be private.
    fn write(&self, cache_dir: &Path, root: &Path) -> Result<()> {
        let path = Self::file(cache_dir, root);
        let dir = path.parent().unwrap_or(cache_dir);
        dirs::private_dir(dir)?;
        let mut temp = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer(&mut temp, self)?;
        temp.as_file().sync_all()?;
        temp.persist(&path).map_err(|err| Error::from(err.error))?;
        Ok(())
    }

    fn read(cache_dir: &Path, root: &Path) -> Result<Self> {
        let path = Self::file(cache_dir, root);
        let Some(text) = read_limited(&path, MAX_ASKED)? else {
            return Ok(Self::default());
        };
        // Without the list, less can be shown and allowed, never more.
        Ok(serde_json::from_slice(&text).unwrap_or_else(|err| {
            let path = path.display();
            super::warn(&format!("ignoring the damaged list {path}: {err}"));
            Self::default()
        }))
    }
}

fn read_limited(path: &Path, limit: u64) -> Result<Option<Vec<u8>>> {
    let failed = |err: std::io::Error| Error::msg(format!("{}: {err}", path.display()));
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(failed(err)),
    };
    let mut text = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut text)
        .map_err(failed)?;
    if text.len() as u64 > limit {
        return Err(Error::msg(format!("{} is too large", path.display())));
    }
    Ok(Some(text))
}

/// Something that `jdix trust` can grant.
struct Found {
    /// All names that the grant covers.
    text: String,
    /// Those that the user keeps private, or nothing.
    private: String,
    grant: Grant,
}

/// What `jdix trust` can grant, each with the names it covers and which of them
/// the user's Go settings keep private.
pub fn current(
    cache_dir: &Path,
    root: &Path,
    start: &Path,
    settings: Settings,
) -> Result<Vec<(String, Grant)>> {
    let found = find(cache_dir, root, start, settings)?.into_iter();
    Ok(found
        .map(|found| (found.text + &found.private, found.grant))
        .collect())
}

/// What `jdix trust` can grant for the project at `root` now: every `go.sum` from `start` up to the root, and what the
/// last build without a grant needed. Warns about a file it cannot use, which
/// is no reason to hide the others. Sends and evaluates nothing.
fn find(cache_dir: &Path, root: &Path, start: &Path, settings: Settings) -> Result<Vec<Found>> {
    let settings = settings()?;
    let private = |modules: &BTreeSet<Module>, what: &str| -> Result<String> {
        let unknown = |refusal: GoRefusal| Error::msg(visible(&refusal.to_string()));
        let private = settings.private_modules(pairs(modules)).map_err(unknown)?;
        let mut text = String::new();
        if !private.is_empty() {
            let setting = settings.private_setting();
            let _ = write!(
                text,
                "\n{setting} keeps these private. {what} covers their names too:"
            );
        }
        for (path, version) in private {
            let _ = write!(text, "\n  {path}@{version}");
        }
        Ok(visible(&text))
    };
    // This is no fault of one file, which would only be skipped below.
    private(&BTreeSet::new(), "")?;
    let asked = Asked::read(cache_dir, root)?;
    let mut found = Vec::new();
    let mut seen = BTreeSet::new();
    let mut add = |text: &[u8], from: &str| -> Result<()> {
        let sha256 = sha256_hex(text);
        if !seen.insert(sha256.clone()) {
            return Ok(());
        }
        let modules = listed(text).map_err(|err| Error::msg(format!("{from}: {err}")))?;
        let mut lines = format!(
            "{from} lists {} Go modules. {LEARNERS} may learn their names and versions:",
            modules.len()
        );
        for (path, version) in &modules {
            let _ = write!(lines, "\n  {path}@{version}");
        }
        found.push(Found {
            text: visible(&lines),
            private: private(&modules, "A grant for the whole go.sum")?,
            grant: Grant::go_proxy_sum(&sha256).map_err(fail)?,
        });
        Ok(())
    };
    let dirs = start.ancestors().take_while(|dir| dir.starts_with(root));
    let above = dirs.map(|dir| dir.join("go.sum"));
    for path in above.chain(asked.files.iter().map(|file| root.join(file))) {
        let result = read_limited(&path, MAX_SUM)
            .and_then(|text| text.map_or(Ok(()), |text| add(&text, &path.display().to_string())));
        if let Err(err) = result {
            super::warn(&visible(&format!("skipped {err}")));
        }
    }
    for text in &asked.sums {
        add(text.as_bytes(), ELSEWHERE)?;
    }
    for module in &asked.modules {
        found.push(Found {
            text: visible(&format!(
                "{} is in no go.sum. {LEARNERS} may learn this name and version:",
                name(module)
            )),
            private: private(&BTreeSet::from([module.clone()]), "This grant")?,
            grant: Grant::go_proxy_module(&name(module)).map_err(fail)?,
        });
    }
    if found.is_empty() {
        return Err(Error::msg(format!(
            "{} has no usable go.sum, and no build of it has needed the public Go proxy",
            start.display()
        )));
    }
    Ok(found)
}

/// Refuse the pin of a `go.sum` that is not a [current] one, and tell which
/// private names it covers.
pub fn check_sum(
    cache_dir: &Path,
    root: &Path,
    start: &Path,
    grant: &Grant,
    settings: Settings,
) -> Result<()> {
    let current = find(cache_dir, root, start, settings)?;
    if let Some(found) = current.iter().find(|found| found.grant == *grant) {
        if !found.private.is_empty() {
            super::warn(found.private.trim_start());
        }
        return Ok(());
    }
    let sums: String = current
        .iter()
        .map(|found| &found.grant)
        .filter(|grant| matches!(grant, Grant::GoProxySum { .. }))
        .map(|grant| format!("\n  current: {grant}"))
        .collect();
    Err(Error::msg(format!(
        "{grant} is not a go.sum of {}, nor one that its last build asked about{sums}",
        start.display()
    )))
}

/// Show all that is [current] and return its grants after one `y`.
pub fn review(
    cache_dir: &Path,
    root: &Path,
    start: &Path,
    settings: Settings,
) -> Result<Vec<Grant>> {
    let current = current(cache_dir, root, start, settings)?;
    for (text, grant) in &current {
        eprintln!("{text}\n{grant}\n");
    }
    let question = "May the public Go proxy and storage.googleapis.com learn these names?";
    let answer = super::prompter().confirm_trust(question, false)?;
    Ok(match answer.is_yes() {
        true => current.into_iter().map(|(_, grant)| grant).collect(),
        false => Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ZIP: &str = "h1:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=";

    fn go_sum(modules: &[&str]) -> Vec<u8> {
        let lines = modules.iter().map(|path| format!("{path} v1.0.0 {ZIP}\n"));
        lines.collect::<String>().into()
    }

    fn module(path: &str) -> Module {
        (path.into(), "v1.0.0".into())
    }

    fn unset() -> Result<GoSettings> {
        Ok(GoSettings::default())
    }

    /// What the grants of a project leave of these requests.
    fn left(
        store: &jdix_trust::TrustStore,
        root: &Path,
        requests: &[(Option<&[u8]>, &[Module])],
        own: &[(PathBuf, Vec<u8>)],
    ) -> Needs {
        let requests = requests
            .iter()
            .map(|(text, modules)| (*text, modules.iter().cloned().collect()));
        let mut needs = Needs::new(requests, own);
        needs.retain_ungranted(&store.load(root).unwrap());
        needs
    }

    /// A project, with its store and cache.
    fn project() -> (tempfile::TempDir, jdix_trust::TrustStore, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let root = base.join("project");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("flake.nix"), "{ }").unwrap();
        let store = jdix_trust::TrustStore::new(base.join("trust")).unwrap();
        store.allow(&root, Grant::Project, "test").unwrap();
        (tmp, store, base.join("cache"), root)
    }

    /// The hint names the module that the build lacks, and a command only where
    /// that helps.
    #[test]
    fn a_hint_names_the_right_module() {
        let paths = ["c.example/lib", "c.example/lib/v2", "c.example/lib/v2/x"];
        for paths in [paths, [paths[2], paths[1], paths[0]]] {
            let list = paths.map(|path| Withheld {
                module: module(path),
                setting: "GOPRIVATE",
                command: Some(format!("allow {path}")),
            });
            let lacks = |path: &str| {
                explain_from(&list, &format!("no required module has the package {path}"))
            };
            for (package, path) in [
                ("c.example/lib", "c.example/lib"),
                ("c.example/lib/v2", "c.example/lib/v2"),
                ("c.example/lib/v2/y", "c.example/lib/v2"),
                ("c.example/lib/v3", "c.example/lib"),
            ] {
                let expected = format!(
                    "{path} is only listed in a go.sum. For a build to use it, go.mod must require it."
                );
                assert_eq!(lacks(package), Some(expected));
            }
            assert_eq!(lacks("c.example/library"), None);

            let refused = |module: &str| {
                let error =
                    format!("requires host approval to get {module} from the public Go proxy");
                explain_from(&list, &error)
            };
            let text = refused("c.example/lib/v2@v1.0.0").unwrap();
            assert!(
                text.starts_with("c.example/lib/v2@v1.0.0 is only"),
                "{text}"
            );
            assert!(text.contains("your GOPRIVATE keeps it private"), "{text}");
            assert!(text.ends_with("run:\n  allow c.example/lib/v2"), "{text}");
            assert_eq!(refused("c.example/lib/v2@v1.0.1"), None);
        }
        assert_eq!(explain_from(&[], "anything else"), None);
    }

    /// Earlier grants still cover what they did, by name or for a `go.sum`.
    #[test]
    fn grants_cover_what_they_name() {
        let own = [(
            PathBuf::from("go.sum"),
            go_sum(&["a.example/x", "b.example/y"]),
        )];
        let [x, y, z] = ["a.example/x", "b.example/y", "c.example/z"].map(module);
        let (_tmp, store, _, root) = project();
        // As gomod2nix asks.
        let single = [
            (None, std::slice::from_ref(&x)),
            (None, std::slice::from_ref(&z)),
        ];
        let granted = |requests: &[_]| left(&store, &root, requests, &own).granted;
        assert_eq!(granted(&single), BTreeSet::new());
        let sum = Grant::go_proxy_sum(&sha256_hex(&own[0].1)).unwrap();
        store.allow(&root, sum, "test").unwrap();
        assert_eq!(granted(&single), BTreeSet::from([x.clone(), y.clone()]));
        // The pin of one go.sum allows its names in another one too.
        let other = go_sum(&["a.example/x", "c.example/z"]);
        let both = [
            (Some(&*own[0].1), &[x.clone(), y.clone()][..]),
            (Some(&*other), &[x.clone(), z.clone()]),
        ];
        assert_eq!(granted(&both), BTreeSet::from([x.clone(), y.clone()]));
        store
            .revoke(&root, &jdix_trust::Revoke::AllGoProxy)
            .unwrap();
        for path in ["a.example/*", "c.example/z@v1.0.0"] {
            let grant = Grant::go_proxy_module(path).unwrap();
            store.allow(&root, grant, "test").unwrap();
        }
        assert_eq!(granted(&both), BTreeSet::from([x.clone(), z.clone()]));
        let next = ("c.example/z".to_owned(), "v1.0.1".to_owned());
        assert_eq!(granted(&[(None, &[next])]), BTreeSet::new());
    }

    #[test]
    fn a_dependencys_go_sum_is_pinned_from_what_the_build_asked() {
        let (_tmp, store, cache, root) = project();
        let text = go_sum(&["github.com/a/b", "corp.example/x"]);
        let modules: Vec<_> = listed(&text).unwrap().into_iter().collect();
        let pin = Grant::go_proxy_sum(&sha256_hex(&text)).unwrap();
        assert!(check_sum(&cache, &root, &root, &pin, &unset).is_err());
        let needs = left(&store, &root, &[(Some(&text), &modules)], &[]);
        Asked::new(&needs).write(&cache, &root).unwrap();
        check_sum(&cache, &root, &root, &pin, &unset).unwrap();
        let shown = current(&cache, &root, &root, &unset).unwrap();
        assert_eq!(shown.len(), 1);
        assert!(
            shown[0]
                .0
                .ends_with(":\n  corp.example/x@v1.0.0\n  github.com/a/b@v1.0.0")
        );
        assert_eq!(store.load(&root).unwrap().grants().count(), 1);

        // A damaged list allows nothing, and hides no file of the project.
        std::fs::write(Asked::file(&cache, &root), "{\"files\"").unwrap();
        assert!(check_sum(&cache, &root, &root, &pin, &unset).is_err());
        let own = go_sum(&["github.com/a/b"]);
        std::fs::write(root.join("go.sum"), &own).unwrap();
        let own = Grant::go_proxy_sum(&sha256_hex(&own)).unwrap();
        check_sum(&cache, &root, &root, &own, &unset).unwrap();
        assert!(check_sum(&cache, &root, &root, &pin, &unset).is_err());
    }

    /// `jdix trust` says what a grant covers, and does not guess.
    #[test]
    fn a_grant_for_private_names_says_so() {
        let (_tmp, _, cache, root) = project();
        let text = go_sum(&["github.com/a/b", "github.com/corp/secret"]);
        std::fs::write(root.join("go.sum"), &text).unwrap();
        let private = || Ok(GoSettings::new("", "github.com/corp", ""));
        let shown = current(&cache, &root, &root, &private).unwrap();
        assert!(
            shown[0].0.ends_with(
                "\nGOPRIVATE keeps these private. A grant for the whole go.sum covers their names \
                 too:\n  github.com/corp/secret@v1.0.0"
            ),
            "{}",
            shown[0].0
        );
        let pin = &shown[0].1;
        check_sum(&cache, &root, &root, pin, &private).unwrap();
        let broken = || Ok(GoSettings::new("", "[", ""));
        let unreadable = || Err(Error::msg("unreadable"));
        for settings in [&broken as Settings, &unreadable] {
            assert!(current(&cache, &root, &root, settings).is_err());
            assert!(check_sum(&cache, &root, &root, pin, settings).is_err());
        }
    }

    #[test]
    fn a_grant_that_matters_is_not_called_needless() {
        let settings = |proxy, private| move || Ok(GoSettings::new(proxy, private, ""));
        let corp = settings("", "corp.example,github.com/corp");
        for (arg, expected) in [
            ("go-proxy", true),
            ("go-proxy=sha256:00", true),
            ("go-proxy:module=github.com/a/*", true),
            ("go-proxy:module=github.com/corp/*", false),
            ("go-proxy:module=corp.example/x@v1.0.0", false),
            ("env:PATH", false),
        ] {
            assert_eq!(needless(arg, &corp), expected, "{arg}");
            assert!(!needless(arg, &settings("off", "")), "{arg}");
            assert!(
                !needless(arg, &settings("", "[")) || !arg.contains(':'),
                "{arg}"
            );
        }
        assert!(!needless("go-proxy", &|| Err(Error::msg("unreadable"))));
    }

    #[test]
    fn an_unusable_go_sum_hides_no_other() {
        let (_tmp, store, cache, root) = project();
        std::fs::write(root.join("go.sum"), "odd\n").unwrap();
        std::fs::create_dir(root.join("two")).unwrap();
        let text = go_sum(&["corp.example/x"]);
        std::fs::write(root.join("two/go.sum"), &text).unwrap();
        let own = [(PathBuf::from("two/go.sum"), text.clone())];
        let modules = [module("corp.example/x")];
        let needs = || {
            let mut needs = left(&store, &root, &[(Some(&text), &modules)], &own);
            needs.keep_current_files(&root);
            needs
        };
        Asked::new(&needs()).write(&cache, &root).unwrap();
        let pin = Grant::go_proxy_sum(&sha256_hex(&text)).unwrap();
        check_sum(&cache, &root, &root.join("two"), &pin, &unset).unwrap();
        assert_eq!(current(&cache, &root, &root, &unset).unwrap().len(), 1);

        // A build of another revision asks about a file that is not here.
        std::fs::write(root.join("two/go.sum"), "").unwrap();
        Asked::new(&needs()).write(&cache, &root).unwrap();
        check_sum(&cache, &root, &root, &pin, &unset).unwrap();
    }

    #[test]
    fn the_texts_name_every_host() {
        for host in PublicGoProxy::HOSTS {
            assert!(LEARNERS.contains(host));
        }
    }

    #[test]
    fn a_path_like_a_reference_is_not_one() {
        assert_eq!(
            Named::path(Path::new("/a/od?dir=sub")).trust("--allow x "),
            "cd '/a/od?dir=sub' && jdix trust --allow x ."
        );
    }
}
