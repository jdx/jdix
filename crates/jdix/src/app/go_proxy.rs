//! Which Go modules a build may ask the public Go proxy for. The proxy learns
//! their names, so each project needs a `go-proxy` grant in the shared store:
//! for one exact `go.sum`, for one version of a module, or for module paths.
//! Without one, the user's own Go settings can refuse a module unasked.
use super::trust::{Named, base_args, fail, foreign, record, shell_word, standing, store, visible};
use super::{Error, Result, dirs};
use jdix_flake::http::redact_url;
use jdix_flake::source::{self, Flake};
use jdix_nix_build::{GoProxyRequest, GoRefusal, GoSettings, PublicGoProxy};
use jdix_store::source::Entry;
use jdix_trust::{Grant, ProjectGrants, sha256_hex};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::Read;
use std::path::{Path, PathBuf};

/// Hosts that mostly have public modules. A question names the modules of all
/// others first. This decides nothing else: a repository on GitHub can be
/// private too.
const PUBLIC_HOSTS: [&str; 23] = [
    "bitbucket.org",
    "cloud.google.com",
    "codeberg.org",
    "cuelang.org",
    "dario.cat",
    "filippo.io",
    "github.com",
    "gitlab.com",
    "go.etcd.io",
    "go.opencensus.io",
    "go.opentelemetry.io",
    "go.uber.org",
    "go.yaml.in",
    "golang.org",
    "google.golang.org",
    "gopkg.in",
    "gotest.tools",
    "honnef.co",
    "k8s.io",
    "modernc.org",
    "mvdan.cc",
    "rsc.io",
    "sigs.k8s.io",
];
/// How many modules of `go.sum` files on other hosts a project's question
/// names. `--show go-proxy` lists all.
const SHOWN: usize = 40;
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
    /// Those of [Self::modules] that are more than a line in the `go.sum`.
    required: BTreeSet<Module>,
    /// Where the project has this very file, below its root.
    file: Option<PathBuf>,
}

/// What a derivation asks for: its `go.sum`, all modules, and those of them
/// that it certainly needs.
type Request<'a> = (Option<&'a [u8]>, BTreeSet<Module>, BTreeSet<Module>);

/// Modules that a yes covers though the user keeps them private. A build that
/// needs one is refused, so these seem to be unused lines of a `go.sum`.
#[derive(Default)]
struct Private {
    /// The variable that says so.
    setting: &'static str,
    modules: Vec<Module>,
}

