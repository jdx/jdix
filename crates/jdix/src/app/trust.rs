//! `jdix trust`, and the checks that consult the shared grant store: a dev
//! shell's `shellHook` and a project's caches. The store and its grammar
//! live in `jdix_trust`, shared with `mise trust`.
use super::native::Trust;
use super::{Context, Error, Result, dirs, go_proxy, strict};
use jdix_flake::devenv::{self, Captured};
use jdix_flake::http::{redact_text, redact_url, url_to_approve};
use jdix_flake::{flakeref, nix_config, source};
use jdix_trust::{
    self as trust, AllowRequest, Answer, BareKind, Change, Changed, Grant, NixConfig, Outcome,
    ProjectGrants, Revoke, TrustStore,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// What `via` records for single grants written here, as every release does. A
/// `project` grant with it is never part of a yes to the whole project.
const VIA: &str = "jdix trust";
/// What `via` records for an answer to the whole project.
const ANSWER_VIA: &str = concat!("jdix ", env!("CARGO_PKG_VERSION"));

pub(super) fn store() -> Result<TrustStore> {
    TrustStore::from_env().map_err(|err| {
        let text = err.to_string();
        // That a path has no name at its end doesn't say whose.
        let ours = std::env::var_os("JDIX_TRUST_DIR").is_some_and(|dir| !dir.is_empty());
        match ours && !text.contains("JDIX_TRUST_DIR") {
            true => Error::msg(redact_text(&format!("JDIX_TRUST_DIR: {text}"))),
            false => fail(err),
        }
    })
}

/// The store, or None if there is no place for one, as in a container without a
/// home directory. If the user named one that can't be used, this fails, as an
/// ignore could be there.
pub(super) fn store_if_any() -> Result<Option<TrustStore>> {
    let err = match store() {
        Ok(store) => return Ok(Some(store)),
        Err(err) => err,
    };
    let set = |name: &&str| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    let places = ["JDIX_TRUST_DIR", "HOME", "XDG_STATE_HOME"];
    match places.iter().find(|name| set(name)) {
        None => Ok(None),
        Some(name) => Err(Error::msg(format!(
            "{name} is set, but names no place for trust records, so nobody can tell what you ignore: {err}"
        ))),
    }
}

pub(super) fn fail(err: trust::Error) -> Error {
    let text = redact_text(&err.to_string());
    let (trust::Error::Io { path, .. } | trust::Error::Insecure { path, .. }) = &err else {
        return Error::msg(text);
    };
    // Say where a place that can't be used comes from.
    match std::env::var_os("JDIX_TRUST_DIR") {
        Some(dir) if !dir.is_empty() && Path::new(&dir) == path => {
            Error::msg(format!("JDIX_TRUST_DIR: {text}"))
        }
        _ => Error::msg(text),
    }
}

/// [fail] for the record of `root`, with how to replace one that can't be read.
fn fail_for(root: &Path, err: trust::Error) -> Error {
    if !err.is_unreadable_record() {
        return fail(err);
    }
    let (text, path) = match &err {
        // Its own text names a command, too.
        trust::Error::Malformed { path, reason } => (
            format!("invalid trust file {}: {reason}", path.display()),
            path,
        ),
        trust::Error::Io { path, .. }
        | trust::Error::Insecure { path, .. }
        | trust::Error::UnknownFormat { path, .. } => (err.to_string(), path),
        _ => return fail(err),
    };
    Error::msg(format!(
        "{}. {}",
        redact_text(&text),
        replace_record(root, path)
    ))
}

/// How to replace the record of `root` in `file`, which can't be read. With strict
/// trust, this trusts nothing.
fn replace_record(root: &Path, file: &Path) -> String {
    let unknown = format!("Nobody can tell whether you ignore {}", shown(root));
    if file.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
        return format!(
            "{unknown}. A directory is in the place of that record, which jdix doesn't replace: remove it"
        );
    }
    let named = Named::root(root);
    if strict::is_on() {
        return format!(
            "{unknown}. To replace that record without trusting any code, run:\n  {}",
            named.trust("--untrust ")
        );
    }
    // A yes keeps what a newer version wrote about grants, but not a refusal.
    let refusal = file.parent().and_then(Path::file_name) == Some("refusals".as_ref());
    let command = match refusal {
        true => named.trust(""),
        false => chain(&[(&named, "--untrust "), (&named, "")]),
    };
    format!("{unknown}. If you trust its code, run this, which replaces that record:\n  {command}")
}

/// A no that counts for a source.
pub(super) struct No {
    /// The project that has it: the source, or the Git repository around it.
    pub(super) root: PathBuf,
    declined: bool,
    /// Why nobody can tell, if its file is damaged or from a newer version. It may
    /// have been an ignore, so only an explicit yes ends it.
    unclear: Option<String>,
}

impl No {
    /// Why nothing may be asked or trusted, if the user chose that or may have.
    fn lasting(&self) -> Option<String> {
        if self.declined {
            return Some(ignored(&self.root));
        }
        self.unclear.clone()
    }
}

fn not_understood(root: &Path, file: &Path) -> String {
    format!(
        "the trust record {} can't be understood. {}",
        shown(file),
        replace_record(root, file)
    )
}

/// What the store says about a source.
pub(super) struct Standing {
    pub(super) nos: Vec<No>,
    /// The recorded grants, unless a no stands: beside one, nothing counts.
    grants: Option<ProjectGrants>,
    /// The project whose grants these are.
    project: PathBuf,
    /// Whether it has a `project` grant, counting or not.
    granted: bool,
}

/// What counts for the source at `source`, from its own grants.
pub(super) fn standing(store: &TrustStore, source: &Path) -> Result<Standing> {
    standing_of(store, source, source.to_owned())
}

/// What counts for the source at `source`, from the grants of `project`: the
/// source itself or the Git repository around it. A no to either one beats
/// every grant of both.
pub(super) fn standing_of(store: &TrustStore, source: &Path, project: PathBuf) -> Result<Standing> {
    let mut nos = refusals(store, source)?;
    let grants = store.load(&project).map_err(|err| fail_for(&project, err));
    if nos.is_empty() {
        // Another process may have recorded one, and grants beside it.
        nos = refusals(store, source)?;
    }
    let grants = match grants {
        // A no decides without them, so it doesn't matter if they are damaged.
        Err(_) if !nos.is_empty() => None,
        grants => Some(grants?),
    };
    Ok(Standing {
        granted: grants.as_ref().is_some_and(|g| g.project().is_some()),
        grants: grants.filter(|_| nos.is_empty()),
        nos,
        project,
    })
}

/// The projects whose answers count for the source at `source`: the Git
/// repository around it, and itself.
fn roots(source: &Path) -> Result<Vec<PathBuf>> {
    let mut roots = vec![env_project(source)?];
    if roots[0] != source {
        roots.push(source.to_owned());
    }
    Ok(roots)
}

/// What [read_nos] found.
struct Nos {
    nos: Vec<No>,
    /// Those of [roots] whose record can't be read, and why.
    failed: Vec<(PathBuf, Error)>,
}

/// Every no that counts for the source at `source`, and the [roots] whose record
/// can't be read. The only loop over them: one that can't be read must not hide
/// what another one says.
fn read_nos(store: &TrustStore, source: &Path) -> Result<Nos> {
    let mut nos = Vec::new();
    let mut failed = Vec::new();
    for root in roots(source)? {
        let found = match store.answered(&root) {
            Err(err) => {
                let err = fail_for(&root, err);
                failed.push((root, err));
                continue;
            }
            Ok(None) => continue,
            Ok(Some(found)) => found,
        };
        // Any answer that is new here is no yes.
        if !matches!(found.answer(), Answer::Trusted | Answer::ContentsOnly) {
            nos.push(No {
                declined: found.answer() == Answer::Declined,
                unclear: found
                    .not_understood()
                    .map(|file| not_understood(&root, file)),
                root,
            });
        }
    }
    Ok(Nos { nos, failed })
}

fn refusals(store: &TrustStore, source: &Path) -> Result<Vec<No>> {
    let Nos { nos, failed } = read_nos(store, source)?;
    match failed.into_iter().next() {
        // The one that can't be read could be declined too, so nothing may be
        // asked, unless the other one is.
        Some((_, err)) if !nos.iter().any(|no| no.declined) => Err(err),
        _ => Ok(nos),
    }
}

/// [No::lasting] of the first that has it. What the user chose for certain comes
/// before what they may have.
fn lasting(nos: &[No]) -> Option<String> {
    let declined = nos.iter().find(|no| no.declined);
    declined
        .or_else(|| nos.iter().find(|no| no.unclear.is_some()))?
        .lasting()
}

/// None without a no for the source at `source`. Else why nothing may be asked,
/// if the user chose that or may have.
pub(super) fn ignored_or_not(store: &TrustStore, source: &Path) -> Result<Option<Option<String>>> {
    let nos = refusals(store, source)?;
    Ok((!nos.is_empty()).then(|| lasting(&nos)))
}

/// Fail if the user ignores the source at `source` or the Git repository around
/// it. For everything that runs, also what needs no yes: look right before it
/// starts, as the user can say so at any time.
///
/// If a record can't be read, because it is damaged or the store is another
/// account's, as under `sudo`, this goes on, unless there is or could be an
/// ignore. With `warns`, it says so once. If the user named a place for records
/// that can't be used, one could be there. Without any place, as in a container
/// without a home directory, there is none.
pub(super) fn not_ignored(source: &Path, warns: bool) -> Result<()> {
    match store_if_any()? {
        Some(store) => not_ignored_by(&store, source, warns),
        None => Ok(()),
    }
}

pub(super) fn not_ignored_in(store: &TrustStore, source: &Path) -> Result<()> {
    not_ignored_by(store, source, true)
}

fn not_ignored_by(store: &TrustStore, source: &Path, warns: bool) -> Result<()> {
    let Nos { nos, failed } = read_nos(store, source)?;
    let mut unknown = None;
    let mut denied = Vec::new();
    let mut declined = Vec::new();
    for no in nos {
        if no.declined {
            declined.push(no.root);
        } else if let Some(why) = no.lasting() {
            denied.push(why);
        }
    }
    for (root, err) in failed {
        match store.refusal(&root) {
            Ok(Some(Answer::Declined)) => declined.push(root),
            Ok(_) => denied.push(err.to_string()),
            // As in a container whose home is another account's.
            Err(trust::Error::Io { source, .. })
                if source.kind() == std::io::ErrorKind::PermissionDenied =>
            {
                denied.push(err.to_string());
            }
            Err(err) => unknown = Some(fail_for(&root, err)),
        }
    }
    if let Some(root) = declined.first() {
        return Err(Error::msg(ignored(root)));
    }
    if let Some(err) = unknown {
        return Err(err);
    }
    if warns {
        denied.iter().for_each(|why| warn_once(why));
    }
    Ok(())
}

/// Warn about records for the source at `source` that can't be read, for what
/// goes on in any case. Not if an ignore is certain anyway.
pub(super) fn warn_unread(source: &Path) {
    let read = match store_if_any() {
        Ok(None) => return,
        Ok(Some(store)) => read_nos(&store, source),
        Err(err) => Err(err),
    };
    match read {
        Ok(found) if found.nos.iter().any(|no| no.declined) => {}
        Ok(found) => {
            let unclear = found.nos.iter().filter_map(No::lasting);
            let failed = found.failed.iter().map(|(_, err)| err.to_string());
            unclear.chain(failed).for_each(|why| warn_once(&why));
        }
        Err(err) => warn_once(&err.to_string()),
    }
}

/// Whether a record for the source at `source` can't be read at all.
pub(super) fn is_unreadable(source: &Path) -> bool {
    let read = store().and_then(|store| read_nos(&store, source));
    read.is_ok_and(|found| !found.failed.is_empty())
}

/// Warn, unless this process has said the same before.
pub(super) fn warn_once(why: &str) {
    static SAID: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    let mut said = SAID.lock().unwrap_or_else(|err| err.into_inner());
    if !said.iter().any(|text| text == why) {
        super::warn(why);
        said.push(why.to_owned());
    }
}

/// Whose the project is, if not the user's: a clause for a question or refusal.
/// It changes nothing about what is asked or refused. `flake` is the flake's
/// directory below `root`, or `.`.
pub(super) fn foreign(root: &Path, flake: &str) -> Option<String> {
    foreign_in(root, &root.join(if flake == "." { "" } else { flake }))
}

