//! `jdix trust`, and the checks that consult the shared grant store: a dev
//! shell's `shellHook` and a project's caches. The store and its grammar
//! live in `jdix_trust`, shared with `mise trust`.
use super::native::Trust;
use super::{Context, Error, Result};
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

fn store() -> Result<TrustStore> {
    TrustStore::from_env().map_err(fail)
}

fn fail(err: trust::Error) -> Error {
    Error::msg(redact_text(&err.to_string()))
}

/// The grants recorded for a project.
pub fn grants(root: &Path) -> Result<ProjectGrants> {
    store()?.load(root).map_err(fail)
}

/// A word for a shell command line, quoted only when it needs it.
fn shell_word(text: &str) -> String {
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

/// The command that records `grant`, with `jdix trust <path>` first when
/// the project itself is not trusted yet. `path` is the project root or a
/// directory in it where the command should look for the artifact.
pub fn allow_command(path: &Path, grant: &Grant, project: bool) -> String {
    let path = shell_word(&path.display().to_string());
    let allow = format!(
        "jdix trust --allow {} {path}",
        shell_word(&grant.to_string())
    );
    if project {
        allow
    } else {
        format!("jdix trust {path} && {allow}")
    }
}

/// Text from a project, such as a hook, made safe to show on a terminal:
/// control characters other than newline and tab, and the characters that
/// reorder bidirectional text, are shown as `\u{..}` escapes (`\r` for a
/// carriage return). Otherwise they could hide what is shown from the
/// reader, while the shell still runs it.
fn visible(text: &str) -> String {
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

/// The marks and embedding, override and isolate controls of bidirectional
/// text.
fn reorders(c: char) -> bool {
    matches!(
        c,
        '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
    )
}

/// Record a grant the user just agreed to, saying when it cannot apply yet.
fn record(store: &TrustStore, root: &Path, grant: Grant, project: bool) -> Result<()> {
    store.allow(root, grant, VIA).map_err(fail)?;
    if !project {
        eprintln!(
            "recorded; it applies on later runs once the project is trusted: jdix trust {}",
            shell_word(&root.display().to_string())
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
/// out with a warning. `what` names who asks, as in "flake 'path:/src'".
pub fn caches_allowed(root: &Path, what: &str, requested: &NixConfig) -> Result<Option<NixConfig>> {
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
    caches_allowed_in(&store()?, root, what, requested, ask)
}

type Ask<'a> = &'a mut dyn FnMut(&str) -> Result<bool>;

fn caches_allowed_in(
    store: &TrustStore,
    root: &Path,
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
    record(store, root, grant, grants.project().is_some())?;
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
/// Without either, fail with the command that records the grant.
pub fn hook_allowed(captured: &Captured) -> Result<bool> {
    if captured.shell_hook().is_none() {
        return Ok(false);
    }
    hook_allowed_in(&store()?, captured)
}

fn hook_allowed_in(store: &TrustStore, captured: &Captured) -> Result<bool> {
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
            record(store, &root, grant, grants.project().is_some())?;
            return Ok(true);
        }
    }
    Err(Error::msg(format!(
        "not running the shellHook of {}#{attribute}: it is not trusted.\nReview it in 'jdix env --json' (variable shellHook), then allow it with:\n  {}",
        root.display(),
        allow_command(&root, &grant, grants.project().is_some())
    )))
}

/// Leave out of `captured` the code-bearing variables that the project has
/// no `env:<VAR>` grant for. Returns one warning for each, with the command
/// that allows it.
pub fn data_only(captured: &mut Captured) -> Result<Vec<String>> {
    if captured.code_bearing().is_empty() {
        return Ok(Vec::new());
    }
    // A remote flake has no project to hold grants, so it needs no store.
    let store = captured.origin.is_some().then(store).transpose()?;
    data_only_in(store.as_ref(), captured)
}

fn data_only_in(store: Option<&TrustStore>, captured: &mut Captured) -> Result<Vec<String>> {
    // Where `jdix trust` records grants. A `path:` flake inside a Git
    // worktree has its own directory as root.
    let root = captured
        .origin
        .as_ref()
        .map(|origin| source::project_root(&origin.root))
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
    Ok(captured
        .data_only(&accepted)
        .iter()
        .map(|name| {
            let what = format!(
                "left out {} from the dev shell: it can make other programs run code",
                visible(name)
            );
            match (&root, Grant::env(name)) {
                (Some(root), Ok(grant)) => format!(
                    "{what}; allow it with: {}",
                    allow_command(root, &grant, trusted)
                ),
                (None, _) => format!("{what}, and this flake has no local project to allow it for"),
                (_, Err(_)) => what,
            }
        })
        .collect())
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

pub fn trust(ctx: &Context, cmd: Trust) -> Result<()> {
    let (show, kind, path) = show_args(cmd.show, cmd.path)?;
    let path = path.as_deref().unwrap_or(Path::new("."));
    let root = source::project_root(path)?;
    // Where to look for the artifacts: the path given, which may be below
    // the root.
    let start = path.canonicalize()?;
    let store = store()?;
    let changes = !cmd.allow.is_empty() || !cmd.revoke.is_empty();
    if cmd.untrust && (changes || show) {
        return Err(Error::msg("--untrust cannot be combined with other flags"));
    }
    if cmd.untrust {
        if store.untrust(&root).map_err(fail)? {
            println!("removed every grant for {}", root.display());
        } else {
            println!("{} had no grants", root.display());
        }
        return Ok(());
    }
    if !changes && !show {
        return allow(&store, &root, Grant::Project);
    }
    for arg in &cmd.revoke {
        let revoke = Revoke::parse(arg).map_err(fail)?;
        let removed = store.revoke(&root, &revoke).map_err(fail)?;
        println!("revoked {removed} grant(s) matching {arg}");
    }
    for arg in &cmd.allow {
        let grant = match AllowRequest::parse(arg).map_err(fail)? {
            AllowRequest::Grant(grant) => check_pin(ctx, &root, grant)?,
            AllowRequest::NixConfig { digest } => {
                let sets = current_caches(ctx, &root, &start)?;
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
                            root.display(),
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
            AllowRequest::Bare(kind) => match bare(ctx, &root, &start, kind)? {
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
    }
    if let Some(kind) = kind {
        for (text, grant) in current(ctx, &root, &start, kind)? {
            println!("{text}\ncurrent: {grant}");
        }
    }
    Ok(())
}

fn allow(store: &TrustStore, root: &Path, grant: Grant) -> Result<()> {
    let text = grant.to_string();
    if store.allow(root, grant, VIA).map_err(fail)? {
        println!("allowed {text} for {}", root.display());
    } else {
        println!("{text} was already allowed for {}", root.display());
    }
    Ok(())
}

fn list(store: &TrustStore, root: &Path) -> Result<()> {
    let Some(grants) = store.show(root).map_err(fail)? else {
        println!("{} has no grants", root.display());
        return Ok(());
    };
    println!("{}", root.display());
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
        println!("{line}");
    }
    Ok(())
}

/// Refuse a pinned grant whose pin is not the current artifact's. A hook
/// grant comes back as the hook check names it, with a short attribute
/// such as `default` expanded.
fn check_pin(ctx: &Context, root: &Path, grant: Grant) -> Result<Grant> {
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
            pinned_hook(current_hook(ctx, root, &dir, attribute)?, sha256)
                .map_err(|err| Error::msg(format!("{flake}#{attribute}: {err}")))
        }
        Grant::GoProxySum { go_sum_sha256 } => {
            let actual = go_sum(root)?;
            if &actual == go_sum_sha256 {
                Ok(grant)
            } else {
                Err(fail(trust::Error::PinMismatch {
                    expected: go_sum_sha256.clone(),
                    actual,
                }))
            }
        }
        _ => Ok(grant),
    }
}

/// Show the current artifact of a bare kind and pin it after `y`. The grant
/// is built from the very artifact shown.
fn bare(ctx: &Context, root: &Path, start: &Path, kind: BareKind) -> Result<Option<Grant>> {
    let prompter = super::prompter();
    if !prompter.can_ask() {
        return Err(Error::msg(
            "a bare grant needs a terminal to confirm it; pass the pinned form instead",
        ));
    }
    let mut current = current(ctx, root, start, kind)?;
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
fn current(
    ctx: &Context,
    root: &Path,
    start: &Path,
    kind: BareKind,
) -> Result<Vec<(String, Grant)>> {
    Ok(match kind {
        BareKind::Hook => {
            let Some((grant, hook)) = current_hook(ctx, root, start, "")? else {
                return Err(Error::msg(format!(
                    "the default dev shell of {} has no shellHook",
                    start.display()
                )));
            };
            vec![(visible(hook.trim_end()), grant)]
        }
        BareKind::NixConfig => {
            let mut sets = current_caches(ctx, root, start)?;
            sets.dedup_by(|a, b| a.1 == b.1);
            sets.into_iter()
                .map(|(_, set)| Ok((visible(&reviewed(&set)?), Grant::NixConfig(set))))
                .collect::<Result<_>>()?
        }
        BareKind::GoProxy => {
            let sha = go_sum(root)?;
            let grant = Grant::go_proxy_sum(&sha).map_err(fail)?;
            vec![(format!("go.sum sha256:{sha}"), grant)]
        }
    })
}

/// The hook of the dev shell `target` names, captured once as `jdix dev`
/// would, with the grant that pins that same text. A shell of another
/// project is refused, since its grant would be recorded under `root`.
/// The hook of `attribute` (empty for the default shell) in the flake in
/// `dir`, which is passed as a path: a `#` in it is not an attribute.
fn current_hook(
    ctx: &Context,
    root: &Path,
    dir: &Path,
    attribute: &str,
) -> Result<Option<(Grant, String)>> {
    let session = ctx.session()?;
    let captured = devenv::capture_dir_available(&session, dir, attribute)?;
    let target = if attribute.is_empty() {
        dir.display().to_string()
    } else {
        format!("{}#{attribute}", dir.display())
    };
    let Some((origin, grant)) = hook_grant(&captured)? else {
        return Ok(None);
    };
    if origin != root {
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
fn current_caches(ctx: &Context, root: &Path, start: &Path) -> Result<Vec<(NixConfig, NixConfig)>> {
    let mut sets = Vec::new();
    let within = || start.ancestors().take_while(|dir| dir.starts_with(root));
    if within().any(|dir| dir.join("flake.nix").is_file()) {
        let flake = source::open(
            &ctx.report(),
            false,
            &flakeref::FlakeRef::Local {
                path: start.to_owned(),
                git: None,
                params: Default::default(),
            },
        )?;
        sets.extend(flake_caches(&nix_config::read(&flake))?);
    }
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from);
    for dir in within() {
        for rel in super::settings::PROJECT_FILENAMES.iter().rev() {
            if super::settings::is_home_dotconfig_entry(dir, rel, home.as_deref()) {
                continue;
            }
            let file = dir.join(rel);
            if !file.is_file() {
                continue;
            }
            let (substituters, keys) = super::settings::read_project_caches(&file)?;
            if let Some(requested) = requested_caches(substituters, keys)? {
                sets.push(requested);
            }
        }
    }
    sets.dedup();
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

fn go_sum(root: &Path) -> Result<String> {
    let path = root.join("go.sum");
    let bytes =
        std::fs::read(&path).map_err(|err| Error::msg(format!("{}: {err}", path.display())))?;
    Ok(trust::sha256_hex(&bytes))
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
            caches_allowed_in(&store, &root, "x", requested, ask).unwrap()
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
        let err = hook_allowed_in(&store, &shell).unwrap_err().to_string();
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
        assert!(hook_allowed_in(&store, &shell).is_err());
        store.allow(&root, Grant::Project, "test").unwrap();
        assert!(hook_allowed_in(&store, &shell).unwrap());

        // A changed hook needs a new grant.
        let err = hook_allowed_in(&store, &captured(&root, "echo bye"))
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
        // Nothing to leave out needs no trust store.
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
