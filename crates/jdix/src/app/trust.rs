//! `jdix trust`, and the checks that consult the shared grant store: a dev
//! shell's `shellHook` and a project's caches. The store and its grammar
//! live in `jdix_trust`, shared with `mise trust`.
use super::native::Trust;
use super::{Context, Error, Result, dirs, go_proxy};
use jdix_flake::devenv::{self, Captured};
use jdix_flake::http::{redact_text, url_to_approve};
use jdix_flake::{flakeref, nix_config, source};
use jdix_trust::{
    self as trust, AllowRequest, BareKind, Grant, NixConfig, ProjectGrants, Revoke, TrustStore,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// What `via` records for grants written here.
const VIA: &str = "jdix trust";

pub(super) fn store() -> Result<TrustStore> {
    TrustStore::from_env().map_err(fail)
}

pub(super) fn fail(err: trust::Error) -> Error {
    Error::msg(redact_text(&err.to_string()))
}

/// The grants recorded for a project.
pub fn grants(root: &Path) -> Result<ProjectGrants> {
    store()?.load(root).map_err(fail)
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
pub(super) struct Named {
    /// `cd <dir> && ` for a path that would read as a reference with parameters.
    cd: String,
    word: String,
}

impl Named {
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

    /// The source at `root`, whose flake is in `flake`, `.` for the top. Its
    /// path if that means the same, else the `path:` reference. `path_source`
    /// tells whether the user named it with `path:`: at the top of a Git
    /// worktree, the plain path leaves out the files that Git does not track.
    pub(super) fn source(root: &Path, flake: &str, path_source: bool) -> Self {
        let own = source::project_root(root).is_ok_and(|project| project == root);
        if own && !(path_source && root.join(".git").exists()) {
            return Self::path(root);
        }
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

/// The command that records `grant`, with `jdix trust <path>` first when
/// the project itself is not trusted yet. `path` is the project root or a
/// directory in it where the command should look for the artifact.
pub fn allow_command(path: &Path, grant: &Grant, project: bool) -> String {
    allow_command_for(&Named::path(path), grant, project)
}

fn allow_command_for(named: &Named, grant: &Grant, project: bool) -> String {
    let Named { cd, word } = named;
    let allow = format!(
        "jdix trust --allow {} {word}",
        shell_word(&grant.to_string())
    );
    if project {
        format!("{cd}{allow}")
    } else {
        format!("{cd}jdix trust {word} && {allow}")
    }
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
fn shown(path: &Path) -> String {
    one_line(&path.display().to_string())
}

/// [visible] text that cannot start another line or column either.
fn one_line(text: &str) -> String {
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

/// Record a grant the user just agreed to, saying when it cannot apply yet.
pub(super) fn record(
    store: &TrustStore,
    root: &Path,
    grant: Grant,
    project: bool,
    named: &Named,
) -> Result<()> {
    store.allow(root, grant, VIA).map_err(fail)?;
    if !project {
        eprintln!(
            "recorded; it applies on later runs once the project is trusted: {}jdix trust {}",
            named.cd, named.word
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
    let grants = store()?.load(root).map_err(fail)?;
    let (caches, _) = certain(requested)?;
    Ok(granted(&grants, requested, caches.as_ref()).cloned())
}

fn granted<'a>(
    grants: &ProjectGrants,
    requested: &'a NixConfig,
    certain: Option<&'a NixConfig>,
) -> Option<&'a NixConfig> {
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
/// flake is in `flake` of the source `root`, `.` for the top.
pub fn caches_allowed(
    root: &Path,
    flake: &str,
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
    caches_allowed_in(&store()?, root, flake, what, requested, ask)
}

type Ask<'a> = &'a mut dyn FnMut(&str) -> Result<bool>;

fn caches_allowed_in(
    store: &TrustStore,
    root: &Path,
    flake: &str,
    what: &str,
    requested: &NixConfig,
    ask: Option<Ask>,
) -> Result<Option<NixConfig>> {
    let grants = store.load(root).map_err(fail)?;
    let (certain, errors) = certain(requested)?;
    let granted = granted(&grants, requested, certain.as_ref());
    if granted == Some(requested) {
        return Ok(granted.cloned());
    }
    for err in errors {
        ignoring(&format!("a cache of {what}: {err}"));
    }
    if granted.is_some() {
        return Ok(granted.cloned());
    }
    let (Some(certain), Some(ask)) = (certain, ask) else {
        return Ok(None);
    };
    let list = reviewed(&certain)?;
    if !ask(&visible(&format!(
        "{what} asks to use these caches and keys:\n{list}\n"
    )))? {
        return Ok(None);
    }
    let grant = Grant::NixConfig(certain.clone());
    let named = Named::source(root, flake, false);
    record(store, root, grant, grants.project().is_some(), &named)?;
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

/// Whether to run the dev shell's `shellHook`: a hook grant pinned to this
/// exact hook, else a terminal answer, whose `y` records that grant.
/// Without either, fail with the command that records the grant. `reference` is
/// what the user named the shell with.
pub fn hook_allowed(captured: &Captured, reference: Option<&str>) -> Result<bool> {
    if captured.shell_hook().is_none() {
        return Ok(false);
    }
    let path_source = reference.is_some_and(|text| text.starts_with("path:"));
    hook_allowed_in(&store()?, captured, path_source)
}

fn hook_allowed_in(store: &TrustStore, captured: &Captured, path_source: bool) -> Result<bool> {
    let Some(hook) = captured.shell_hook() else {
        return Ok(false);
    };
    if captured.origin.is_none() {
        let prompter = super::prompter();
        if prompter.can_ask() {
            eprintln!(
                "This dev shell has a shellHook with no local project:\n{}\n",
                visible(hook.trim_end())
            );
            if prompter
                .confirm_trust("Run this shellHook once?", false)?
                .is_yes()
            {
                return Ok(true);
            }
        }
        return Err(Error::msg(
            "not running the shellHook: this dev shell has no local project to grant trust to",
        ));
    }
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
    let grants = store.load(&root).map_err(fail)?;
    if grants.hook(flake, attribute, sha256).is_some() {
        return Ok(true);
    }
    let named = Named::source(&root, flake, path_source);
    let hook = captured.shell_hook().unwrap_or_default();
    let prompter = super::prompter();
    if prompter.can_ask() {
        eprintln!(
            "{}#{attribute} has a shellHook that jdix has not been allowed to run:\n{}\n",
            root.display(),
            visible(hook.trim_end())
        );
        if prompter
            .confirm_trust("Allow it for this project?", false)?
            .is_yes()
        {
            record(store, &root, grant, grants.project().is_some(), &named)?;
            return Ok(true);
        }
    }
    Err(Error::msg(format!(
        "not running the shellHook of {}#{attribute}: it is not trusted.\nReview it in 'jdix env --json' (variable shellHook), then allow it with:\n  {}",
        root.display(),
        allow_command_for(&named, &grant, grants.project().is_some())
    )))
}

/// Leave out of `captured` the variables that carry code or steer jdix, mise,
/// Nix or Go and that the project has no `env:<VAR>` grant for, and its Bash
/// functions. Returns one warning for each variable, with the command that
/// allows it, and then one for the functions. Every stdenv shell has functions,
/// so on their own they are left out without a warning.
pub fn data_only(captured: &mut Captured) -> Result<Vec<String>> {
    // A remote flake has no project to hold grants, so it needs no store.
    let store = captured.origin.is_some().then(store).transpose()?;
    data_only_in(store.as_ref(), captured)
}

/// The project whose `env:` grants count for the source at `root`. A `path:`
/// flake inside a Git worktree has its own directory as root, but variables are
/// allowed for the whole worktree. Outside one, the root may have no
/// `flake.nix` itself, and a project around it is not the same project.
fn env_project(root: &Path) -> Result<PathBuf> {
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
    let trusted = store.load(&project).map_err(fail)?.project().is_some();
    Err(Error::msg(format!(
        "{grant} cannot be allowed for {} alone: it belongs to the Git repository {}. Allow it for the whole repository with:\n  {}",
        shown(root),
        shown(&project),
        allow_command(&project, grant, trusted)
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
    let grants = store.load(&project).map_err(fail)?;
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

fn data_only_in(store: Option<&TrustStore>, captured: &mut Captured) -> Result<Vec<String>> {
    let root = captured
        .origin
        .as_ref()
        .map(|origin| env_project(&origin.root))
        .transpose()?;
    let grants = store
        .zip(root.as_deref())
        .map(|(store, root)| store.load(root).map_err(fail))
        .transpose()?;
    let accepted = grants
        .as_ref()
        .map(ProjectGrants::env_names)
        .unwrap_or_default();
    let trusted = grants.as_ref().is_some_and(|g| g.project().is_some());
    let origin = captured.origin.clone();
    let code: Vec<String> = captured
        .code_bearing()
        .into_iter()
        .map(str::to_owned)
        .collect();
    let named = |root: &Path| match &origin {
        Some(origin) if origin.root == root => Named::source(root, &origin.flake, false),
        _ => Named::path(root),
    };
    let functions = |captured: &Captured| -> Vec<String> {
        let functions = captured.env["bashFunctions"].as_object();
        functions.map_or_else(Vec::new, |all| all.keys().cloned().collect())
    };
    let before = functions(captured);
    let mut warnings: Vec<String> = captured
        .data_only(&accepted)
        .iter()
        .map(|name| {
            let why = if code.contains(name) {
                "it can make other programs run code"
            } else {
                "it can change what jdix, mise, Nix or Go trust or fetch"
            };
            let what = format!("left out {} from the dev shell: {why}", visible(name));
            match (&root, Grant::env(name)) {
                (Some(root), Ok(grant)) => format!(
                    "{what}; allow it with: {}",
                    allow_command_for(&named(root), &grant, trusted)
                ),
                (None, _) => format!("{what}, and this flake has no local project to allow it for"),
                (_, Err(_)) => what,
            }
        })
        .collect();
    let kept = functions(captured);
    // A grant can only hold what is a variable's name.
    let (granted, others): (Vec<&String>, Vec<&String>) = before
        .iter()
        .filter(|name| !kept.contains(name))
        .partition(|name| Grant::env(&format!("BASH_FUNC_{name}")).is_ok());
    if !warnings.is_empty() && !(granted.is_empty() && others.is_empty()) {
        let mut what = "left out the shell functions of the dev shell too".to_owned();
        if root.is_some() && !granted.is_empty() {
            what += "; allow one with: jdix trust --allow env:BASH_FUNC_<name>";
        }
        if root.is_some() && !others.is_empty() {
            what += "; those with other characters than letters, digits and _ in their name need an approved shellHook";
        }
        warnings.push(what);
    }
    Ok(warnings)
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
    match AllowRequest::parse(&word) {
        Ok(AllowRequest::Bare(kind)) => Ok((true, Some(kind), path)),
        _ if path.is_none() => Ok((true, None, Some(PathBuf::from(word)))),
        _ => Err(Error::Usage(format!(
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

pub fn trust(ctx: &Context, cmd: Trust) -> Result<()> {
    let (show, kind, path) = show_args(cmd.show, cmd.path)?;
    let path = path.as_deref().unwrap_or(Path::new("."));
    let project = Project::find(path).map_err(|err| directory_hint(path, err))?;
    let root = project.root.clone();
    let store = store()?;
    let changes = !cmd.allow.is_empty() || !cmd.revoke.is_empty();
    if cmd.untrust && (changes || show) {
        return Err(Error::msg("--untrust cannot be combined with other flags"));
    }
    if cmd.untrust {
        if store.untrust(&root).map_err(fail)? {
            println!("removed every grant for {}", shown(&root));
        } else {
            println!("{} had no grants", shown(&root));
        }
        still_allowed(&store, &root, None)?;
        return Ok(());
    }
    if !changes && !show {
        return allow(&store, &root, Grant::Project);
    }
    // Before anything is changed.
    for arg in &cmd.allow {
        if let Ok(AllowRequest::Grant(grant @ Grant::Env { .. })) = AllowRequest::parse(arg) {
            check_env_project(&store, &root, &grant)?;
        }
    }
    for arg in &cmd.revoke {
        let revoke = Revoke::parse(arg).map_err(fail)?;
        let removed = store.revoke(&root, &revoke).map_err(fail)?;
        println!("revoked {removed} grant(s) matching {arg}");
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
                let grants = go_proxy::review(&go_cache(ctx)?, &root, &project.start)?;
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
    if show {
        list(&store, &root)?;
        still_allowed(&store, &root, None)?;
    }
    if let Some(kind) = kind {
        for (text, grant) in current(ctx, &project, kind)? {
            println!("{text}\ncurrent: {grant}");
        }
    }
    Ok(())
}

fn allow(store: &TrustStore, root: &Path, grant: Grant) -> Result<()> {
    let text = visible(&grant.to_string());
    if store.allow(root, grant, VIA).map_err(fail)? {
        println!("allowed {text} for {}", shown(root));
    } else {
        println!("{text} was already allowed for {}", shown(root));
    }
    Ok(())
}

fn list(store: &TrustStore, root: &Path) -> Result<()> {
    let Some(grants) = store.show(root).map_err(fail)? else {
        println!("{} has no grants", shown(root));
        return Ok(());
    };
    println!("{}", shown(root));
    if grants.project().is_none() && !grants.entries().is_empty() {
        println!("  (not trusted: these grants apply once 'project' is allowed)");
    }
    for entry in grants.entries() {
        let what = entry.grant().map_or_else(
            || format!("{} (unknown to jdix)", entry.kind()),
            Grant::to_string,
        );
        let mut line = format!("  {what}");
        if let Some(granted) = entry.granted() {
            line += &format!("  granted {granted}");
        }
        if let Some(via) = entry.via() {
            line += &format!(" via {via}");
        }
        println!("{}", visible(&line));
    }
    Ok(())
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
            go_proxy::check_sum(&go_cache(ctx)?, root, &project.start, &grant)?;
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
        BareKind::GoProxy => go_proxy::current(&go_cache(ctx)?, root, &project.start)?,
    })
}

/// The hook of the dev shell `target` names, captured once as `jdix dev`
/// would, with the grant that pins that same text. A shell of another
/// project is refused, since its grant would be recorded under `root`.
/// The hook of `attribute` (empty for the default shell) in the flake in
/// `dir`, which is passed as a path: a `#` in it is not an attribute.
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
        let trusted = grants(&owner)?.project().is_some();
        return Err(Error::msg(format!(
            "the caches and keys in {} belong to the project {}. Allow them for that project with:\n  {}",
            file.display(),
            owner.display(),
            allow_command(dir, &Grant::NixConfig(requested), trusted)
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
    use super::*;

    #[test]
    fn allow_commands_quote_and_trust_the_project_first() {
        let _watchdog = crate::app::watchdog::Watchdog::start();
        let grant = Grant::hook(".", "devShells.x86_64-linux.default", &"a".repeat(64)).unwrap();
        assert_eq!(
            allow_command(Path::new("/src/my proj"), &grant, false),
            format!(
                "jdix trust '/src/my proj' && jdix trust --allow 'hook:.#devShells.x86_64-linux.default=sha256:{}' '/src/my proj'",
                "a".repeat(64)
            )
        );
        assert_eq!(
            allow_command(Path::new("/src/p"), &Grant::Project, true),
            "jdix trust --allow project /src/p"
        );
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
            caches_allowed_in(&store, &root, ".", "x", requested, ask).unwrap()
        };

        assert_eq!(allowed(&requested, None), None);
        assert_eq!(allowed(&requested, Some(&mut |_| Ok(false))), None);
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
        let err = hook_allowed_in(&store, &shell, false)
            .unwrap_err()
            .to_string();
        assert!(
            err.ends_with(&format!(
                "  jdix trust {0} && jdix trust --allow 'hook:.#devShells.x86_64-linux.default=sha256:{sha}' {0}",
                root.display()
            )),
            "{err}"
        );

        let hook = Grant::hook(".", "devShells.x86_64-linux.default", &sha).unwrap();
        store.allow(&root, hook, "test").unwrap();
        // A hook grant needs the project grant.
        assert!(hook_allowed_in(&store, &shell, false).is_err());
        store.allow(&root, Grant::Project, "test").unwrap();
        assert!(hook_allowed_in(&store, &shell, false).unwrap());

        // A changed hook needs a new grant.
        let err = hook_allowed_in(&store, &captured(&root, "echo bye"), false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("\n  jdix trust --allow 'hook:"), "{err}");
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
    fn a_remote_flake_has_no_grants_for_variables() {
        let _watchdog = crate::app::watchdog::Watchdog::start();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let mut shell = captured(&root, "");
        shell.origin = None;
        shell.env["variables"]["LD_PRELOAD"] =
            serde_json::json!({ "type": "exported", "value": "/x.so" });
        assert_eq!(
            data_only_in(None, &mut shell).unwrap(),
            [
                "left out LD_PRELOAD from the dev shell: it can make other programs run code, and this flake has no local project to allow it for"
            ]
        );
        assert!(shell.code_bearing().is_empty());
        assert!(data_only(&mut shell).unwrap().is_empty());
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