/// The same for `dir`, at or below `root`, which has the flake or a `jdix.toml`.
fn foreign_in(root: &Path, dir: &Path) -> Option<String> {
    // Without the home directory: a project there is still the user's own.
    let err = trust::check_owner(root, None, own_files(root, dir)).err()?;
    Some(one_line(&err.to_string()))
}

/// What jdix itself reads of a project for the flake in `dir`.
pub(super) fn own_files(root: &Path, dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for dir in dir.ancestors().take_while(|dir| dir.starts_with(root)) {
        files.extend(super::settings::PROJECT_FILENAMES.map(|name| dir.join(name)));
    }
    files.extend(["flake.nix", "flake.lock"].map(|name| dir.join(name)));
    files
}

impl Standing {
    pub(super) fn grants(&self) -> Option<&ProjectGrants> {
        self.grants.as_ref()
    }

    /// The projects to trust before a single grant can count.
    fn untrusted(&self) -> Vec<&Path> {
        let mut roots: Vec<&Path> = self.nos.iter().map(|no| &*no.root).collect();
        if !self.granted && !roots.contains(&&*self.project) {
            roots.push(&self.project);
        }
        roots
    }

    /// How to let grants count: `jdix trust` with these arguments for each. The
    /// project itself is `named`.
    pub(super) fn first(&self, named: &Named) -> Vec<(Named, &'static str)> {
        let mut commands = Vec::new();
        for root in self.untrusted() {
            let named = match root == self.project {
                true => named.clone(),
                false => Named::path(root),
            };
            // Nothing else replaces every record that can't be understood.
            let unclear = |no: &No| no.root == root && no.unclear.is_some();
            if self.nos.iter().any(unclear) {
                commands.push((named.clone(), "--untrust "));
            }
            commands.push((named, base_args()));
        }
        commands
    }

    /// Why nothing may be asked or allowed, if the user chose that.
    pub(super) fn ignored(&self) -> Option<String> {
        let no = self.nos.iter().find(|no| no.declined)?;
        Some(ignored(&no.root))
    }

    /// The same, if the user may have chosen that.
    pub(super) fn lasting(&self) -> Option<String> {
        lasting(&self.nos)
    }
}

pub(super) fn ignored(root: &Path) -> String {
    format!(
        "{} is ignored: you chose not to trust it. {}",
        shown(root),
        end_ignore(root)
    )
}

/// How to end the ignore of `root`. With strict trust, this trusts nothing.
fn end_ignore(root: &Path) -> String {
    let (what, args) = match strict::is_on() {
        true => ("To end that without trusting any code", "--untrust "),
        false => ("To change that", ""),
    };
    format!("{what}, run:\n  {}", Named::root(root).trust(args))
}

/// The arguments that let single grants of a project count. With strict trust,
/// plain `jdix trust` is a yes to the code of a dev shell, which a message about
/// something else doesn't show.
pub(super) fn base_args() -> &'static str {
    match strict::is_on() {
        true => "--allow project ",
        false => "",
    }
}

/// A word for a shell command line, quoted only when it needs it.
pub(super) fn shell_word(text: &str) -> String {
    if !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-=:,+@%".contains(&b))
    {
        text.to_owned()
    } else if text.contains(|c: char| c.is_control() || reorders(c)) {
        // Print no terminal controls, in a form that Bash, zsh and fish all
        // read back.
        let mut word = String::from("\"$(printf '");
        for c in text.chars() {
            match c {
                '%' => word += "%%",
                c if matches!(c, '\'' | '\\' | '!') || c.is_control() || reorders(c) => {
                    for byte in c.encode_utf8(&mut [0; 4]).bytes() {
                        word += &format!("\\{byte:03o}");
                    }
                }
                c => word.push(c),
            }
        }
        // `$(..)` drops a newline at the end. Only paths have one.
        if text.ends_with('\n') {
            word.push('/');
        }
        word + "')\""
    } else {
        devenv::quote(text)
    }
}

/// How `jdix trust` names a project on a command line.
#[derive(Clone, PartialEq)]
pub(super) struct Named {
    /// `cd <dir> && ` for a path that would read as a reference with parameters.
    cd: String,
    word: String,
}

impl Named {
    /// The project recorded for `root`, which can be a `path:` source in a Git
    /// repository or be gone.
    fn root(root: &Path) -> Self {
        match root.exists() {
            true => Self::source(root, ".", false),
            false => Self::path(root),
        }
    }

    /// A directory by its plain path.
    pub(super) fn path(path: &Path) -> Self {
        let text = path.display().to_string();
        match text.split_once('?') {
            Some((_, query)) if query.contains('=') => Self {
                cd: format!("cd {} && ", shell_word(&text)),
                word: ".".into(),
            },
            _ => Self {
                cd: String::new(),
                word: shell_word(&text),
            },
        }
    }

    /// The flake in `flake` below the source at `root`, so that `jdix trust` finds
    /// just that one.
    pub(super) fn flake(root: &Path, flake: &str, path_source: bool) -> Self {
        // Outside Git, a directory with a flake would be a project of its own.
        let source = path_source || !root.join(".git").exists();
        match flake {
            "." => Self::source(root, flake, path_source),
            dir if !source => Self::path(&root.join(dir)),
            _ => Self::reference(root, flake),
        }
    }

    /// The source at `root`, whose flake is in `flake`, `.` for the top. Its
    /// path if that means the same, else the `path:` reference. `path_source`
    /// tells whether the user named it with `path:`: at the top of a Git
    /// worktree, the plain path leaves out the files that Git does not track.
    pub(super) fn source(root: &Path, flake: &str, path_source: bool) -> Self {
        let own = source::project_root(root).is_ok_and(|project| project == root);
        if own && !(path_source && root.join(".git").exists()) {
            return Self::path(root);
        }
        Self::reference(root, flake)
    }

    fn reference(root: &Path, flake: &str) -> Self {
        let query = match flake {
            "." => String::new(),
            dir => format!("?dir={}", source::encode_dir(dir)),
        };
        let text = root.display().to_string();
        if text.contains('?') {
            Self {
                cd: format!("cd {} && ", shell_word(&text)),
                word: shell_word(&format!("path:.{query}")),
            }
        } else {
            Self {
                cd: String::new(),
                word: shell_word(&format!("path:{text}{query}")),
            }
        }
    }
}

impl Named {
    /// `jdix trust` with `args`, each followed by a space, for this project.
    pub(super) fn trust(&self, args: &str) -> String {
        format!("{}jdix trust {args}{}", self.cd, self.word)
    }
}

/// What `jdix trust` is asked about.
struct Project {
    /// The directory that the grants belong to.
    root: PathBuf,
    /// Where to look for the artifacts: `root` or a directory in it.
    start: PathBuf,
    /// Whether exactly `root` was named as a source, with `path:`.
    source: bool,
}

impl Project {
    /// `path` is a directory in the project or a reference to a local flake. A
    /// reference means the source that `jdix build` reads for it, also if a
    /// directory has the same name.
    fn find(path: &Path) -> Result<Self> {
        let reference = path.to_str().filter(|text| {
            text.starts_with(['.', '/', '~'])
                || ["?dir=", "path:", "git+file://"]
                    .iter()
                    .any(|prefix| text.starts_with(prefix))
        });
        let home = std::env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .map(PathBuf::from);
        // A URL is no path, and its password doesn't belong in a message about one.
        if let Some(text) = path.to_str().filter(|text| text.contains(':'))
            && reference.is_none()
            && !path.exists()
            && !matches!(
                flakeref::parse_flake(text, None),
                Ok(flakeref::FlakeRef::Local { .. })
            )
        {
            return Err(Error::msg(format!(
                "'{}' is not a local flake",
                redact_url(text)
            )));
        }
        let flake = match reference {
            Some(text) => flakeref::parse_flake(text, home.as_deref())?,
            None => flakeref::FlakeRef::Local {
                path: path.to_owned(),
                git: None,
                params: BTreeMap::new(),
            },
        };
        let flakeref::FlakeRef::Local { path, git, params } = &flake else {
            return Err(Error::msg(format!(
                "'{}' is not a local flake",
                path.display()
            )));
        };
        if let Some(name) = params.keys().find(|name| *name != "dir") {
            return Err(Error::Unsupported(format!(
                "the parameter '{}' of the project to trust",
                visible(name)
            )));
        }
        let source = *git == Some(false);
        if let Some(selected) = source::selected_dir(&flake)? {
            return Ok(Self {
                root: selected.root,
                start: selected.dir,
                source,
            });
        }
        let project = source::project_root(path)?;
        let start = path.canonicalize()?;
        if source && !start.join("flake.nix").is_file() {
            return Err(Error::msg(format!(
                "path '{}' does not contain a 'flake.nix'; name the flake in it with '?dir='",
                start.display()
            )));
        }
        if *git == Some(true) && !project.join(".git").exists() {
            return Err(Error::msg(format!(
                "'{}' is not part of a Git repository",
                start.display()
            )));
        }
        Ok(Self {
            root: if source { start.clone() } else { project },
            start,
            source,
        })
    }

    /// The flake in `dir`, opened as the grants of this project see it. In a
    /// Git worktree that is the worktree's flake. Elsewhere, a flake below
    /// `root` is a part of the source `root` and not a project of its own.
    fn flake(&self, dir: &Path) -> flakeref::FlakeRef {
        let below = dir.strip_prefix(&self.root).ok().and_then(Path::to_str);
        // Without a flake in `dir`, one above it is meant.
        let part = !self.root.join(".git").exists() && dir.join("flake.nix").is_file();
        match below {
            Some(below) if self.source || part => {
                let dir = (!below.is_empty())
                    .then(|| ("dir".to_owned(), source::encode_dir(below)))
                    .into_iter();
                flakeref::FlakeRef::Local {
                    path: self.root.clone(),
                    git: Some(false),
                    params: dir.collect(),
                }
            }
            _ => flakeref::FlakeRef::Local {
                path: dir.to_owned(),
                git: None,
                params: BTreeMap::new(),
            },
        }
    }
}

/// The command that records `grant` for the project at `root`, with what has to
/// be trusted first. `dir` is the root or a directory in it where the command
/// should look for the artifact.
pub fn allow_command(root: &Path, dir: &Path, grant: &Grant) -> Result<String> {
    let first = standing(&store()?, root)?.first(&Named::path(dir));
    Ok(allow_command_for(&Named::path(dir), grant, &first))
}

/// The same for the caches and keys of the flake in `flake` of the source `root`.
pub fn allow_flake_command(root: &Path, flake: &str, caches: NixConfig) -> Result<String> {
    let named = Named::flake(root, flake, false);
    let first = standing(&store()?, root)?.first(&named);
    let grant = Grant::NixConfig(caches);
    Ok(allow_command_for(&named, &grant, &first))
}

fn allow_command_for(named: &Named, grant: &Grant, first: &[(Named, &str)]) -> String {
    let allow = format!("--allow {} ", shell_word(&grant.to_string()));
    let mut commands: Vec<(&Named, &str)> = first.iter().map(|(n, args)| (n, *args)).collect();
    commands.push((named, &allow));
    chain(&commands)
}

/// One command line of `jdix trust` with each of these arguments.
pub(super) fn chain(commands: &[(&Named, &str)]) -> String {
    let mut line = String::new();
    let mut cd = "";
    for (named, args) in commands {
        if !line.is_empty() {
            line += " && ";
        }
        if named.cd != cd {
            line += &named.cd;
            cd = &named.cd;
        }
        line += &format!("jdix trust {args}{}", named.word);
    }
    line
}

/// Text from a project, such as a hook, made safe to show on a terminal:
/// control characters other than newline and tab, and the characters that
/// reorder bidirectional text, are shown as `\u{..}` escapes (`\r` for a
/// carriage return). Otherwise they could hide what is shown from the
/// reader, while the shell still runs it.
pub(super) fn visible(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\n' | '\t' => out.push(c),
            '\r' => out.push_str("\\r"),
            c if c.is_control() || reorders(c) => {
                out.push_str(&format!("\\u{{{:x}}}", u32::from(c)));
            }
            c => out.push(c),
        }
    }
    out
}

/// The name of a project, for a message.
pub(super) fn shown(path: &Path) -> String {
    one_line(&path.display().to_string())
}