impl Private {
    /// The names, for a list.
    fn names(&self) -> String {
        let mut text = format!(
            "  {} that the build does not seem to need, and that {} keeps private:",
            self.modules.len(),
            self.setting
        );
        for module in &self.modules {
            let _ = write!(text, "\n    {}", name(module));
        }
        text
    }
}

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
        for (go_sum, modules, required) in requests {
            if let Some(text) = go_sum {
                needs.add(text, &modules, (modules.clone(), required), own);
                continue;
            }
            let lists = own_lists.get_or_insert_with(|| {
                own.iter()
                    .filter_map(|(_, text)| Some((text, listed(text).ok()?)))
                    .collect::<Vec<_>>()
            });
            match lists.iter().find(|(_, list)| modules.is_subset(list)) {
                Some((text, list)) => needs.add(text, list, (modules, required), own),
                None => needs.modules.extend(modules),
            }
        }
        needs
    }

    fn add(
        &mut self,
        text: &[u8],
        listed: &BTreeSet<Module>,
        (modules, required): (BTreeSet<Module>, BTreeSet<Module>),
        own: &[(PathBuf, Vec<u8>)],
    ) {
        let sum = self.sums.entry(sha256_hex(text)).or_insert_with(|| Sum {
            text: text.to_owned(),
            listed: listed.clone(),
            modules: BTreeSet::new(),
            required: BTreeSet::new(),
            file: own
                .iter()
                .find(|(_, other)| other == text)
                .map(|(path, _)| path.clone()),
        });
        sum.modules.extend(modules);
        sum.required.extend(required);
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

    /// The modules that a yes would newly allow. Those of one `go.sum` can match
    /// a pattern in part.
    fn ungranted(&self) -> BTreeSet<&Module> {
        let mut all = self.all();
        all.retain(|module| !self.granted.contains(*module));
        all
    }

    /// Whether the build needs `module` for more than an entry in a `go.sum`.
    fn requires(&self, module: &Module) -> bool {
        let mut sums = self.sums.values();
        self.modules.contains(module) || sums.any(|sum| sum.required.contains(module))
    }

    fn is_empty(&self) -> bool {
        self.sums.is_empty() && self.modules.is_empty()
    }

    /// The grants that cover this, each with the file it is for.
    fn grants(&self) -> Result<Vec<(Grant, Option<&Path>)>> {
        let sums = self
            .sums
            .iter()
            .map(|(sha256, sum)| Ok((Grant::go_proxy_sum(sha256)?, sum.file.as_deref())));
        // Only the version that was shown.
        let modules = self
            .modules
            .iter()
            .map(|module| Ok((Grant::go_proxy_module(&name(module))?, None)));
        sums.chain(modules)
            .collect::<std::result::Result<_, _>>()
            .map_err(fail)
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

    /// Every module that the grants would cover by name now.
    fn all(&self) -> BTreeSet<&Module> {
        let sums = self.sums.values().flat_map(|sum| &sum.listed);
        sums.chain(&self.modules).collect()
    }

    /// The modules, those on lesser known hosts first, and what lists them.
    /// Without `every_name`, those that a `go.sum` lists are named only up to
    /// [SHOWN] and not on the well-known hosts.
    fn summary(&self, private: &Private, every_name: bool) -> String {
        let is_named = |module: &Module| every_name || self.modules.contains(module);
        let all = self.all();
        let (known, others): (Vec<&Module>, Vec<&Module>) = all
            .iter()
            .copied()
            .partition(|(path, _)| PUBLIC_HOSTS.contains(&host(path)));
        let mut text = String::new();
        if !private.modules.is_empty() {
            let _ = writeln!(text, "{}", private.names());
            let _ = writeln!(
                text,
                "  If you say yes, the proxy may learn these names too."
            );
        }
        if !others.is_empty() {
            let _ = writeln!(text, "  {} not on a well-known public host:", others.len());
            let (named, mut listed): (Vec<&Module>, Vec<&Module>) =
                others.iter().copied().partition(|module| is_named(module));
            let more = listed.len().saturating_sub(SHOWN);
            listed.truncate(SHOWN);
            for module in named.into_iter().chain(listed) {
                let _ = writeln!(text, "    {}", name(module));
            }
            if more > 0 {
                let _ = writeln!(text, "    and {more} more");
            }
        }
        if !known.is_empty() {
            let _ = writeln!(
                text,
                "  {} on public hosts, where a repository can be private too:",
                known.len()
            );
            let mut hosts = BTreeMap::<&str, usize>::new();
            for module in known {
                if is_named(module) {
                    let _ = writeln!(text, "    {}", name(module));
                } else {
                    *hosts.entry(host(&module.0)).or_default() += 1;
                }
            }
            let mut hosts: Vec<_> = hosts.into_iter().collect();
            hosts.sort_by_key(|(host, count)| (std::cmp::Reverse(*count), *host));
            let hosts: Vec<_> = hosts.iter().map(|(h, n)| format!("{h} ({n})")).collect();
            if !hosts.is_empty() {
                let _ = writeln!(text, "    {}", hosts.join(", "));
            }
        }
        for (sha256, sum) in &self.sums {
            let file = match &sum.file {
                Some(file) => file.display().to_string(),
                None => ELSEWHERE.into(),
            };
            let _ = writeln!(text, "  from {file}, sha256:{sha256}");
        }
        if !self.modules.is_empty() {
            let _ = writeln!(
                text,
                "  {} in no go.sum, each allowed only in this version",
                self.modules.len()
            );
        }
        text
    }

    /// How many module versions there are.
    fn count(&self) -> String {
        match self.all().len() {
            1 => "1 Go module".into(),
            count => format!("{count} Go modules"),
        }
    }
}

fn name((path, version): &Module) -> String {
    format!("{path}@{version}")
}

fn host(path: &str) -> &str {
    path.split('/').next().unwrap_or(path)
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

/// Whether the public Go proxy may learn the modules of `requests`: the
/// project's grants cover all, or the user's Go settings keep none of the rest
/// from it and a person at the terminal allows them in one question, whose `y`
/// records the grants. Otherwise fail with the command that records them. A
/// remote flake has no project to hold grants, so `y` allows its modules for
/// this run only, as for a `shellHook`. `earlier` tells whether this run was
/// already allowed other modules. Nobody is asked `offline`, where a yes would
/// fetch nothing.
pub fn allowed(
    cache_dir: &Path,
    flake: &Flake,
    requests: &[GoProxyRequest],
    earlier: bool,
    offline: bool,
) -> Result<bool> {
    let requests = requests.iter().map(|request| {
        let (all, required) = (request.modules(), request.required());
        (request.go_sum(), owned(all), owned(required))
    });
    let prompter = super::prompter();
    let dir = match &*flake.flake_dir {
        "" => ".",
        dir => dir,
    };
    let owner = || {
        (!flake.is_remote())
            .then(|| foreign(&flake.root, dir))
            .flatten()
    };
    let mut ask = |list: &str, question: &str| -> Result<bool> {
        eprint!("{list}");
        if let Some(foreign) = owner() {
            eprintln!("{foreign}");
        }
        Ok(prompter.confirm_trust(question, false)?.is_yes())
    };
    let ask: Option<Ask> = if prompter.can_ask() && !offline {
        Some(&mut ask)
    } else {
        None
    };
    let mut needs = Needs::new(requests, &own_sums(flake)?);
    let settings: Settings = &user_settings;
    if flake.is_remote() {
        return remote_allowed(&redact_url(&flake.url()), &needs, settings, ask, earlier);
    }
    needs.keep_current_files(&flake.root);
    // Only `path:` leaves Git out at the top of a worktree.
    let named = Named::source(&flake.root, dir, flake.git.is_none());
    let project = (&*flake.root, &named);
    project_allowed(&store()?, cache_dir, project, needs, settings, ask, earlier).map_err(|err| {
        match owner() {
            Some(foreign) => Error::msg(format!("{foreign}. {err}")),
            None => err,
        }
    })
}

/// What an error says instead of the list after a question with the list.
const NO: &str = "this build needs Go modules from the public Go proxy, which was not allowed.\n";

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

/// Fail if the user's Go settings keep a module that the build needs, and that
/// has no grant, from the public proxy. Nobody is asked then. A private one
/// that is only listed is no reason to stop, and has to be named to who decides.
fn respect(settings: Settings, needs: &Needs, earlier: bool) -> Result<Private> {
    let ungranted = needs.ungranted();
    if ungranted.is_empty() {
        // A yes allows no new name, so no setting can matter.
        return Ok(Private::default());
    }
    let settings = settings()?;
    let refused = |refusal: GoRefusal, more: &str| {
        Error::msg(visible(&format!(
            "{}. {} {}{more}",
            refusal.reason(),
            sent(earlier),
            refusal.advice()
        )))
    };
    let private = settings
        .private_modules(pairs(ungranted.iter().copied()))
        .map_err(|refusal| refused(refusal, ""))?;
    let (needed, listed): (Vec<_>, Vec<_>) = private
        .into_iter()
        .partition(|module| needs.requires(&owned_module(*module)));
    settings
        .check(needed)
        .map_err(|refusal| refused(refusal, ""))?;
    let private = Private {
        setting: settings.private_setting(),
        modules: listed.into_iter().map(owned_module).collect(),
    };
    // As many as the question after this counts, for a yes covers them all.
    settings.check_proxy(needs.all().len()).map_err(|refusal| {
        let more = match private.modules.is_empty() {
            true => String::new(),
            false => format!("\nThese include:\n{}", private.names()),
        };
        refused(refusal, &more)
    })?;
    Ok(private)
}

type Ask<'a> = &'a mut dyn FnMut(&str, &str) -> Result<bool>;

fn learns(what: &str, needs: &Needs, private: &Private, every_name: bool) -> String {
    visible(&format!(
        "{what} needs the public Go proxy. {LEARNERS} may learn the name and version of {}:\n{}",
        needs.count(),
        needs.summary(private, every_name)
    ))
}

fn remote_allowed(
    url: &str,
    needs: &Needs,
    settings: Settings,
    ask: Option<Ask>,
    earlier: bool,
) -> Result<bool> {
    let private = respect(settings, needs, earlier)?;
    // No command can show the names of a flake that is not here.
    let mut list = learns(url, needs, &private, true);
    if let Some(ask) = ask {
        if ask(&list, "Ask the proxy for them this once?")? {
            return Ok(true);
        }
        // It is on the screen.
        list = NO.into();
    }
    Err(Error::msg(format!(
        "{list}{} This flake is no local project, so there is nothing to grant this to. \
         Clone it and build it there, where 'jdix trust' can allow these modules",
        sent(earlier)
    )))
}

fn project_allowed(
    store: &jdix_trust::TrustStore,
    cache_dir: &Path,
    (root, named): (&Path, &Named),
    mut needs: Needs,
    settings: Settings,
    ask: Option<Ask>,
    earlier: bool,
) -> Result<bool> {
    let standing = standing(store, root)?;
    if let Some(grants) = standing.grants() {
        needs.retain_ungranted(grants);
    }
    if needs.is_empty() {
        return Ok(true);
    }
    if let Some(ignored) = standing.ignored() {
        return Err(Error::msg(format!(
            "this build needs Go modules from the public Go proxy. {} {ignored}",
            sent(earlier)
        )));
    }
    // For `jdix trust`, which evaluates nothing to find these.
    Asked::new(&needs).write(cache_dir, root)?;
    let private = respect(settings, &needs, earlier)?;
    let mut list = learns(&root.display().to_string(), &needs, &private, false);
    let first = standing.first(named);
    let show = named.trust("--show go-proxy ");
    let wanted = needs.grants()?;
    if let Some(ask) = ask {
        let text = format!("{list}To see every name, run: {show}\n");
        if ask(&text, "Allow them for this project?")? {
            for (grant, _) in wanted {
                record(store, root, grant, &first)?;
            }
            return Ok(true);
        }
        list = NO.into();
    }
    Err(Error::msg(format!(
        "{list}{} To see every name, run:\n  {show}\nThen allow them with:\n  {}",
        sent(earlier),
        allow_commands(root, named, &wanted, &first)
    )))
}

/// The commands that record `wanted`, all in one line. Each names the
/// directory with the `go.sum`, so that it also works where no build has run.
fn allow_commands(
    root: &Path,
    named: &Named,
    wanted: &[(Grant, Option<&Path>)],
    first: &[Named],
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
    let mut commands: Vec<String> = first.iter().map(|named| named.trust(base_args())).collect();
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

/// What the last build of a project that lacked a grant would have asked the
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
        temp.persist(&path).map_err(|err| Error::from(err.error))?;
        Ok(())
    }

    fn read(cache_dir: &Path, root: &Path) -> Result<Self> {
        let path = Self::file(cache_dir, root);
        let Some(text) = read_limited(&path, MAX_ASKED)? else {
            return Ok(Self::default());
        };
        serde_json::from_slice(&text)
            .map_err(|err| Error::msg(format!("{}: {err}", path.display())))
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

    fn none() -> Private {
        Private {
            setting: "GOPRIVATE",
            modules: Vec::new(),
        }
    }

    /// A trusted project, with its store and cache.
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

    #[test]
    fn modules_without_a_go_sum_belong_to_the_projects_own() {
        let own = [(
            PathBuf::from("go.sum"),
            go_sum(&["a.example/x", "b.example/y"]),
        )];
        let requests = [module("a.example/x"), module("c.example/z")];
        let requests = || {
            requests.iter().map(|m| {
                let one = BTreeSet::from([m.clone()]);
                (None, one.clone(), one)
            })
        };
        let needs = Needs::new(requests(), &own);
        // The question has all that the grant covers, not only what is needed.
        assert_eq!(needs.count(), "3 Go modules");
        let grants = needs.grants().unwrap();
        let sum = Grant::go_proxy_sum(&sha256_hex(&own[0].1)).unwrap();
        assert_eq!(grants[0], (sum, Some(Path::new("go.sum"))));
        assert_eq!(
            grants[1].0.to_string(),
            "go-proxy:module=c.example/z@v1.0.0"
        );
        assert_eq!(grants.len(), 2);

        // Patterns need to match only what is asked for.
        let (_tmp, store, cache, root) = project();
        for path in ["a.example/*", "c.example/z"] {
            let grant = Grant::go_proxy_module(path).unwrap();
            store.allow(&root, grant, "test").unwrap();
        }
        assert!(
            project_allowed(
                &store,
                &cache,
                (&root, &Named::path(&root)),
                needs,
                &unset,
                None,
                false
            )
            .unwrap()
        );
    }

    #[test]
    fn a_dependencys_go_sum_is_pinned_from_what_the_build_asked() {
        let (_tmp, store, cache, root) = project();
        let text = go_sum(&["github.com/a/b", "corp.example/x"]);
        let needs = || {
            let modules = listed(&text).unwrap();
            Needs::new(
                [(Some(text.as_slice()), modules.clone(), modules)].into_iter(),
                &[],
            )
        };
        let pin = Grant::go_proxy_sum(&sha256_hex(&text)).unwrap();
        assert!(check_sum(&cache, &root, &root, &pin, &unset).is_err());
        let error = project_allowed(
            &store,
            &cache,
            (&root, &Named::path(&root)),
            needs(),
            &unset,
            None,
            false,
        )
        .unwrap_err();
        let command = Named::path(&root).trust(&format!("--allow {pin} "));
        assert_eq!(error.to_string().lines().last().unwrap().trim(), command);
        check_sum(&cache, &root, &root, &pin, &unset).unwrap();
        let shown = current(&cache, &root, &root, &unset).unwrap();
        assert_eq!(shown.len(), 1);
        assert!(
            shown[0]
                .0
                .ends_with(":\n  corp.example/x@v1.0.0\n  github.com/a/b@v1.0.0")
        );

        // The list on disk allows nothing.
        assert!(
            project_allowed(
                &store,
                &cache,
                (&root, &Named::path(&root)),
                needs(),
                &unset,
                None,
                false
            )
            .is_err()
        );
        let mut no = |_: &str, _: &str| Ok(false);
        assert!(
            project_allowed(
                &store,
                &cache,
                (&root, &Named::path(&root)),
                needs(),
                &unset,
                Some(&mut no),
                false
            )
            .is_err()
        );
        assert_eq!(store.load(&root).unwrap().grants().count(), 1);
        let mut yes = |list: &str, _: &str| {
            let private = list.find("corp.example/x@v1.0.0").unwrap();
            assert!(private < list.find("github.com (1)").unwrap());
            Ok(true)
        };
        assert!(
            project_allowed(
                &store,
                &cache,
                (&root, &Named::path(&root)),
                needs(),
                &unset,
                Some(&mut yes),
                false
            )
            .unwrap()
        );
        assert!(
            project_allowed(
                &store,
                &cache,
                (&root, &Named::path(&root)),
                needs(),
                &unset,
                None,
                false
            )
            .unwrap()
        );
    }

    #[test]
    fn a_remote_flake_is_allowed_only_once() {
        let text = go_sum(&["corp.example/x"]);
        let modules = listed(&text).unwrap();
        let needs = Needs::new(
            [(Some(text.as_slice()), modules.clone(), modules)].into_iter(),
            &[],
        );
        let url = "github:acme/app";
        let error = remote_allowed(url, &needs, &unset, None, false)
            .unwrap_err()
            .to_string();
        assert!(error.contains("corp.example/x@v1.0.0"), "{error}");
        assert!(error.contains("Clone it"), "{error}");
        for answer in [true, false] {
            let mut ask = |_: &str, question: &str| {
                assert!(question.contains("this once"));
                Ok(answer)
            };
            let allowed = remote_allowed(url, &needs, &unset, Some(&mut ask), false);
            assert_eq!(allowed.is_ok(), answer);
        }
    }

    /// What the user's Go settings refuse is not asked, unless a grant for just
    /// that module says otherwise.
    /// A no comes first: beside one no grant overrules the settings, and for an
    /// ignored project nothing reads them or asks.
    #[test]
    fn a_no_comes_before_the_go_settings_and_the_question() {
        use jdix_trust::Answer;
        let (_tmp, store, cache, root) = project();
        let text = go_sum(&["corp.example/x"]);
        let allowed = |settings: Settings, ask: Option<Ask>| {
            let listed = listed(&text).unwrap();
            let requests = [(Some(&*text), listed.clone(), listed)];
            let needs = Needs::new(requests.into_iter(), &[]);
            let project = (&*root, &Named::path(&root));
            project_allowed(&store, &cache, project, needs, settings, ask, false)
        };
        let grant = || {
            // An earlier release writes these beside a no.
            let pin = Grant::go_proxy_sum(&sha256_hex(&text)).unwrap();
            for grant in [Grant::Project, pin] {
                store.allow(&root, grant, "jdix trust").unwrap();
            }
        };
        let private = || Ok(GoSettings::new("", "corp.example", ""));
        let never_read = || panic!("read the Go settings");
        let mut never = |_: &str, _: &str| panic!("asked");
        grant();
        assert!(allowed(&never_read, None).unwrap());

        store
            .set_answer(&root, Answer::Declined, "jdix 1.4.0")
            .unwrap();
        grant();
        let error = allowed(&never_read, Some(&mut never))
            .unwrap_err()
            .to_string();
        assert!(error.contains("is ignored: you chose"), "{error}");
        assert!(error.contains("No module name was sent."), "{error}");

        store
            .set_answer(&root, Answer::Revoked, "jdix 1.4.0")
            .unwrap();
        grant();
        let error = allowed(&private, Some(&mut never)).unwrap_err().to_string();
        assert!(error.contains("is private (GOPRIVATE)"), "{error}");
        // Without a reason not to, it asks, and a yes ends that no.
        let mut yes = |_: &str, _: &str| Ok(true);
        assert!(allowed(&unset, Some(&mut yes)).unwrap());
        assert_eq!(store.answer(&root).unwrap(), None);
    }

    #[test]
    fn a_grant_overrules_the_go_settings_for_its_modules() {
        let (_tmp, store, cache, root) = project();
        let text = go_sum(&["corp.example/x", "github.com/a/b"]);
        let other = go_sum(&["corp.example/x", "github.com/c/d"]);
        let allowed = |settings: Settings, ask: Option<Ask>| {
            let requests = [&text, &other]
                .map(|t| (Some(t.as_slice()), listed(t).unwrap(), listed(t).unwrap()));
            let needs = Needs::new(requests.into_iter(), &[]);
            let project = (&*root, &Named::path(&root));
            project_allowed(&store, &cache, project, needs, settings, ask, false)
        };
        let private = || Ok(GoSettings::new("", "corp.example", ""));
        let off = || Ok(GoSettings::new("off", "corp.example", ""));
        let unreadable = || Err(Error::msg("unreadable"));
        let mut never = |_: &str, _: &str| panic!("asked");
        let error = allowed(&private, Some(&mut never)).unwrap_err().to_string();
        assert_eq!(
            error,
            "corp.example/x@v1.0.0 is private (GOPRIVATE), and jdix gets Go modules only from \
             proxy.golang.org. No module name was sent. Vendor it: run 'go mod vendor', add 'vendor' \
             to Git, and set 'vendorHash = null' in buildGoModule."
        );

        // The pin of one go.sum allows the name, so it is no secret in the other.
        let pin = Grant::go_proxy_sum(&sha256_hex(&text)).unwrap();
        store.allow(&root, pin.clone(), "test").unwrap();
        let mut asked = 0;
        let mut no = |_: &str, _: &str| {
            asked += 1;
            Ok(false)
        };
        assert!(allowed(&private, Some(&mut no)).is_err());
        assert_eq!(asked, 1);
        let error = allowed(&off, Some(&mut never)).unwrap_err().to_string();
        assert!(
            error.contains("may learn the 2 module names, run"),
            "{error}"
        );
        assert!(error.starts_with("GOPROXY names 'off' first"), "{error}");

        // All names of this one are allowed by the pin of the other, so the
        // settings do not matter. It still needs a yes of its own.
        let part = go_sum(&["corp.example/x"]);
        let of_two = |second: &[u8], settings: Settings| {
            // The build needs none of the second for more than an entry.
            let requests = [
                (Some(&*text), listed(&text).unwrap(), listed(&text).unwrap()),
                (Some(second), listed(second).unwrap(), BTreeSet::new()),
            ];
            let needs = Needs::new(requests.into_iter(), &[]);
            let project = (&*root, &Named::path(&root));
            let allowed = project_allowed(&store, &cache, project, needs, settings, None, false);
            allowed.unwrap_err().to_string()
        };
        for settings in [&unreadable as Settings, &off] {
            let error = of_two(&part, settings);
            assert!(
                error.contains("jdix trust --allow go-proxy=sha256:"),
                "{error}"
            );
        }
        // A new private name that is only listed is no such case.
        let more = go_sum(&["corp.example/x", "corp.example/new"]);
        assert_eq!(of_two(&more, &unreadable), "unreadable");
        let error = of_two(&more, &private);
        assert!(
            error.contains("keeps private:\n    corp.example/new@v1.0.0\n"),
            "{error}"
        );

        store
            .revoke(&root, &jdix_trust::Revoke::AllGoProxy)
            .unwrap();
        let grant = |path: &str| {
            let grant = Grant::go_proxy_module(path).unwrap();
            store.allow(&root, grant, "test").unwrap();
        };
        grant("corp.example/*");
        let error = allowed(&private, None).unwrap_err().to_string();
        assert!(error.contains("jdix trust --allow"), "{error}");
        assert!(allowed(&unreadable, None).is_err());
        grant("github.com/*");
        // Nothing is left to look up.
        for settings in [&private as Settings, &off, &unreadable] {
            assert!(allowed(settings, None).unwrap());
        }
    }

    /// A private module that is only in the `go.sum` stops no build, but whoever
    /// allows the file is told its name.
    #[test]
    fn a_private_module_that_is_only_listed_is_named() {
        let (_tmp, store, cache, root) = project();
        let mut paths: Vec<String> = (0..60).map(|n| format!("a.example/m{n}")).collect();
        paths.extend(["github.com/corp/secret".into(), "github.com/a/b".into()]);
        let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
        let text = go_sum(&paths);
        std::fs::write(root.join("go.sum"), &text).unwrap();
        let own = [(PathBuf::from("go.sum"), text.clone())];
        let all = listed(&text).unwrap();
        let one = |path: &str| BTreeSet::from([module(path)]);
        let private = || Ok(GoSettings::new("", "github.com/corp", ""));
        // As gomod2nix asks, and as `buildGoModule` with an old line.
        let requests = [
            (None, one("github.com/a/b"), one("github.com/a/b")),
            (Some(&*text), all.clone(), one("github.com/a/b")),
        ];
        let listed_only = "  1 that the build does not seem to need, and that GOPRIVATE keeps \
                           private:\n    github.com/corp/secret@v1.0.0";
        let expected =
            format!("{listed_only}\n  If you say yes, the proxy may learn these names too.\n");
        let expected = expected.as_str();
        for request in requests {
            let allowed = |settings: Settings, ask: Option<Ask>| {
                let needs = Needs::new([request.clone()].into_iter(), &own);
                let project = (&*root, &Named::path(&root));
                project_allowed(&store, &cache, project, needs, settings, ask, false)
            };
            let error = allowed(&private, None).unwrap_err().to_string();
            assert!(error.contains(expected), "{error}");
            assert!(
                error.contains("jdix trust --allow go-proxy=sha256:"),
                "{error}"
            );
            let mut no = |list: &str, _: &str| {
                assert!(list.contains(expected), "{list}");
                Ok(false)
            };
            assert!(allowed(&private, Some(&mut no)).is_err());
            // The settings count for all the rest.
            let mut never = |_: &str, _: &str| panic!("asked");
            for (proxy, list) in [("off", "github.com/corp"), ("", "github.com/a"), ("", "[")] {
                let settings = || Ok(GoSettings::new(proxy, list, ""));
                let error = allowed(&settings, Some(&mut never))
                    .unwrap_err()
                    .to_string();
                assert!(error.contains("No module name was sent"), "{error}");
            }
            // A yes would cover the private name too, so it counts and is named.
            let count = Needs::new([request.clone()].into_iter(), &own).all().len();
            assert_eq!(count, all.len());
            let settings = || Ok(GoSettings::new("off", "github.com/corp", ""));
            let error = allowed(&settings, None).unwrap_err().to_string();
            let names = format!("may learn the {count} module names, run");
            assert!(error.contains(&names), "{error}");
            assert!(
                error.ends_with(&format!("These include:\n{listed_only}")),
                "{error}"
            );
            let unreadable = || Err(Error::msg("unreadable"));
            let error = allowed(&unreadable, Some(&mut never)).unwrap_err();
            assert_eq!(error.to_string(), "unreadable");

            let needs = Needs::new([request.clone()].into_iter(), &own);
            let error = remote_allowed("github:a/b", &needs, &private, None, false);
            assert!(error.unwrap_err().to_string().contains(expected));
        }

        // `jdix trust` says so too, and does not guess.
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

        // Once its own name is granted, there is nothing to tell. With all the
        // rest granted, it is still named.
        let grant = |path: &str| {
            let grant = Grant::go_proxy_module(path).unwrap();
            store.allow(&root, grant, "test").unwrap();
        };
        let ask = |proxy: &'static str| {
            let request = (Some(&*text), all.clone(), one("github.com/a/b"));
            let needs = Needs::new([request].into_iter(), &own);
            let settings = move || Ok(GoSettings::new(proxy, "github.com/corp", ""));
            let project = (&*root, &Named::path(&root));
            project_allowed(&store, &cache, project, needs, &settings, None, false)
                .map_err(|error| error.to_string())
        };
        grant("github.com/a/*");
        grant("a.example/*");
        assert!(ask("").unwrap_err().contains(expected));
        assert!(ask("off").unwrap_err().starts_with("GOPROXY names 'off'"));
        grant("github.com/corp/*");
        assert!(ask("off").unwrap());
    }

    /// A yes covers what was shown: this version, whatever its host.
    #[test]
    fn a_module_in_no_go_sum_is_allowed_in_one_version() {
        let (_tmp, store, cache, root) = project();
        let needs = |version: &str| {
            let module = ("github.com/acme-private/x".to_owned(), version.to_owned());
            let one = BTreeSet::from([module]);
            Needs::new([(None, one.clone(), one)].into_iter(), &[])
        };
        let mut yes = |list: &str, _: &str| {
            assert!(list.contains("github.com/acme-private/x@v1.0.0"), "{list}");
            assert!(list.contains("each allowed only in this version"), "{list}");
            Ok(true)
        };
        let ask: Option<Ask> = Some(&mut yes);
        assert!(
            project_allowed(
                &store,
                &cache,
                (&root, &Named::path(&root)),
                needs("v1.0.0"),
                &unset,
                ask,
                false
            )
            .unwrap()
        );
        let allowed = |version| {
            project_allowed(
                &store,
                &cache,
                (&root, &Named::path(&root)),
                needs(version),
                &unset,
                None,
                false,
            )
        };
        assert!(allowed("v1.0.0").unwrap());
        let error = allowed("v2.0.0-unreleased").unwrap_err().to_string();
        assert!(
            error.ends_with(
                &Named::path(&root)
                    .trust("--allow go-proxy:module=github.com/acme-private/x@v2.0.0-unreleased ")
            ),
            "{error}"
        );
        let shown = current(&cache, &root, &root, &unset).unwrap();
        assert!(
            shown[0]
                .0
                .starts_with("github.com/acme-private/x@v2.0.0-unreleased")
        );
    }

    #[test]
    fn a_remote_question_has_every_name() {
        let paths: Vec<String> = (0..60).map(|n| format!("corp.example/m{n}")).collect();
        let mut paths: Vec<&str> = paths.iter().map(String::as_str).collect();
        paths.push("gitlab.com/acme-private/secret");
        let text = go_sum(&paths);
        let needs = Needs::new(
            [(
                Some(text.as_slice()),
                listed(&text).unwrap(),
                listed(&text).unwrap(),
            )]
            .into_iter(),
            &[],
        );
        let error = remote_allowed("github:a/b", &needs, &unset, None, false).unwrap_err();
        let error = error.to_string();
        assert!(
            paths
                .iter()
                .all(|path| error.contains(&format!("{path}@v1.0.0"))),
            "{error}"
        );
        // A project has a command for that.
        let local = learns("app", &needs, &none(), false);
        assert!(local.contains("and 20 more"), "{local}");
        assert!(local.contains("gitlab.com (1)"), "{local}");
    }

    #[test]
    fn an_unusable_go_sum_hides_no_other() {
        let (_tmp, store, cache, root) = project();
        std::fs::write(root.join("go.sum"), "odd\n").unwrap();
        std::fs::create_dir(root.join("two")).unwrap();
        let text = go_sum(&["corp.example/x"]);
        std::fs::write(root.join("two/go.sum"), &text).unwrap();
        let own = [(PathBuf::from("two/go.sum"), text.clone())];
        let request = || {
            [(
                Some(text.as_slice()),
                listed(&text).unwrap(),
                listed(&text).unwrap(),
            )]
            .into_iter()
        };
        let mut needs = Needs::new(request(), &own);
        needs.keep_current_files(&root);
        let error = project_allowed(
            &store,
            &cache,
            (&root, &Named::path(&root)),
            needs,
            &unset,
            None,
            true,
        )
        .unwrap_err();
        let error = error.to_string();
        assert!(!error.contains("No module name was sent"), "{error}");
        assert!(error.ends_with("/project/two"), "{error}");
        let pin = Grant::go_proxy_sum(&sha256_hex(&text)).unwrap();
        check_sum(&cache, &root, &root.join("two"), &pin, &unset).unwrap();
        assert_eq!(current(&cache, &root, &root, &unset).unwrap().len(), 1);

        // A build of another revision asks about a file that is not here.
        std::fs::write(root.join("two/go.sum"), "").unwrap();
        let mut needs = Needs::new(request(), &own);
        needs.keep_current_files(&root);
        let error = project_allowed(
            &store,
            &cache,
            (&root, &Named::path(&root)),
            needs,
            &unset,
            None,
            false,
        )
        .unwrap_err();
        assert!(error.to_string().ends_with("/project"), "{error}");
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

    #[test]
    fn names_from_a_project_cannot_hide_text() {
        let mut needs = Needs::default();
        needs
            .modules
            .insert(module("corp.example/\u{202e}x\u{1b}[2K"));
        let text = learns("app", &needs, &none(), false);
        assert!(!text.contains(['\u{202e}', '\u{1b}']), "{text}");
    }
}
