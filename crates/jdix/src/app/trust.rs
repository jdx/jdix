//! `jdix trust`, and the checks that consult the shared grant store: a dev
//! shell's `shellHook` and a project's caches. The store and its grammar
//! live in `mise_pkg_flake::trust`, shared with `mise trust`.
use super::native::Trust;
use super::{Context, Error, Result};
use mise_pkg_flake::devenv::{self, Captured};
use mise_pkg_flake::trust::{
    self, AllowRequest, BareKind, Grant, NixConfig, ProjectGrants, Revoke, TrustStore,
};
use mise_pkg_flake::{flakeref, nix_config, source};
use std::collections::BTreeMap;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

/// What `via` records for grants written here.
const VIA: &str = "jdix trust";

fn store() -> Result<TrustStore> {
    TrustStore::from_env().map_err(fail)
}

fn fail(err: trust::Error) -> Error {
    Error::msg(err.to_string())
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
    } else {
        devenv::quote(text)
    }
}

/// The command that records `grant`, with `jdix trust <root>` first when
/// the project itself is not trusted yet.
pub fn allow_command(root: &Path, grant: &Grant, project: bool) -> String {
    let root = shell_word(&root.display().to_string());
    let allow = format!(
        "jdix trust --allow {} {root}",
        shell_word(&grant.to_string())
    );
    if project {
        allow
    } else {
        format!("jdix trust {root} && {allow}")
    }
}

/// The answer to a trust prompt.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    No,
    Once,
    Always,
}

/// Ask on the terminal, offering `always` only when it can be recorded.
/// Without a terminal, the answer is no.
pub fn ask(question: &str, always: bool) -> Result<Answer> {
    if !(std::io::stdin().is_terminal() && std::io::stderr().is_terminal()) {
        return Ok(Answer::No);
    }
    let choices = if always { "[y/N/always]" } else { "[y/N]" };
    eprint!("{question} {choices} ");
    std::io::stderr().flush()?;
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer)?;
    Ok(match answer.trim() {
        "y" | "Y" | "yes" => Answer::Once,
        "always" if always => Answer::Always,
        _ => Answer::No,
    })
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