/// [visible] text that cannot start another line or column either.
pub(super) fn one_line(text: &str) -> String {
    visible(text).replace('\n', "\\n").replace('\t', "\\t")
}

/// The marks and embedding, override and isolate controls of bidirectional
/// text.
fn reorders(c: char) -> bool {
    matches!(
        c,
        '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
    )
}

/// Who runs this, as far as [check_home] cares.
#[derive(Clone)]
struct Runner {
    uid: u32,
    /// Who became root to run this, as `sudo`, `doas` or `pkexec` tells.
    invoker: Option<u32>,
    /// `HOME` and whose it is.
    home: Option<(PathBuf, u32)>,
}

impl Runner {
    fn current() -> Self {
        use std::os::unix::fs::MetadataExt;
        #[cfg(test)]
        if let Some(runner) = RUNNER.with_borrow(Clone::clone) {
            return runner;
        }
        let home = std::env::var_os("HOME").map(PathBuf::from);
        Self {
            uid: rustix::process::geteuid().as_raw(),
            invoker: invoker(
                |name| std::env::var(name).ok(),
                || std::fs::read_to_string("/etc/passwd").unwrap_or_default(),
            ),
            home: home
                .filter(|home| home.is_absolute())
                .and_then(|home| Some((home.metadata().ok()?.uid(), home)))
                .map(|(uid, home)| (home, uid)),
        }
    }
}

/// The account that `sudo` and `pkexec` name by its number, and `doas` by its
/// name.
fn invoker(var: impl Fn(&str) -> Option<String>, passwd: impl Fn() -> String) -> Option<u32> {
    ["SUDO_UID", "PKEXEC_UID"]
        .iter()
        .find_map(|name| var(name)?.parse().ok())
        .or_else(|| {
            let user = var("DOAS_USER")?;
            passwd().lines().find_map(|line| {
                let mut fields = line.split(':');
                (fields.next()? == user).then(|| fields.nth(1)?.parse().ok())?
            })
        })
}

#[cfg(test)]
thread_local! {
    /// Another runner for a test, which has only one account.
    static RUNNER: std::cell::RefCell<Option<Runner>> = const { std::cell::RefCell::new(None) };
}

/// Where `path` is or would be, with the links in what exists of it resolved.
fn resolved(path: &Path) -> PathBuf {
    path.ancestors()
        .find_map(|there| {
            let rest = path.strip_prefix(there).ok()?;
            Some(there.canonicalize().ok()?.join(rest))
        })
        .unwrap_or_else(|| path.to_owned())
}

/// Refuse to create a store as root in the home of the account that ran
/// `sudo` or the like, which could not read it. One that is there already
/// says itself whether root can use it. Root in a container, whose home can
/// belong to anyone, is not refused.
fn check_home(store: &TrustStore) -> Result<()> {
    let Runner { uid, invoker, home } = Runner::current();
    let Some((home, owner)) = home else {
        return Ok(());
    };
    if uid != 0
        || owner == 0
        || invoker != Some(owner)
        || store.dir().join("v1").exists()
        || !resolved(store.dir()).starts_with(resolved(&home))
    {
        return Ok(());
    }
    Err(Error::msg(format!(
        "nothing was recorded: this runs as root, and the new trust store {} would be in the home of the account that became root (uid {owner}), \
         which could not read it. Run this as that account, or set JDIX_TRUST_DIR to a directory of root",
        shown(store.dir())
    )))
}

/// Make a change that depends on what is recorded, in one step. A no of the
/// Git repository around `root` counts as well.
pub(super) fn change(store: &TrustStore, root: &Path, change: Change) -> Result<Changed> {
    let (yes, via) = match change {
        Change::Trust | Change::AllowAll | Change::Contents(_) | Change::AllowContents(_) => {
            (true, ANSWER_VIA)
        }
        Change::Allow(_) => (true, VIA),
        _ => (false, ANSWER_VIA),
    };
    // A no works for a directory that is gone.
    let around = match yes {
        true => Some(env_project(root)?).filter(|around| around != root),
        false => None,
    };
    if !matches!(change, Change::Revoke(_)) {
        check_home(store)?;
    }
    let done = store.change(root, around.as_deref(), change, via);
    let done = done.map_err(|err| {
        if !yes {
            return fail(err);
        }
        // It can be the record of the repository.
        let names = |root: &&Path| {
            let file = store.project_file(root).unwrap_or_default();
            let name = file.file_name().unwrap_or_default().to_string_lossy();
            err.to_string().contains(&*name)
        };
        fail_for(around.as_deref().filter(names).unwrap_or(root), err)
    })?;
    match done {
        Outcome::Done(done) => Ok(done),
        Outcome::Declined(root) => Err(Error::msg(ignored(&root))),
        _ => {
            let found = store.answered(root).map_err(|err| fail_for(root, err))?;
            let file = found.as_ref().and_then(|found| found.not_understood());
            Err(Error::msg(match file {
                Some(file) => format!(
                    "jdix can't undo for one grant what it can't read: {}",
                    not_understood(root, file)
                ),
                // Another process replaced it just now.
                None => format!(
                    "the trust record of {} has changed meanwhile: run the command again",
                    shown(root)
                ),
            }))
        }
    }
}

/// Record one grant, as in every release. After [Answer::Revoked] this starts
/// anew, without what was there before. [Answer::Declined] stands, and then
/// this is an error. Returns false when the grant was there already.
fn grant(store: &TrustStore, root: &Path, grant: Grant) -> Result<bool> {
    let done = change(store, root, Change::Allow(grant))?;
    if done.before() == Some(Answer::Revoked) {
        // Not on stdout, which a shell can be reading as code.
        eprintln!(
            "{} is no longer recorded as not trusted; only what is allowed from now on counts",
            shown(root)
        );
    }
    Ok(done.changed())
}

/// Record a grant the user just agreed to, saying when it cannot apply yet.
/// `first` is what has to be trusted for that.
pub(super) fn record(
    store: &TrustStore,
    root: &Path,
    new: Grant,
    first: &[(Named, &str)],
) -> Result<()> {
    grant(store, root, new)?;
    if !first.is_empty() {
        let first: Vec<_> = first.iter().map(|(named, args)| (named, *args)).collect();
        eprintln!(
            "recorded; it applies on later runs once the project is trusted: {}",
            chain(&first)
        );
    }
    Ok(())
}

/// The caches and keys a set of settings asks for, or None when it names
/// none.
pub fn requested_caches(
    substituters: impl IntoIterator<Item = String>,
    keys: impl IntoIterator<Item = String>,
) -> Result<Option<NixConfig>> {
    let substituters: Vec<String> = substituters.into_iter().collect();
    let keys: Vec<String> = keys.into_iter().collect();
    if substituters.is_empty() && keys.is_empty() {
        return Ok(None);
    }
    NixConfig::new(substituters, keys).map(Some).map_err(fail)
}

/// The caches a flake's `nixConfig` asks for.
pub fn flake_caches(settings: &BTreeMap<String, String>) -> Result<Option<NixConfig>> {
    let words = |names: [&str; 2]| -> Vec<String> {
        names
            .iter()
            .filter_map(|name| settings.get(*name))
            .flat_map(|value| value.split_whitespace().map(str::to_owned))
            .collect()
    };
    requested_caches(
        words(["substituters", "extra-substituters"]),
        words(["trusted-public-keys", "extra-trusted-public-keys"]),
    )
}

/// The caches and keys of `requested` that are not among those of the user, or
/// None when all are.
pub fn not_in(
    requested: &NixConfig,
    substituters: &[String],
    keys: &[String],
) -> Result<Option<NixConfig>> {
    let trimmed = |url: &str| url.trim_end_matches('/').to_owned();
    let have: Vec<String> = substituters.iter().map(|url| trimmed(url)).collect();
    let mut urls = requested.substituters().to_vec();
    urls.retain(|url| !have.contains(&trimmed(url)));
    let mut others = requested.trusted_public_keys().to_vec();
    others.retain(|key| !keys.contains(key));
    requested_caches(urls, others)
}

/// For a warning about caches and keys that are left out: the variables, which
/// no project can set, that allow the `missing` ones without a grant.
pub fn variables(missing: &NixConfig) -> Result<String> {
    let (Some(missing), _) = certain(missing)? else {
        return Ok(String::new());
    };
    const URLS: &str = "JDIX_EXTRA_SUBSTITUTERS";
    let mut lines = String::new();
    let mut hidden = false;
    for (name, values) in [
        (URLS, missing.substituters()),
        (
            "JDIX_EXTRA_TRUSTED_PUBLIC_KEYS",
            missing.trusted_public_keys(),
        ),
    ] {
        // The variables are lists with commas.
        if values.iter().any(|value| value.contains(',')) {
            return Ok(String::new());
        }
        // Any other would stop every command.
        let usable = |value: &&String| match name {
            URLS => value.starts_with("https://") || value.starts_with("file://"),
            _ => jdix_store::Client::with_keys(&[value]).is_ok(),
        };
        let mut shown = Vec::new();
        for value in values.iter().filter(usable) {
            let public = match name {
                URLS => url_to_approve(value)?,
                _ => value.clone(),
            };
            hidden |= public != *value;
            shown.push(public);
        }
        if !shown.is_empty() {
            lines += &format!("\n  {name}={}", shell_word(&shown.join(",")));
        }
    }
    if hidden {
        lines += "\n  (*** is a part that is not shown, since it can be a password)";
    }
    if lines.is_empty() {
        return Ok(lines);
    }
    Ok(format!(
        "\nTo allow them for every project instead, such as in CI, add them to these variables. \
         Whoever holds the private part of a key can then supply packages for everything that you \
         or the job build:{lines}"
    ))
}

/// The part of `requested` that a question can name: without the caches whose
/// host is not certain, or None when nothing is left. The errors name those, without
/// secrets but with any control characters.
pub fn certain(requested: &NixConfig) -> Result<(Option<NixConfig>, Vec<Error>)> {
    let mut errors = Vec::new();
    let mut substituters = requested.substituters().to_vec();
    substituters.retain(|url| match url_to_approve(url) {
        Ok(_) => true,
        Err(err) => {
            errors.push(err.into());
            false
        }
    });
    let keys = requested.trusted_public_keys().to_vec();
    Ok((requested_caches(substituters, keys)?, errors))
}

/// Warn that `what` is ignored. Its URLs have lost their secrets already, and
/// to look for them again would hide a host with escaped characters.
fn ignoring(what: &str) {
    jdix_ui::progress::eprintln(&visible(&format!("warning: ignoring {what}")));
}

/// The caches and keys of `requested` that the project's grants already cover,
/// without prompting: all of them, or the [certain] ones.
pub fn caches_granted(root: &Path, requested: &NixConfig) -> Result<Option<NixConfig>> {
    // Without a place for grants, there are none.
    let Some(store) = store_if_any()? else {
        return Ok(None);
    };
    let standing = standing(&store, root)?;
    let (caches, _) = certain(requested)?;
    Ok(granted(&standing, requested, caches.as_ref()).cloned())
}

fn granted<'a>(
    standing: &Standing,
    requested: &'a NixConfig,
    certain: Option<&'a NixConfig>,
) -> Option<&'a NixConfig> {
    let grants = standing.grants()?;
    // An earlier release could grant all of them.
    [Some(requested), certain]
        .into_iter()
        .flatten()
        .find(|set| grants.nix_config(set).is_some())
}

/// The caches and keys of `requested` that may be used, or None. On a
/// terminal, ask about those that no grant covers, and `y` records a grant
/// pinned to exactly the set shown. A cache whose host is not certain is left
/// out with a warning. `what` names who asks, as in "flake 'path:/src'". The
/// flake is in `flake` of the source `root`, `.` for the top, and the file that
/// asks in `dir`.
pub fn caches_allowed(
    root: &Path,
    flake: &str,
    dir: &Path,
    what: &str,
    requested: &NixConfig,
) -> Result<Option<NixConfig>> {
    let prompter = super::prompter();
    let mut ask = |list: &str| -> Result<bool> {
        eprint!("{list}");
        let answer = prompter.confirm_trust("Allow them for this project?", false)?;
        Ok(answer.is_yes())
    };
    let ask: Option<Ask> = if prompter.can_ask() {
        Some(&mut ask)
    } else {
        None
    };
    caches_allowed_in(&store()?, (root, flake, dir), what, requested, ask)
}

type Ask<'a> = &'a mut dyn FnMut(&str) -> Result<bool>;

fn caches_allowed_in(
    store: &TrustStore,
    (root, flake, dir): (&Path, &str, &Path),
    what: &str,
    requested: &NixConfig,
    ask: Option<Ask>,
) -> Result<Option<NixConfig>> {
    let standing = standing(store, root)?;
    let (certain, errors) = certain(requested)?;
    let granted = granted(&standing, requested, certain.as_ref());
    if granted == Some(requested) {
        return Ok(granted.cloned());
    }
    for err in errors {
        ignoring(&format!("a cache of {what}: {err}"));
    }
    if granted.is_some() {
        return Ok(granted.cloned());
    }
    let ask = ask.filter(|_| standing.lasting().is_none());
    let (Some(certain), Some(ask)) = (certain, ask) else {
        if let Some(foreign) = foreign_in(root, dir) {
            super::warn(&format!(
                "{foreign}, and {} asks for caches or keys",
                visible(what)
            ));
        }
        return Ok(None);
    };
    let list = reviewed(&certain)?;
    let foreign = foreign_in(root, dir).map_or_else(String::new, |foreign| foreign + "\n");
    if !ask(&visible(&format!(
        "{what} asks to use these caches and keys:\n{list}\n{foreign}"
    )))? {
        return Ok(None);
    }
    let grant = Grant::NixConfig(certain.clone());
    let named = Named::source(root, flake, false);
    record(store, root, grant, &standing.first(&named))?;
    Ok(Some(certain))
}

/// The caches and keys of a question, one on each line. Each cache is shown
/// with the host that is asked. One whose host is not certain is an error, so
/// that nobody allows another one than they read.
fn reviewed(requested: &NixConfig) -> Result<String> {
    let mut lines = Vec::new();
    let mut hidden = false;
    for url in requested.substituters() {
        let shown = url_to_approve(url)?;
        hidden |= shown != *url;
        lines.push(format!("  substituter {shown}"));
    }
    for key in requested.trusted_public_keys() {
        lines.push(format!("  trusted-public-key {key}"));
    }
    if hidden {
        lines.push("  (*** is a part that is not shown, since it can be a password)".into());
    }
    Ok(lines.join("\n"))
}

/// The hook command a refusal names, for a capture that has a hook.
fn hook_grant(captured: &Captured) -> Result<Option<(PathBuf, Grant)>> {
    let Some(hook) = captured.shell_hook() else {
        return Ok(None);
    };
    let origin = captured
        .origin
        .as_ref()
        .ok_or_else(|| Error::msg("the dev shell has no project to check its shellHook against"))?;
    let grant = Grant::hook(
        &origin.flake,
        &origin.attribute,
        &trust::sha256_hex(hook.as_bytes()),
    )
    .map_err(fail)?;
    Ok(Some((origin.root.clone(), grant)))
}

/// Whether a grant that is pinned to this exact `shellHook` counts.
pub(super) fn hook_granted(store: &TrustStore, captured: &Captured) -> Result<bool> {
    let Some((root, grant)) = hook_grant(captured)? else {
        return Ok(false);
    };
    let Grant::Hook {
        flake,
        attribute,
        sha256,
    } = &grant
    else {
        unreachable!("hook_grant returns a hook grant")
    };
    let standing = standing(store, &root)?;
    let grants = standing.grants();
    Ok(grants.is_some_and(|grants| grants.hook(flake, attribute, sha256).is_some()))
}

/// Ask whether to run the `shellHook` of a flake that is no local project, for
/// strict trust. Nothing is recorded.
pub(super) fn hook_once(captured: &Captured) -> Result<bool> {
    let Some(hook) = captured.shell_hook() else {
        return Ok(false);
    };
    if super::asks_about_code() {
        eprintln!(
            "This dev shell has a shellHook with no local project:\n{}\n",
            visible(hook.trim_end())
        );
        if super::prompter()
            .confirm_trust("Run this shellHook once?", false)?
            .is_yes()
        {
            return Ok(true);
        }
    }
    Err(Error::msg(
        "not running the shellHook: strict trust is on, and this dev shell has no local project to grant trust to",
    ))
}

/// The project whose `env:` grants count for the source at `root`. A `path:`
/// flake inside a Git worktree has its own directory as root, but variables are
/// allowed for the whole worktree. Outside one, the root may have no
/// `flake.nix` itself, and a project around it is not the same project.
pub(super) fn env_project(root: &Path) -> Result<PathBuf> {
    let project = source::project_root(root)?;
    Ok(if project.join(".git").exists() {
        project
    } else {
        root.to_owned()
    })
}

/// Refuse an `env:` grant for a source whose variables are allowed elsewhere:
/// nothing would read it.
fn check_env_project(store: &TrustStore, root: &Path, grant: &Grant) -> Result<()> {
    let project = env_project(root)?;
    if project == root {
        return Ok(());
    }
    let named = Named::path(&project);
    let first = standing(store, &project)?.first(&named);
    Err(Error::msg(format!(
        "{grant} cannot be allowed for {} alone: it belongs to the Git repository {}. Allow it for the whole repository with:\n  {}",
        shown(root),
        shown(&project),
        allow_command_for(&named, grant, &first)
    )))
}

/// Name the variables that are allowed for the source at `root` by the grants
/// of the Git repository around it, all or only `name`, and the command that
/// revokes them. A revoke for the source alone does not touch them.
fn still_allowed(store: &TrustStore, root: &Path, name: Option<&str>) -> Result<()> {
    let project = env_project(root)?;
    if project == root {
        return Ok(());
    }
    let standing = standing_of(store, root, project.clone())?;
    let Some(grants) = standing.grants() else {
        return Ok(());
    };
    let mut names = grants.env_names();
    let wanted = name.map(Grant::env).transpose().map_err(fail)?;
    names.retain(|allowed| {
        wanted
            .as_ref()
            .is_none_or(|wanted| Grant::env(allowed).is_ok_and(|grant| wanted.same_pin(&grant)))
    });
    if names.is_empty() {
        return Ok(());
    }
    let Named { cd, word } = Named::path(&project);
    let revoke: String = names
        .iter()
        .map(|name| format!(" --revoke {}", shell_word(&format!("env:{name}"))))
        .collect();
    println!(
        "still allowed for {} by the grants of the Git repository {}: {}. Revoke it for the whole repository with:\n  {cd}jdix trust{revoke} {word}",
        shown(root),
        shown(&project),
        names.join(", "),
    );
    Ok(())
}

/// The kind that the word after `--show` names. Any other word is a path.
pub(super) fn shown_kind(word: &str) -> Option<BareKind> {
    match AllowRequest::parse(word) {
        Ok(AllowRequest::Bare(kind)) => Some(kind),
        _ => None,
    }
}

/// The kind `--show` names, and the project path. A word after `--show`
/// that is not a kind is the path, so `--show <path>` still lists grants.
fn show_args(
    show: Option<Option<String>>,
    path: Option<PathBuf>,
) -> Result<(bool, Option<BareKind>, Option<PathBuf>)> {
    let Some(word) = show else {
        return Ok((false, None, path));
    };
    let Some(word) = word else {
        return Ok((true, None, path));
    };
    match shown_kind(&word) {
        Some(kind) => Ok((true, Some(kind), path)),
        None if path.is_none() => Ok((true, None, Some(PathBuf::from(word)))),
        None => Err(Error::Usage(format!(
            "--show takes hook, nix-config or go-proxy, not '{word}'"
        ))),
    }
}

/// Make the error of [Project::find] safe to show, since it can repeat the
/// reference. If that is also the name of a directory, add the way out.
fn directory_hint(path: &Path, err: Error) -> Error {
    let err = match err {
        Error::Msg(text) => Error::Msg(one_line(&text)),
        Error::Unsupported(text) => Error::Unsupported(one_line(&text)),
        err => err,
    };
    let name = path.display().to_string();
    let reference = name.contains('?')
        || ["path:", "git+file:", "~"]
            .iter()
            .any(|prefix| name.starts_with(prefix));
    if !reference || !path.is_dir() {
        return err;
    }
    let hint = format!(
        "'{}' is read as a flake reference; to use the directory with that name, go into it and run 'jdix trust .'",
        one_line(&name)
    );
    match err {
        Error::Unsupported(what) => Error::Unsupported(format!("{what}\n{hint}")),
        err => Error::msg(format!("{err}\n{hint}")),
    }
}

/// The recorded projects that `path` can mean although it's no directory now:
/// as typed, or below the real path of what is left of it.
fn gone(store: &TrustStore, path: &Path) -> Result<Vec<PathBuf>> {
    let path = path
        .to_str()
        .and_then(|text| text.strip_prefix("path:"))
        .map_or(path, Path::new);
    if path.is_dir() {
        return Ok(Vec::new());
    }
    let typed: PathBuf = std::path::absolute(path)?.components().collect();
    let mut roots = Vec::new();
    for there in typed.ancestors() {
        if let (Ok(real), Ok(rest)) = (there.canonicalize(), typed.strip_prefix(there)) {
            roots.push(real.join(rest).components().collect());
            break;
        }
    }
    if !roots.contains(&typed) {
        roots.push(typed);
    }
    // A record that can't be read is one, too.
    roots.retain(|root: &PathBuf| {
        store
            .project_file(root)
            .is_ok_and(|file| file.exists() || !matches!(store.answer(root), Ok(None)))
    });
    Ok(roots)
}

/// What a declined project can't do in this version, and what it still can.
const IGNORE_STOPS: &str = "jdix doesn't run its code, use its caches or send its Go module names, also not in CI, and doesn't ask about any of this. 'jdix env' and 'jdix x' leave out variables that carry code, but keep its PATH: 'jdix x -- CMD' can start a CMD of the project. It does not stop 'jdix build' and 'jdix eval', which run nothing of it outside of the sandbox, or caches with --accept-flake-config";

/// Record a no, which takes every grant along.
fn refuse(store: &TrustStore, root: &Path, answer: Answer) -> Result<()> {
    let name = shown(root);
    let none = |root: &Path| matches!((store.answer(root), store.show(root)), (Ok(None), Ok(None)));
    let nothing = || none(root);
    let declined = answer == Answer::Declined;
    let nothing_before = nothing();
    let new = match declined {
        true => Change::Ignore,
        false => Change::Untrust,
    };
    match change(store, root, new) {
        Ok(done) => refused(root, &done, declined),
        // Nothing of its own, but what the repository around it has counts, too.
        Err(err)
            if nothing_before
                && nothing()
                && let Some(around) = env_project(root)
                    .ok()
                    .filter(|around| around != root && !none(around))
                && !matches!(
                    store.answer(&around),
                    Ok(Some(Answer::Declined | Answer::Revoked))
                ) =>
        {
            let what = if declined { "ignored" } else { "not trusted" };
            let counts = match store.answer(&around) {
                Ok(Some(Answer::Trusted)) => "the yes to",
                _ => "what may be allowed for",
            };
            return Err(Error::msg(format!(
                "could not record that {name} is {what}, and {counts} the Git repository {} around it still counts: {err}",
                shown(&around)
            )));
        }
        // As in every release, there is nothing to take back. That also goes
        // for a home that can't be written.
        Err(err) if !declined && nothing_before && nothing() => {
            println!("{name} had no grants");
            eprintln!("warning: could not record that {name} is not trusted: {err}");
        }
        Err(err) if nothing_before && nothing() => {
            return Err(Error::msg(format!(
                "could not record that {name} is ignored: {err}"
            )));
        }
        Err(err) => {
            let what = if declined { "ignored" } else { "not trusted" };
            let now = match store.answer(root) {
                Ok(Some(Answer::Declined)) => "its record now says that it is ignored",
                Ok(Some(Answer::Revoked)) => "its record now says that it is not trusted",
                _ => "an earlier yes may still stand",
            };
            return Err(Error::msg(format!(
                "could not record that {name} is {what}, and {now}: {err}"
            )));
        }
    }
    Ok(())
}

/// Say what a no did.
fn refused(root: &Path, done: &Changed, declined: bool) {
    let name = shown(root);
    if done.had_grants() {
        println!("removed every grant for {name}");
    } else {
        println!("{name} had no grants");
    }
    match declined {
        true if done.changed() => println!("ignoring {name}: {IGNORE_STOPS}. {}", end_ignore(root)),
        true => println!("{name} was ignored already"),
        false if done.before() == Some(Answer::Declined) => {
            println!("{name} is no longer ignored, but still not trusted");
        }
        false if done.changed() => {
            println!("recorded that {name} is not trusted");
            if !strict::is_on() {
                println!(
                    "A command that you type there, such as 'jdix dev', trusts it again, and in CI it is trusted for each run. To ignore it for good, run:\n  {}",
                    Named::path(root).trust("--ignore ")
                );
            }
        }
        false => println!("{name} was recorded as not trusted already"),
    }
}