/// Whether the project's grants cover `requested`; on a terminal, ask.
/// `what` names who asks, as in "flake 'path:/src'".
pub fn caches_allowed(root: &Path, what: &str, requested: &NixConfig) -> Result<bool> {
    let grants = grants(root)?;
    if grants.nix_config(requested).is_some() {
        return Ok(true);
    }
    let mut question = format!("{what} asks to use these caches and keys:\n");
    for url in requested.substituters() {
        question += &format!("  substituter {url}\n");
    }
    for key in requested.trusted_public_keys() {
        question += &format!("  trusted-public-key {key}\n");
    }
    question += "Use them?";
    match ask(&question, grants.project().is_some())? {
        Answer::No => Ok(false),
        Answer::Once => Ok(true),
        Answer::Always => {
            store()?
                .allow(root, Grant::NixConfig(requested.clone()), VIA)
                .map_err(fail)?;
            Ok(true)
        }
    }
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
/// exact hook, else a terminal answer. Without either, fail with the
/// command that records the grant.
pub fn hook_allowed(captured: &Captured) -> Result<bool> {
    if captured.shell_hook().is_none() {
        return Ok(false);
    }
    hook_allowed_in(&store()?, captured)
}

fn hook_allowed_in(store: &TrustStore, captured: &Captured) -> Result<bool> {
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
    let tty = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    if tty {
        eprintln!(
            "{}#{attribute} has a shellHook that jdix has not been allowed to run:\n{}\n",
            root.display(),
            hook.trim_end()
        );
        match ask("Run it?", grants.project().is_some())? {
            Answer::Once => return Ok(true),
            Answer::Always => {
                store.allow(&root, grant, VIA).map_err(fail)?;
                return Ok(true);
            }
            Answer::No => {}
        }
    }
    Err(Error::msg(format!(
        "not running the shellHook of {}#{attribute}: it is not trusted.\nReview it in 'jdix env --json' (variable shellHook), then allow it with:\n  {}",
        root.display(),
        allow_command(&root, &grant, grants.project().is_some())
    )))
}

pub fn trust(ctx: &Context, cmd: Trust) -> Result<()> {
    let root = source::project_root(cmd.path.as_deref().unwrap_or(Path::new(".")))?;
    let store = store()?;
    let changes = !cmd.allow.is_empty() || !cmd.revoke.is_empty();
    if cmd.untrust && (changes || cmd.show) {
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
    if !changes && !cmd.show {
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
                let sets = current_caches(ctx, &root, cmd.path.as_deref())?;
                match sets.iter().find(|set| set.digest() == digest) {
                    Some(set) => set.grant_for_digest(&digest).map_err(fail)?,
                    None => {
                        return Err(Error::msg(format!(
                            "nix-config=sha256:{digest} is not what {} asks for now{}",
                            root.display(),
                            sets.iter()
                                .map(|set| format!(
                                    "\n  current: nix-config=sha256:{}",
                                    set.digest()
                                ))
                                .collect::<String>()
                        )));
                    }
                }
            }
            AllowRequest::Bare(kind) => match bare(ctx, &root, kind)? {
                Some(grant) => grant,
                None => {
                    println!("nothing allowed for {arg}");
                    continue;
                }
            },
        };
        allow(&store, &root, grant)?;
    }
    if cmd.show {
        show(&store, &root)?;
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

fn show(store: &TrustStore, root: &Path) -> Result<()> {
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

/// Refuse a pinned grant whose pin is not the current artifact's.
fn check_pin(ctx: &Context, root: &Path, grant: Grant) -> Result<Grant> {
    match &grant {
        Grant::Hook {
            flake,
            attribute,
            sha256,
        } => {
            let current = current_hook(ctx, root, flake, Some(attribute))?;
            match &current {
                Some(Grant::Hook { sha256: actual, .. }) if actual == sha256 => Ok(grant),
                Some(Grant::Hook { sha256: actual, .. }) => Err(fail(trust::Error::PinMismatch {
                    expected: sha256.clone(),
                    actual: actual.clone(),
                })),
                _ => Err(Error::msg(format!(
                    "{flake}#{attribute} has no shellHook to allow"
                ))),
            }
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

/// Show the current artifact of a bare kind and pin it after `y`.
fn bare(ctx: &Context, root: &Path, kind: BareKind) -> Result<Option<Grant>> {
    if !(std::io::stdin().is_terminal() && std::io::stderr().is_terminal()) {
        return Err(Error::msg(
            "a bare grant needs a terminal to confirm it; pass the pinned form instead",
        ));
    }
    let grant = match kind {
        BareKind::Hook => {
            let Some(grant) = current_hook(ctx, root, ".", None)? else {
                return Err(Error::msg(format!(
                    "the default dev shell of {} has no shellHook",
                    root.display()
                )));
            };
            let hook = shown_hook(ctx, root)?;
            eprintln!("{}\n", hook.trim_end());
            grant
        }
        BareKind::NixConfig => {
            let mut sets = current_caches(ctx, root, None)?;
            if sets.len() > 1 {
                return Err(Error::msg(
                    "the flake and jdix.toml ask for different caches; allow one with nix-config=sha256:<digest>",
                ));
            }
            let set = sets.remove(0);
            for url in set.substituters() {
                eprintln!("  substituter {url}");
            }
            for key in set.trusted_public_keys() {
                eprintln!("  trusted-public-key {key}");
            }
            Grant::NixConfig(set)
        }
        BareKind::GoProxy => {
            let sha = go_sum(root)?;
            eprintln!("go.sum sha256:{sha}");
            Grant::go_proxy_sum(&sha).map_err(fail)?
        }
    };
    Ok((ask(&format!("Allow {grant}?"), false)? == Answer::Once).then_some(grant))
}

/// The dev shell of `<root>/<flake>#<attribute>`, captured as `jdix dev`
/// would.
fn capture(ctx: &Context, root: &Path, flake: &str, attribute: Option<&str>) -> Result<Captured> {
    let dir = if flake == "." {
        root.to_owned()
    } else {
        root.join(flake)
    };
    let mut text = dir.display().to_string();
    if let Some(attribute) = attribute {
        text = format!("{text}#{attribute}");
    }
    let session = ctx.session()?;
    Ok(devenv::capture(&session, Some(&text))?)
}

fn current_hook(
    ctx: &Context,
    root: &Path,
    flake: &str,
    attribute: Option<&str>,
) -> Result<Option<Grant>> {
    let captured = capture(ctx, root, flake, attribute)?;
    Ok(hook_grant(&captured)?.map(|(_, grant)| grant))
}

fn shown_hook(ctx: &Context, root: &Path) -> Result<String> {
    let captured = capture(ctx, root, ".", None)?;
    Ok(captured.shell_hook().unwrap_or_default().to_owned())
}

/// The cache sets the project asks for: the flake's `nixConfig` and the
/// nearest `jdix.toml` at or above `path` (default: the root).
fn current_caches(ctx: &Context, root: &Path, path: Option<&Path>) -> Result<Vec<NixConfig>> {
    let mut sets = Vec::new();
    if root.join("flake.nix").is_file() {
        let flake = source::open(
            &ctx.report(),
            false,
            &flakeref::FlakeRef::Local {
                path: root.to_owned(),
                git: None,
            },
        )?;
        sets.extend(flake_caches(&nix_config::read(&flake))?);
    }
    let start = path.map_or_else(|| root.to_owned(), Path::to_owned);
    let start = std::path::absolute(start)?;
    if let Some(file) = start
        .ancestors()
        .take_while(|dir| dir.starts_with(root))
        .map(|dir| dir.join("jdix.toml"))
        .find(|file| file.is_file())
    {
        let (substituters, keys) = super::config::Native::read(&file)?
            .unwrap_or_default()
            .caches();
        sets.extend(requested_caches(substituters, keys)?);
    }
    sets.dedup();
    if sets.is_empty() {
        return Err(Error::msg(format!(
            "{} asks for no caches or keys",
            root.display()
        )));
    }
    Ok(sets)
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
    fn flake_caches_join_plain_and_extra_settings() {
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