/// Record the yes of plain `jdix trust`. As in every release, grants recorded
/// before count from now on, but not after a no.
fn trust_project(store: &TrustStore, root: &Path) -> Result<()> {
    if change(store, root, Change::Trust)?.changed() {
        println!("trusted {}", shown(root));
        println!("{STILL_NEEDED}");
    } else {
        println!("{} was already trusted", shown(root));
    }
    Ok(())
}

/// What a yes doesn't cover in this version.
const STILL_NEEDED: &str = "caches still need a grant, which jdix names when it needs one";

/// Fail early if single grants can't be recorded for the source at `root`,
/// since it or the Git repository around it is ignored. [grant] makes sure.
fn check_ignored(store: &TrustStore, root: &Path) -> Result<()> {
    match refusals(store, root)?.iter().find(|no| no.declined) {
        Some(no) => Err(Error::msg(ignored(&no.root))),
        None => Ok(()),
    }
}

/// Say when what was just allowed for the source at `root` doesn't count,
/// because the Git repository around it isn't trusted.
fn repository_refuses(store: &TrustStore, root: &Path) -> Result<()> {
    if let Some(no) = refusals(store, root)?.iter().find(|no| no.root != root) {
        let named = Named::path(&no.root);
        let untrust = (&named, "--untrust ");
        let (what, command) = match strict::is_on() {
            // This trusts none of the repository's code.
            true if no.declined || no.unclear.is_some() => (
                "Let what you allow count with",
                chain(&[untrust, (&named, base_args())]),
            ),
            true => ("Let what you allow count with", named.trust(base_args())),
            false if no.unclear.is_some() => ("Trust that with", chain(&[untrust, (&named, "")])),
            false => ("Trust that with", named.trust("")),
        };
        println!(
            "it does not count yet: the Git repository {} around it is not trusted. {what}:\n  {command}",
            shown(&no.root),
        );
    }
    Ok(())
}

pub fn trust(ctx: &Context, cmd: Trust) -> Result<()> {
    let (show, kind, path) = show_args(cmd.show, cmd.path)?;
    let path = path.as_deref().unwrap_or(Path::new("."));
    let changes = !cmd.allow.is_empty() || !cmd.revoke.is_empty();
    for (flag, given, other) in [
        ("--untrust", cmd.untrust, cmd.ignore),
        ("--ignore", cmd.ignore, cmd.untrust),
    ] {
        if given && (changes || show || other || cmd.attribute.is_some()) {
            return Err(Error::Usage(format!(
                "{flag} cannot be combined with other flags"
            )));
        }
    }
    if cmd.attribute.is_some() {
        if changes || show {
            return Err(Error::Usage(
                "--attribute cannot be combined with other flags".into(),
            ));
        }
        strict::known(ctx)?;
        if !ctx.config.strict_trust {
            return Err(Error::Usage(
                "--attribute needs strict-trust; without it, a yes covers the whole project".into(),
            ));
        }
    }
    if cmd.digest.is_some() && cmd.attribute.is_none() {
        return Err(Error::Usage("--digest needs --attribute".into()));
    }
    let store = store()?;
    let no = match (cmd.untrust, cmd.ignore) {
        (true, _) => Some(Answer::Revoked),
        (_, true) => Some(Answer::Declined),
        _ => None,
    };
    let found = Project::find(path);
    let settled = no.is_some() || (show && !changes && kind.is_none());
    // Without a slash at the end, which some systems accept after a file.
    let there = path.components().collect::<PathBuf>().exists();
    if settled && (found.is_err() || there) {
        let gone = gone(&store, path)?;
        for root in &gone {
            match no {
                Some(no) => refuse(&store, root, no)?,
                None => list(&store, root, true)?,
            }
        }
        if !gone.is_empty() {
            return Ok(());
        }
    }
    let project = found.map_err(|err| directory_hint(path, err))?;
    let root = project.root.clone();
    if let Some(no) = no {
        return refuse(&store, &root, no);
    }
    if !changes && !show {
        strict::known(ctx)?;
    }
    if !changes && !show && ctx.config.strict_trust {
        let flake = project.flake(&project.start);
        let attribute = cmd.attribute.as_deref();
        if strict::trust_now(
            ctx,
            &store,
            (&root, &flake),
            attribute,
            cmd.digest.as_deref(),
            project.source,
        )? {
            repository_refuses(&store, &root)?;
        }
        return Ok(());
    }
    if !changes && !show {
        trust_project(&store, &root)?;
        return repository_refuses(&store, &root);
    }
    if !cmd.allow.is_empty() {
        check_ignored(&store, &root)?;
        check_home(&store)?;
    }
    // Before anything is changed.
    for arg in &cmd.allow {
        if let Ok(AllowRequest::Grant(grant @ Grant::Env { .. })) = AllowRequest::parse(arg) {
            check_env_project(&store, &root, &grant)?;
        }
    }
    for arg in &cmd.revoke {
        let revoke = Revoke::parse(arg).map_err(fail)?;
        let done = change(&store, &root, Change::Revoke(revoke.clone()))?;
        let yes = matches!(done.before(), Some(Answer::Trusted | Answer::ContentsOnly));
        let all = yes && revoke == Revoke::Grant(Grant::Project);
        if all {
            refused(&root, &done, false);
        }
        println!("revoked {} grant(s) matching {arg}", done.removed());
        if all {
            continue;
        }
        if yes && !of_caches(&revoke) {
            println!(
                "{} is still trusted; to take that back, run:\n  {}",
                shown(&root),
                Named::path(&root).trust("--untrust ")
            );
        }
        match &revoke {
            Revoke::Grant(Grant::Env { name }) => still_allowed(&store, &root, Some(name))?,
            Revoke::Grant(Grant::Project) => still_allowed(&store, &root, None)?,
            _ => {}
        }
    }
    for arg in &cmd.allow {
        let grant = match AllowRequest::parse(arg).map_err(fail)? {
            AllowRequest::Grant(grant) => check_pin(ctx, &project, grant)?,
            AllowRequest::NixConfig { digest } => {
                let sets = current_caches(ctx, &project)?;
                // The digest of a set with caches that can't be used is from
                // an earlier release. Only the others are granted.
                let pinned = sets
                    .iter()
                    .find(|(all, certain)| [all.digest(), certain.digest()].contains(&digest));
                match pinned {
                    Some((_, certain)) => {
                        certain.grant_for_digest(&certain.digest()).map_err(fail)?
                    }
                    None => {
                        return Err(Error::msg(format!(
                            "nix-config=sha256:{digest} is not what {} asks for now{}",
                            shown(&root),
                            sets.iter()
                                .map(|(_, certain)| format!(
                                    "\n  current: nix-config=sha256:{}",
                                    certain.digest()
                                ))
                                .collect::<String>()
                        )));
                    }
                }
            }
            AllowRequest::Bare(BareKind::GoProxy) => {
                confirms()?;
                let grants = go_proxy::review(
                    &go_cache(ctx)?,
                    &root,
                    &project.start,
                    &go_proxy::user_settings,
                )?;
                if grants.is_empty() {
                    println!("nothing allowed for {arg}");
                }
                for grant in grants {
                    allow(&store, &root, grant)?;
                }
                continue;
            }
            AllowRequest::Bare(kind) => match bare(ctx, &project, kind)? {
                Some(grant) => grant,
                None => {
                    println!("nothing allowed for {arg}");
                    continue;
                }
            },
        };
        allow(&store, &root, grant)?;
    }
    if !cmd.allow.is_empty() {
        repository_refuses(&store, &root)?;
        let needless = |arg: &str| go_proxy::needless(arg, &go_proxy::user_settings);
        if let Some(text) = deprecated(&cmd.allow, ctx.config.strict_trust, &needless) {
            ctx.warn(&text);
        }
    }
    if show {
        list(&store, &root, false)?;
        still_allowed(&store, &root, None)?;
    }
    if let Some(kind) = kind {
        for (text, grant) in current(ctx, &project, kind)? {
            println!("{text}\ncurrent: {grant}");
        }
    }
    Ok(())
}

/// One warning about the grants of `--allow` that a yes to the project, or
/// nothing at all, replaces. Those for caches, for private Go modules and for
/// `project` alone have no replacement.
fn deprecated(allow: &[String], strict: bool, needless: &dyn Fn(&str) -> bool) -> Option<String> {
    let mut text = Vec::new();
    // The `project` grant has none of these prefixes.
    if allow
        .iter()
        .any(|arg| ["hook", "env:"].iter().any(|kind| arg.starts_with(kind)))
    {
        text.push("'--allow' is deprecated for hooks and variables: 'jdix trust' covers them now");
        if strict {
            text.push("strict trust is on, so hook and env: grants do not count");
        }
    }
    if allow.iter().any(|arg| needless(arg)) {
        text.push(go_proxy::NEEDLESS);
    }
    (!text.is_empty()).then(|| text.join(". "))
}

/// Say what else plain `jdix trust` can do when strict trust is on and there is
/// no default dev shell to trust.
pub(super) fn strict_hint(attribute: &str, err: Error) -> Error {
    match (attribute, err) {
        ("", Error::Msg(text)) => Error::Msg(format!(
            "strict trust is on, so this trusts the current code of the default dev shell: {text}\nName something else with --attribute, or use '--allow project' if only caches or private Go modules need it"
        )),
        (_, err) => err,
    }
}

/// Whether `revoke` is about caches, which no yes to a project covers.
fn of_caches(revoke: &Revoke) -> bool {
    matches!(
        revoke,
        Revoke::AllNixConfig | Revoke::NixConfig { .. } | Revoke::Grant(Grant::NixConfig(_))
    )
}

fn allow(store: &TrustStore, root: &Path, new: Grant) -> Result<()> {
    let text = visible(&new.to_string());
    if grant(store, root, new)? {
        println!("allowed {text} for {}", shown(root));
    } else {
        println!("{text} was already allowed for {}", shown(root));
    }
    Ok(())
}

/// The answer for a project, its grants and the store. A project that is
/// `gone` has no repository around it.
fn list(store: &TrustStore, root: &Path, gone: bool) -> Result<()> {
    let answered = store.answered(root).map_err(fail)?;
    let answer = answered.as_ref().map(|answered| answered.answer());
    let refused = !matches!(answer, None | Some(Answer::Trusted | Answer::ContentsOnly));
    let mut damaged = None;
    let grants = match store.show(root).map_err(fail) {
        // Beside a no it doesn't matter what else is there.
        Err(err) if refused => {
            damaged = Some(err);
            None
        }
        grants => grants?,
    };
    match &grants {
        None if damaged.is_some() => println!("{}", shown(root)),
        Some(_) => println!("{}", shown(root)),
        None => println!("{} has no grants", shown(root)),
    }
    let what = match answer {
        None => "no answer for the whole project",
        Some(Answer::Trusted) => "trusted",
        Some(Answer::ContentsOnly) => "trusted only with exact contents",
        Some(Answer::Declined) => "ignored: no grant counts, and jdix doesn't ask",
        Some(_) => "not trusted: a yes was taken back, or the record is not understood",
    };
    let mut line = format!("  answer: {what}");
    if let Some((granted, via)) = answered.as_ref().and_then(|a| a.granted().zip(a.via())) {
        line += &format!("  recorded {granted} via {via}");
    }
    println!("{}", one_line(&line));
    if answer == Some(Answer::Trusted) {
        println!("  ({STILL_NEEDED})");
    }
    if !gone {
        for no in refusals(store, root)?.iter().filter(|no| no.root != *root) {
            println!(
                "  (the Git repository {} around it is {}, so nothing here counts)",
                shown(&no.root),
                if no.declined {
                    "ignored"
                } else {
                    "not trusted"
                }
            );
        }
    }
    if let Some(err) = damaged {
        let line = format!("  (its grants can't be read, and don't count anyway: {err})");
        println!("{}", one_line(&line));
    }
    if let Some(grants) = &grants {
        // `trust` is the answer above.
        let entries = grants.entries().iter().filter(|e| e.kind() != "trust");
        if refused {
            println!("  (nothing below counts)");
        } else if grants.project().is_none() && entries.clone().next().is_some() {
            println!("  (not trusted: these grants apply once 'project' is allowed)");
        }
        for entry in entries {
            println!("{}", one_line(&entry_line(entry)));
        }
    }
    println!("  store: {}", shown(store.dir()));
    Ok(())
}

fn entry_line(entry: &trust::Entry) -> String {
    let text = |key: &str| entry.raw().get(key).and_then(|value| value.as_str());
    let mut line = match (entry.grant(), entry.kind()) {
        (Some(grant), _) => format!("  {grant}"),
        (None, "contents") => format!(
            "  contents:{}#{}=sha256:{}",
            text("flake").unwrap_or("?"),
            text("attribute").unwrap_or("?"),
            text("sha256").unwrap_or("?")
        ),
        (None, kind) => format!("  {kind} (unknown to jdix)"),
    };
    if let Some(granted) = entry.granted() {
        line += &format!("  granted {granted}");
    }
    if let Some(via) = entry.via() {
        line += &format!(" via {via}");
    }
    line
}

/// Refuse a pinned grant whose pin is not the current artifact's. A hook
/// grant comes back as the hook check names it, with a short attribute
/// such as `default` expanded.
fn check_pin(ctx: &Context, project: &Project, grant: Grant) -> Result<Grant> {
    let root = &project.root;
    match &grant {
        Grant::Hook {
            flake,
            attribute,
            sha256,
        } => {
            let dir = if flake == "." {
                root.to_owned()
            } else {
                root.join(flake)
            };
            pinned_hook(current_hook(ctx, project, &dir, attribute)?, sha256)
                .map_err(|err| Error::msg(format!("{flake}#{attribute}: {err}")))
        }
        Grant::GoProxySum { .. } => {
            go_proxy::check_sum(
                &go_cache(ctx)?,
                root,
                &project.start,
                &grant,
                &go_proxy::user_settings,
            )?;
            Ok(grant)
        }
        _ => Ok(grant),
    }
}

/// Who confirms a bare grant.
fn confirms() -> Result<jdix_ui::prompt::Prompter> {
    let prompter = super::prompter();
    if !prompter.can_ask() {
        return Err(Error::msg(
            "a bare grant needs a terminal to confirm it; pass the pinned form instead",
        ));
    }
    Ok(prompter)
}

fn go_cache(ctx: &Context) -> Result<PathBuf> {
    dirs::cache_from(ctx.config.cache_dir.as_deref())
}

/// Show the current artifact of a bare kind and pin it after `y`. The grant
/// is built from the very artifact shown.
fn bare(ctx: &Context, project: &Project, kind: BareKind) -> Result<Option<Grant>> {
    let prompter = confirms()?;
    let mut current = current(ctx, project, kind)?;
    if current.len() > 1 {
        return Err(Error::msg(
            "the flake and jdix.toml ask for different caches; allow one with nix-config=sha256:<digest>",
        ));
    }
    let (text, grant) = current.remove(0);
    eprintln!("{text}\n");
    let answer = prompter.confirm_trust(&format!("Allow {grant}?"), false)?;
    Ok(answer.is_yes().then_some(grant))
}

/// The current artifacts of a kind for the project at `start`, each as the
/// text to review and the grant that pins it. Never empty.
fn current(ctx: &Context, project: &Project, kind: BareKind) -> Result<Vec<(String, Grant)>> {
    let Project { root, start, .. } = project;
    Ok(match kind {
        BareKind::Hook => {
            let Some((grant, hook)) = current_hook(ctx, project, start, "")? else {
                return Err(Error::msg(format!(
                    "the default dev shell of {} has no shellHook",
                    start.display()
                )));
            };
            vec![(visible(hook.trim_end()), grant)]
        }
        BareKind::NixConfig => {
            let mut sets = current_caches(ctx, project)?;
            sets.dedup_by(|a, b| a.1 == b.1);
            sets.into_iter()
                .map(|(_, set)| Ok((visible(&reviewed(&set)?), Grant::NixConfig(set))))
                .collect::<Result<_>>()?
        }
        BareKind::GoProxy => go_proxy::current(
            &go_cache(ctx)?,
            root,
            &project.start,
            &go_proxy::user_settings,
        )?,
    })
}

/// The hook of `attribute` (empty for the default shell) in the flake in
/// `dir`, which is passed as a path: a `#` in it is not an attribute. With
/// the grant that pins that same text. A shell of another project is refused,
/// since its grant would be recorded under the project's root.
fn current_hook(
    ctx: &Context,
    project: &Project,
    dir: &Path,
    attribute: &str,
) -> Result<Option<(Grant, String)>> {
    let root = &project.root;
    let session = ctx.session()?;
    let captured = devenv::capture_flake_available(&session, &project.flake(dir), attribute)?;
    let target = if attribute.is_empty() {
        dir.display().to_string()
    } else {
        format!("{}#{attribute}", dir.display())
    };
    let Some((origin, grant)) = hook_grant(&captured)? else {
        return Ok(None);
    };
    if origin != *root {
        return Err(Error::msg(format!(
            "{target} belongs to the project {}, not {}",
            origin.display(),
            root.display()
        )));
    }
    let hook = captured.shell_hook().unwrap_or_default().to_owned();
    Ok(Some((grant, hook)))
}

/// The grant for the current hook when its text has pin `sha256`.
fn pinned_hook(current: Option<(Grant, String)>, sha256: &str) -> Result<Grant> {
    let Some((grant, hook)) = current else {
        return Err(Error::msg("there is no shellHook to allow"));
    };
    let actual = trust::sha256_hex(hook.as_bytes());
    if actual != sha256 {
        return Err(fail(trust::Error::PinMismatch {
            expected: sha256.to_owned(),
            actual,
        }));
    }
    Ok(grant)
}

/// The cache sets the project asks for: the `nixConfig` of the flake at
/// or above `start`, and the nearest project configuration file requesting
/// caches at or above it, both within `root`. Each comes with its [certain]
/// part, and with a warning for each cache that is not in it.
fn current_caches(ctx: &Context, project: &Project) -> Result<Vec<(NixConfig, NixConfig)>> {
    let Project { root, start, .. } = project;
    let mut sets = Vec::new();
    let within = || start.ancestors().take_while(|dir| dir.starts_with(root));
    if within().any(|dir| dir.join("flake.nix").is_file()) {
        let flake = source::open(&ctx.report(), false, &project.flake(start))?;
        sets.extend(flake_caches(&nix_config::read(&flake))?);
    }
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from);
    let mut elsewhere = None;
    for dir in within() {
        // The settings of a file are allowed for its project, which can be one
        // around a `path:` source.
        let owner = source::project_root(dir)?;
        for rel in super::settings::PROJECT_FILENAMES.iter().rev() {
            if super::settings::is_home_dotconfig_entry(dir, rel, home.as_deref()) {
                continue;
            }
            let file = dir.join(rel);
            if !file.is_file() {
                continue;
            }
            let (substituters, keys) = super::settings::read_project_caches(&file)?;
            match requested_caches(substituters, keys)? {
                Some(requested) if owner == *root => sets.push(requested),
                Some(requested) => elsewhere = Some((file, dir, owner.clone(), requested)),
                None => {}
            }
        }
    }
    sets.dedup();
    if sets.is_empty()
        && let Some((file, dir, owner, requested)) = elsewhere
    {
        return Err(Error::msg(format!(
            "the caches and keys in {} belong to the project {}. Allow them for that project with:\n  {}",
            file.display(),
            owner.display(),
            allow_command(&owner, dir, &Grant::NixConfig(requested))?
        )));
    }
    if sets.is_empty() {
        return Err(Error::msg(format!(
            "{} asks for no caches or keys",
            root.display()
        )));
    }
    let mut pairs: Vec<(NixConfig, NixConfig)> = Vec::new();
    for set in sets {
        let (certain, errors) = certain(&set)?;
        for err in errors {
            ignoring(&format!("a cache: {err}"));
        }
        pairs.extend(certain.map(|certain| (set, certain)));
    }
    if pairs.is_empty() {
        return Err(Error::msg(format!(
            "{} asks for no cache that can be allowed",
            root.display()
        )));
    }
    Ok(pairs)
}

#[cfg(test)]
mod tests {
    use super::super::decide;
    use super::*;

    #[test]
    fn allow_commands_quote_and_trust_the_project_first() {
        let _watchdog = crate::app::watchdog::Watchdog::start();
        let grant = Grant::hook(".", "devShells.x86_64-linux.default", &"a".repeat(64)).unwrap();
        let named = Named::path(Path::new("/src/my proj"));
        assert_eq!(
            allow_command_for(&named, &grant, &[(named.clone(), "")]),
            format!(
                "jdix trust '/src/my proj' && jdix trust --allow 'hook:.#devShells.x86_64-linux.default=sha256:{}' '/src/my proj'",
                "a".repeat(64)
            )
        );
        assert_eq!(
            allow_command_for(&Named::path(Path::new("/src/p")), &Grant::Project, &[]),
            "jdix trust --allow project /src/p"
        );
        // Such a path needs `cd`, once for each directory.
        let odd = Named::path(Path::new("/src/a?b=c"));
        let first = [(Named::path(Path::new("/src")), ""), (odd.clone(), "")];
        assert_eq!(
            allow_command_for(&odd, &Grant::Project, &first),
            "jdix trust /src && cd '/src/a?b=c' && jdix trust . && jdix trust --allow project ."
        );
    }

    #[test]
    fn only_what_was_replaced_is_deprecated() {
        let warning = |allow: &[&str], strict| {
            let allow: Vec<_> = allow.iter().map(|arg| arg.to_string()).collect();
            deprecated(&allow, strict, &|arg| arg == "go-proxy")
        };
        for kept in [
            &["project"][..],
            &["nix-config"],
            &["nix-config=sha256:0"],
            &["go-proxy:module=private.example/x"],
            &["project", "nix-config"],
            &[],
        ] {
            assert_eq!(warning(kept, false), None, "{kept:?}");
            assert_eq!(warning(kept, true), None, "{kept:?}");
        }
        for old in ["hook", "hook:.#x=sha256:0", "env:PYTHONPATH"] {
            let text = warning(&["project", old], false).unwrap();
            assert!(text.contains("'jdix trust' covers them now"), "{text}");
            assert!(!text.contains("do not count"), "{text}");
            let text = warning(&[old], true).unwrap();
            assert!(text.contains("do not count"), "{text}");
        }
        assert_eq!(warning(&["go-proxy"], false).unwrap(), go_proxy::NEEDLESS);
        // Together it is still one warning, on one line.
        let all = warning(&["hook", "env:A", "env:B", "go-proxy"], true).unwrap();
        assert_eq!(all.matches("deprecated").count(), 1, "{all}");
        assert!(all.ends_with(go_proxy::NEEDLESS) && !all.contains('\n'));
    }

    #[test]
    fn caches_that_the_user_has_are_not_missing() {
        let set = |urls: &[&str], keys: &[&str]| {
            NixConfig::new(urls.iter().copied(), keys.iter().copied()).unwrap()
        };
        let have = |list: &[&str]| -> Vec<String> { list.iter().map(|s| s.to_string()).collect() };
        let asks = set(
            &["https://a.example/", "https://b.example"],
            &["a:1", "b:1"],
        );
        let missing =
            |urls: &[&str], keys: &[&str]| not_in(&asks, &have(urls), &have(keys)).unwrap();
        let urls = ["https://a.example", "https://b.example/"];
        assert_eq!(missing(&urls, &["b:1", "a:1", "c:1"]), None);
        // A key or a cache alone is enough to ask.
        assert_eq!(missing(&urls, &["a:1"]), Some(set(&[], &["b:1"])));
        assert_eq!(
            missing(&["https://a.example"], &["a:1", "b:1"]),
            Some(set(&["https://b.example"], &[]))
        );
        assert_eq!(missing(&[], &[]), Some(asks.clone()));
        // Neither a part of a name nor another path is the same.
        assert!(
            missing(
                &["https://a.example/x", "https://b.example"],
                &["a:1", "b:1"]
            )
            .is_some()
        );

        // Only keys that are keys, else no command would work.
        assert!(!variables(&asks).unwrap().contains("PUBLIC_KEYS"));
        let key = "6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=";
        let (a, b) = (format!("a:{key}"), format!("b:{key}"));
        let urls = [
            "http://c.example",
            "https://a.example/",
            "https://b.example",
        ];
        let text = variables(&set(&urls, &[&a, &b, "c:1", "nokey"])).unwrap();
        let end = format!(
            "build:\n  JDIX_EXTRA_SUBSTITUTERS=https://a.example/,https://b.example\n  JDIX_EXTRA_TRUSTED_PUBLIC_KEYS={a},{b}"
        );
        assert!(text.ends_with(&end), "{text}");
        assert_eq!(variables(&set(&urls[..1], &["nokey"])).unwrap(), "");
        // No secret, and nothing that a shell would run.
        let text = variables(&set(&["https://me:hunter2@a.example/$(id)"], &[])).unwrap();
        assert!(!text.contains("hunter2") && text.contains("(***"), "{text}");
        assert!(text.contains("'https://***@a.example/$(id)'"), "{text}");
        assert!(!text.contains("PUBLIC_KEYS"), "{text}");
        // The variable can't hold a comma.
        assert_eq!(
            variables(&set(&["https://a.example/x,y"], &[])).unwrap(),
            ""
        );
    }

    /// A store and a project directory, both canonical.
    fn project() -> (tempfile::TempDir, TrustStore, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let root = base.join("project");
        std::fs::create_dir(&root).unwrap();
        (dir, TrustStore::new(base.join("trust")).unwrap(), root)
    }

    /// What a release up to 1.3.0 records after a no, which it doesn't know.
    fn all_grants(store: &TrustStore, root: &Path, caches: &NixConfig) {
        let sha = trust::sha256_hex(b"echo hi");
        for grant in [
            Grant::Project,
            Grant::hook(".", "devShells.x86_64-linux.default", &sha).unwrap(),
            Grant::env("LD_PRELOAD").unwrap(),
            Grant::NixConfig(caches.clone()),
        ] {
            store.allow(root, grant, VIA).unwrap();
        }
    }

    #[test]
    fn a_no_beats_every_grant_beside_it() {
        let _watchdog = crate::app::watchdog::Watchdog::start();
        let caches = NixConfig::new(["https://a.example"], ["k:1"]).unwrap();
        for answer in [Answer::Declined, Answer::Revoked] {
            let (_dir, store, root) = project();
            let ask = |yes: bool| {
                let mut asked = false;
                let mut ask = |_: &str| {
                    asked = true;
                    Ok(yes)
                };
                let used =
                    caches_allowed_in(&store, (&root, ".", &root), "x", &caches, Some(&mut ask))
                        .unwrap();
                (asked, used.is_some())
            };
            let variables = || {
                let mut shell = captured(&root, "echo hi");
                shell.env["variables"]["LD_PRELOAD"] =
                    serde_json::json!({ "type": "exported", "value": "/x.so" });
                decide::testing::variables(&store, &mut shell)
                    .unwrap()
                    .unwrap_or_default()
            };
            let hook = || decide::testing::hook(&store, &captured(&root, "echo hi"), false);
            all_grants(&store, &root, &caches);
            assert_eq!(ask(false), (false, true));
            assert!(hook().unwrap());
            assert_eq!(variables(), "");

            store.set_answer(&root, answer, ANSWER_VIA).unwrap();
            all_grants(&store, &root, &caches);
            let declined = answer == Answer::Declined;
            // Only a declined project is never asked about.
            assert_eq!(ask(false), (!declined, false), "{answer:?}");
            let err = hook().unwrap_err().to_string();
            assert_eq!(err.contains("is ignored: you chose"), declined, "{err}");
            let left_out = variables();
            assert!(left_out.contains("left out LD_PRELOAD"), "{left_out}");
            assert!(
                left_out.ends_with(&format!(
                    "run:{}jdix trust {}",
                    if declined { "\n  " } else { " " },
                    root.display()
                )),
                "{left_out}"
            );
            assert_eq!(left_out.contains("you chose not to"), declined);

            if declined {
                assert!(record(&store, &root, Grant::Project, &[]).is_err());
                assert_eq!(store.answer(&root).unwrap(), Some(Answer::Declined));
                continue;
            }
            // Nor one whose record is damaged, as it could have been one.
            let id = trust::project_id(&root).unwrap();
            let file = store.dir().join(format!("v1/refusals/{id}.json"));
            let good = std::fs::read(&file).unwrap();
            std::fs::write(&file, "{").unwrap();
            assert_eq!(ask(true), (false, false));
            std::fs::write(&file, good).unwrap();
            // A yes to a question starts anew with only that grant.
            assert_eq!(ask(true), (true, true));
            assert_eq!(store.answer(&root).unwrap(), None);
            assert_eq!(store.load(&root).unwrap().grants().count(), 1);
            assert!(hook().is_err());
        }
    }

    #[test]
    fn a_no_counts_for_the_repository_and_the_source_in_it() {
        let _watchdog = crate::app::watchdog::Watchdog::start();
        let caches = NixConfig::new(["https://a.example"], ["k:1"]).unwrap();
        for answer in [Answer::Declined, Answer::Revoked] {
            for inner in [false, true] {
                let (_dir, store, repository) = project();
                let source = repository.join("N");
                std::fs::create_dir_all(repository.join(".git")).unwrap();
                std::fs::create_dir(&source).unwrap();
                all_grants(&store, &repository, &caches);
                all_grants(&store, &source, &caches);
                let shell = captured(&source, "echo hi");
                assert!(decide::testing::hook(&store, &shell, true).unwrap());
                let no = if inner { &source } else { &repository };
                store.set_answer(no, answer, ANSWER_VIA).unwrap();
                all_grants(&store, no, &caches);
                assert!(decide::testing::hook(&store, &shell, true).is_err());
                let mut shell = shell;
                shell.env["variables"]["LD_PRELOAD"] =
                    serde_json::json!({ "type": "exported", "value": "/x.so" });
                let warnings = decide::testing::variables(&store, &mut shell).unwrap();
                // The command names what has to be trusted.
                let command = match inner {
                    true => format!("jdix trust path:{}", source.display()),
                    false => format!("jdix trust {}", repository.display()),
                };
                assert!(
                    warnings.as_ref().unwrap().ends_with(&command),
                    "{warnings:?}"
                );
            }
        }
    }

    #[test]
    fn a_plain_trust_is_a_yes_and_keeps_grants_of_an_open_project() {
        let _watchdog = crate::app::watchdog::Watchdog::start();
        let (_dir, store, root) = project();
        let variable = || Grant::env("LD_PRELOAD").unwrap();
        // Recorded before the project is trusted, as in every release.
        assert!(grant(&store, &root, variable()).unwrap());
        assert!(!standing(&store, &root).unwrap().granted);
        trust_project(&store, &root).unwrap();
        assert_eq!(store.answer(&root).unwrap(), Some(Answer::Trusted));
        let answered = store.answered(&root).unwrap().unwrap();
        assert_eq!(answered.via(), Some(ANSWER_VIA));
        assert_eq!(store.load(&root).unwrap().env_names(), ["LD_PRELOAD"]);

        // Nothing from before a no comes back, nor does a narrow grant become
        // a yes.
        for answer in [Answer::Revoked, Answer::Declined] {
            store.set_answer(&root, answer, ANSWER_VIA).unwrap();
            store.allow(&root, variable(), VIA).unwrap();
            trust_project(&store, &root).unwrap();
            assert!(store.load(&root).unwrap().env_names().is_empty());
        }
        store
            .set_answer(&root, Answer::Revoked, ANSWER_VIA)
            .unwrap();
        store.allow(&root, variable(), VIA).unwrap();
        assert!(grant(&store, &root, Grant::Project).unwrap());
        assert_eq!(store.answer(&root).unwrap(), None);
        let grants = store.load(&root).unwrap();
        assert_eq!(grants.grants().collect::<Vec<_>>(), [&Grant::Project]);
    }

    #[test]
    fn root_under_sudo_records_nothing_in_the_users_home() {
        let (dir, _, root) = project();
        let home = dir.path().canonicalize().unwrap();
        // Runs `write` for a new store in the home, and tells whether it
        // was refused.
        type Write = fn(&TrustStore, &Path) -> Result<()>;
        let run = |name: &str, uid, invoker, home: (&Path, u32), write: Write| {
            let store = TrustStore::new(dir.path().canonicalize().unwrap().join(name)).unwrap();
            let home = Some((home.0.to_owned(), home.1));
            RUNNER.set(Some(Runner { uid, invoker, home }));
            let result = write(&store, &root);
            RUNNER.set(None);
            if let Err(err) = &result {
                assert!(
                    err.to_string().contains("Run this as that account"),
                    "{err}"
                );
                assert!(!store.dir().exists());
            } else {
                assert!(store.dir().exists());
            }
            result.is_err()
        };
        let writes: [(&str, Write); 5] = [
            ("trust", trust_project),
            ("grant", |store, root| allow(store, root, Grant::Project)),
            ("record", |store, root| {
                record(store, root, Grant::Project, &[])
            }),
            ("untrust", |store, root| {
                change(store, root, Change::Untrust).map(drop)
            }),
            ("ignore", |store, root| {
                refuse(store, root, Answer::Declined)
            }),
        ];
        let elsewhere = home.join("elsewhere");
        for (name, write) in writes {
            assert!(run(name, 0, Some(1000), (&home, 1000), write), "{name}");
            for (case, uid, sudo, home) in [
                ("container", 0, None, (&*home, 1000)),
                ("sudo of another account", 0, Some(1001), (&*home, 1000)),
                ("root's own home", 0, Some(1000), (&*home, 0)),
                ("sudo of root", 0, Some(0), (&*home, 0)),
                ("no root", 1000, Some(1000), (&*home, 1000)),
                ("sudo to another account", 1001, Some(1000), (&*home, 1000)),
                ("store elsewhere", 0, Some(1000), (&*elsewhere, 1000)),
            ] {
                let refused = run(&format!("{name} {case}"), uid, sudo, home, write);
                assert!(!refused, "{name} {case}");
            }
        }
    }

    #[test]
    fn root_under_sudo_uses_a_store_that_is_there() {
        let (dir, store, root) = project();
        let home = dir.path().canonicalize().unwrap();
        let sudo = |home: &Path| {
            RUNNER.set(Some(Runner {
                uid: 0,
                invoker: Some(1000),
                home: Some((home.to_owned(), 1000)),
            }));
        };
        trust_project(&store, &root).unwrap();
        sudo(&home);
        for _ in 0..2 {
            assert!(!change(&store, &root, Change::Trust).unwrap().changed());
        }
        allow(&store, &root, Grant::env("A").unwrap()).unwrap();
        refuse(&store, &root, Answer::Revoked).unwrap();
        trust_project(&store, &root).unwrap();

        // Links hide neither the home nor the store.
        let outside = tempfile::tempdir().unwrap();
        let link = outside.path().join("link");
        std::os::unix::fs::symlink(&home, &link).unwrap();
        for (home, new) in [
            (&home, link.join("new/trust")),
            (&link, home.join("new/trust")),
            (&home, link.join("project/../new/trust")),
        ] {
            sudo(home);
            let store = TrustStore::new(&new).unwrap();
            assert!(trust_project(&store, &root).is_err(), "{new:?}");
            // To take back what isn't there works, and to ignore doesn't.
            refuse(&store, &root, Answer::Revoked).unwrap();
            assert!(refuse(&store, &root, Answer::Declined).is_err());
            assert!(!home.join("new").exists());
        }
        RUNNER.set(None);
        assert_eq!(store.answer(&root).unwrap(), Some(Answer::Trusted));
    }

    #[test]
    fn who_became_root_is_known_by_number_or_name() {
        let passwd = || "root:x:0:0::/root:/bin/sh\nann:x:1000:1000::/home/ann:/bin/sh\n".into();
        for (name, value, expected) in [
            ("SUDO_UID", "1000", Some(1000)),
            ("SUDO_UID", "ann", None),
            ("PKEXEC_UID", "1000", Some(1000)),
            ("DOAS_USER", "ann", Some(1000)),
            ("DOAS_USER", "an", None),
            ("OTHER", "1000", None),
        ] {
            let var = |asked: &str| (asked == name).then(|| value.to_owned());
            assert_eq!(invoker(var, passwd), expected, "{name}={value}");
        }
    }

    #[test]
    fn a_yes_brings_back_nothing_that_was_taken_back_with_an_earlier_one() {
        let _watchdog = crate::app::watchdog::Watchdog::start();
        let (_dir, store, root) = project();
        trust_project(&store, &root).unwrap();
        grant(&store, &root, Grant::env("LD_PRELOAD").unwrap()).unwrap();
        // As an earlier release does it, which knows only the grant.
        let project = Revoke::Grant(Grant::Project);
        assert_eq!(store.revoke(&root, &project).unwrap(), 1);
        assert_eq!(store.answer(&root).unwrap(), Some(Answer::Revoked));
        trust_project(&store, &root).unwrap();
        assert_eq!(store.answer(&root).unwrap(), Some(Answer::Trusted));
        assert!(store.load(&root).unwrap().env_names().is_empty());
    }

    /// Nothing in an ignored repository is trusted or allowed on its own, and
    /// a failed command removes nothing either.
    #[test]
    fn an_ignored_repository_decides_for_the_sources_in_it() {
        let _watchdog = crate::app::watchdog::Watchdog::start();
        let (_dir, store, repository) = project();
        let source = repository.join("N");
        std::fs::create_dir_all(repository.join(".git")).unwrap();
        std::fs::create_dir(&source).unwrap();
        for (answer, fails) in [(Answer::Revoked, false), (Answer::Declined, true)] {
            store.set_answer(&repository, answer, ANSWER_VIA).unwrap();
            for grants in [false, true] {
                let new = match grants {
                    true => Change::Allow(Grant::Project),
                    false => Change::Trust,
                };
                let changed = change(&store, &source, new);
                assert_eq!(changed.is_err(), fails, "{answer:?} {grants}");
            }
            assert_eq!(check_ignored(&store, &source).is_err(), fails);
            assert_eq!(check_ignored(&store, &repository).is_err(), fails);
        }
    }

    #[test]
    fn a_no_that_is_not_understood_stays() {
        let _watchdog = crate::app::watchdog::Watchdog::start();
        let (_dir, store, root) = project();
        store
            .set_answer(&root, Answer::Revoked, ANSWER_VIA)
            .unwrap();
        let project = store.project_file(&root).unwrap();
        let file = store
            .dir()
            .join("v1/refusals")
            .join(project.file_name().unwrap());
        std::fs::write(&file, r#"{"format": 2}"#).unwrap();
        let err = grant(&store, &root, Grant::Project).unwrap_err();
        assert!(err.to_string().contains("can't undo"), "{err}");
        assert!(!project.exists() && file.exists());
        // Only a yes to the whole project ends it.
        trust_project(&store, &root).unwrap();
        assert_eq!(store.answer(&root).unwrap(), Some(Answer::Trusted));
    }

    #[test]
    fn a_question_names_the_host_that_is_asked() {
        let review = |url: &str| reviewed(&NixConfig::new([url], ["k:1"]).unwrap());
        for (url, line) in [
            (
                "https://x@127.0.0.1:1/a@cache.nixos.org",
                "  substituter https://***@127.0.0.1:1/***cache.nixos.org\n",
            ),
            (
                "https://h.example/https://cache.nixos.org",
                "  substituter https://h.example/***\n",
            ),
        ] {
            let shown = review(url).unwrap();
            assert!(shown.starts_with(line), "{shown}");
            assert!(shown.contains("(*** is a part"), "{shown}");
        }
        let plain = review("https://cache.nixos.org").unwrap();
        let expected = "  substituter https://cache.nixos.org\n  trusted-public-key k:1";
        assert_eq!(plain, expected);
        for url in [
            "https://127.0.0.1%2F@cache.nixos.org\\@x",
            "https://127.0.0.1\\@cache.nixos.org",
            "https://127.0.0.1:80x/..@cache.nixos.org",
            "https:///x@cache.nixos.org",
            "x@cache.nixos.org",
            "cache.nixos.org",
        ] {
            let err = review(url).unwrap_err().to_string();
            assert!(!err.contains("SECRET"), "{err}");
        }
    }

    #[test]
    fn only_the_caches_shown_are_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let store = TrustStore::new(dir.path().join("trust")).unwrap();
        store.allow(&root, Grant::Project, VIA).unwrap();
        let odd = [
            "daemon",
            "auto",
            "/nix/cache",
            "https://b\u{fc}cher.example",
        ];
        let all = |more: &[&str]| NixConfig::new([&odd[..], more].concat(), ["k:1"]).unwrap();
        let good = NixConfig::new(["https://a.example"], ["k:1"]).unwrap();
        let requested = all(&["https://a.example"]);
        let allowed = |requested: &NixConfig, ask: Option<Ask>| {
            caches_allowed_in(&store, (&root, ".", &root), "x", requested, ask).unwrap()
        };

        assert_eq!(allowed(&requested, None), None);
        assert_eq!(allowed(&requested, Some(&mut |_| Ok(false))), None);
        // The question names a project that others can change.
        let mode = |mode| {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        mode(0o777);
        let mut theirs = |list: &str| {
            assert!(list.contains("other accounts can write to"), "{list}");
            Ok(false)
        };
        assert_eq!(allowed(&requested, Some(&mut theirs)), None);
        mode(0o700);
        let mut shown = String::new();
        let mut yes = |list: &str| {
            shown = list.to_owned();
            Ok(true)
        };
        assert_eq!(allowed(&requested, Some(&mut yes)), Some(good.clone()));
        assert_eq!(
            shown,
            "x asks to use these caches and keys:\n  substituter https://a.example\n  trusted-public-key k:1\n"
        );
        let grants = store.load(&root).unwrap();
        assert!(grants.nix_config(&good).is_some());
        assert!(grants.nix_config(&requested).is_none());
        // The grant is enough from then on, but for nothing else.
        assert_eq!(allowed(&requested, None), Some(good));
        assert_eq!(allowed(&all(&["https://b.example"]), None), None);
        // With no cache or key left there is no question.
        let none = NixConfig::new(odd, Vec::<String>::new()).unwrap();
        let mut never = |_: &str| -> Result<bool> { panic!("asked") };
        assert_eq!(allowed(&none, Some(&mut never)), None);
        // What an earlier release granted stays granted.
        let grant = Grant::NixConfig(requested.clone());
        store.allow(&root, grant, VIA).unwrap();
        assert_eq!(allowed(&requested, None), Some(requested));

        let odd = NixConfig::new(["https://\u{202e}a.example"], ["k:1"]).unwrap();
        let (_, errors) = certain(&odd).unwrap();
        assert!(visible(&errors[0].to_string()).contains("\\u{202e}a.example"));
    }

    fn captured(root: &Path, hook: &str) -> Captured {
        Captured {
            env: serde_json::json!({
                "bashFunctions": {},
                "variables": { "shellHook": { "type": "var", "value": hook } },
            }),
            outputs: BTreeMap::new(),
            prefix: "ab".into(),
            origin: Some(devenv::Origin {
                root: root.to_owned(),
                flake: ".".into(),
                attribute: "devShells.x86_64-linux.default".into(),
            }),
        }
    }

    #[test]
    fn hooks_run_only_with_a_grant_pinned_to_them() {
        let _watchdog = crate::app::watchdog::Watchdog::start();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("project");
        std::fs::create_dir(&root).unwrap();
        let store = TrustStore::new(dir.path().canonicalize().unwrap().join("trust")).unwrap();
        let shell = captured(&root, "echo hi");
        let sha = trust::sha256_hex(b"echo hi");

        // No grants and no terminal: refuse with the commands to run.
        let err = decide::testing::hook(&store, &shell, false)
            .unwrap_err()
            .to_string();
        assert!(
            err.ends_with(&format!(
                "/project is not trusted.\nReview it in 'jdix env --json' (variable shellHook). If you trust its code, run:\n  jdix trust {0}",
                root.display()
            )),
            "{err}"
        );

        let hook = Grant::hook(".", "devShells.x86_64-linux.default", &sha).unwrap();
        store.allow(&root, hook, "test").unwrap();
        // A hook grant needs the project grant.
        assert!(decide::testing::hook(&store, &shell, false).is_err());
        store.allow(&root, Grant::Project, "test").unwrap();
        assert!(decide::testing::hook(&store, &shell, false).unwrap());

        // A changed hook needs a new grant.
        let err = decide::testing::hook(&store, &captured(&root, "echo bye"), false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("is not trusted"), "{err}");
    }

    #[test]
    fn suggested_commands_print_no_terminal_controls() {
        let path = "/src/it's\u{1b}[2J\\1!%d\n2\r\u{202e}é";
        let word = shell_word(path);
        assert_eq!(
            word,
            r#""$(printf '/src/it\047s\033[2J\1341\041%%d\0122\015\342\200\256é')""#
        );
        assert_eq!(shell_word("/src/a\n"), r#""$(printf '/src/a\012/')""#);
        #[cfg(target_os = "linux")]
        for shell in ["bash", "zsh", "fish"] {
            // Not every machine has all of them.
            if let Ok(output) = std::process::Command::new(shell)
                .args(["-c", &format!("printf %s {word}")])
                .output()
            {
                assert_eq!(output.stdout, path.as_bytes(), "{shell}");
            }
        }
    }

    #[test]
    fn hooks_are_shown_with_terminal_controls_escaped() {
        let _watchdog = crate::app::watchdog::Watchdog::start();
        // A carriage return and an erase-line would leave only "printf
        // SAFE" on screen, while Bash runs `printf BAD`.
        assert_eq!(
            visible("printf BAD #\r\u{1b}[2Kprintf SAFE\n\techo ok"),
            "printf BAD #\\r\\u{1b}[2Kprintf SAFE\n\techo ok"
        );
        assert_eq!(
            visible("a\u{9b}b\u{7f}c\u{202e}d\u{2066}e"),
            "a\\u{9b}b\\u{7f}c\\u{202e}d\\u{2066}e"
        );
        assert_eq!(visible("échö 'ok' \\n"), "échö 'ok' \\n");
    }

    #[test]
    fn a_pinned_hook_grant_records_the_checked_attribute() {
        let _watchdog = crate::app::watchdog::Watchdog::start();
        let sha = trust::sha256_hex(b"echo hi");
        let expanded = Grant::hook(".", "devShells.x86_64-linux.foo", &sha).unwrap();
        let current = || Some((expanded.clone(), "echo hi".to_owned()));
        // `hook:.#foo=sha256:...` records `devShells.<system>.foo`.
        assert_eq!(pinned_hook(current(), &sha).unwrap(), expanded);
        let err = pinned_hook(current(), &"0".repeat(64)).unwrap_err();
        assert!(err.to_string().contains(&format!("sha256:{sha}")), "{err}");
        assert!(pinned_hook(None, &sha).is_err());
    }

    #[test]
    fn show_takes_a_kind_or_the_path() {
        let _watchdog = crate::app::watchdog::Watchdog::start();
        let path = |p: &str| Some(PathBuf::from(p));
        let args = |show: Option<Option<&str>>, p: Option<PathBuf>| {
            show_args(show.map(|word| word.map(str::to_owned)), p)
        };
        assert_eq!(args(None, None).unwrap(), (false, None, None));
        assert_eq!(
            args(Some(None), path("p")).unwrap(),
            (true, None, path("p"))
        );
        assert_eq!(
            args(Some(Some("hook")), None).unwrap(),
            (true, Some(BareKind::Hook), None)
        );
        assert_eq!(
            args(Some(Some("nix-config")), path("p")).unwrap(),
            (true, Some(BareKind::NixConfig), path("p"))
        );
        assert_eq!(
            args(Some(Some("../p")), None).unwrap(),
            (true, None, path("../p"))
        );
        assert!(args(Some(Some("env:X")), path("p")).is_err());
    }

    #[test]
    fn flake_caches_join_plain_and_extra_settings() {
        let _watchdog = crate::app::watchdog::Watchdog::start();
        let settings = BTreeMap::from([
            ("extra-substituters".into(), "https://b https://a".into()),
            ("trusted-public-keys".into(), "k:1".into()),
            ("bash-prompt".into(), "x".into()),
        ]);
        let set = flake_caches(&settings).unwrap().unwrap();
        assert_eq!(set.substituters(), ["https://a", "https://b"]);
        assert_eq!(set.trusted_public_keys(), ["k:1"]);
        assert!(flake_caches(&BTreeMap::new()).unwrap().is_none());
    }
}
