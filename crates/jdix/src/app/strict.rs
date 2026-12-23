//! Strict trust (`strict-trust`): nothing of a local project runs outside of the
//! sandbox before a yes to exactly what would run. That yes is recorded for a
//! flake and attribute, with a digest of the contents.
use super::trust::{self, Named, visible};
use super::{Context, Error, Result, dirs};
use jdix_flake::devenv::{self, Captured};
use jdix_flake::realise::{MARKER, Marker};
use jdix_flake::source::Flake;
use jdix_nix_build::{Installable as Select, ResolvedInstallable};
use jdix_trust::{Change, Contents, TrustStore, sha256_hex};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// Something of a project that would run.
pub struct Code {
    root: PathBuf,
    /// The flake's directory below `root`, or `.`.
    flake: String,
    attribute: String,
    /// What `jdix trust --attribute` takes to find it again.
    name: String,
    sha256: String,
    /// What a person is shown.
    text: String,
}

/// How far to go for a yes.
#[derive(Clone, Copy, PartialEq)]
pub enum Ask {
    /// Ask if a person can answer.
    Person,
    /// Never ask.
    No,
}

/// The digest of what would run. The kind keeps one from standing for another.
fn digest(kind: &str, contents: &Value) -> String {
    // Objects are sorted by key.
    let text = json!({ "format": 1, "kind": kind, "contents": contents }).to_string();
    sha256_hex(text.as_bytes())
}

/// The variables that carry code or steer jdix, mise, Nix or Go.
fn variables(captured: &Captured) -> Vec<&str> {
    let mut names = captured.code_bearing();
    names.extend(captured.steering());
    names.sort_unstable();
    names.dedup();
    names
}

/// The dev shell, or None for one without a local project. Its derivation
/// decides everything in it: the hook, the functions, the Bash that loads them,
/// the variables and each program and script that any of them names. The text of
/// the hook alone would not do, as a path in it is one below jdix's own root,
/// which can hold something else later. A change to a variable that is only data
/// asks again, too.
fn shell(ctx: &Context, captured: &Captured) -> Result<Option<Code>> {
    let Some(origin) = &captured.origin else {
        return Ok(None);
    };
    let root = dirs::root_from(ctx.config.root.as_deref())?;
    let marker = std::fs::read(captured.dir(&root).join(MARKER))?;
    let derivation = serde_json::from_slice::<Marker>(&marker)?.logical;
    let mut text = match captured.shell_hook() {
        Some(hook) => format!("shellHook:\n{}\n", hook.trim_end()),
        None => "It has no shellHook.\n".into(),
    };
    for name in variables(captured) {
        let value = match &captured.env["variables"][name]["value"] {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        text += &format!("{name}={value}\n");
    }
    text += &format!("Everything else in this shell counts, too: {derivation}\n");
    Ok(Some(Code {
        root: origin.root.clone(),
        flake: origin.flake.clone(),
        attribute: origin.attribute.clone(),
        name: shell_name(&origin.attribute),
        sha256: digest("shell", &json!(derivation)),
        text,
    }))
}

/// A package's dev shell is found by its short name: with the full one,
/// `--attribute` means the package.
fn shell_name(attribute: &str) -> String {
    let mut parts = attribute.splitn(3, '.');
    match (parts.next(), parts.next(), parts.next()) {
        (Some("packages" | "legacyPackages"), Some(_), Some(name)) => name.to_owned(),
        _ => attribute.to_owned(),
    }
}

/// The program of an app, or a package with all its outputs, or None for a
/// flake that is no local project. One yes covers every program of a package,
/// since the same store paths hold them.
fn installable(flake: &Flake, resolved: &ResolvedInstallable) -> Option<Code> {
    if flake.is_remote() {
        return None;
    }
    let closure = &resolved.closure;
    let app = closure.attribute.starts_with("apps.");
    let (sha256, text) = match &resolved.program {
        Some(program) if app => (digest("app", &json!(program)), format!("{program}\n")),
        _ => {
            let outputs = closure.outputs();
            let text = outputs.values().map(|path| format!("{path}\n")).collect();
            (digest("package", &json!(outputs)), text)
        }
    };
    Some(Code {
        root: flake.root.clone(),
        flake: match &*flake.flake_dir {
            "" => ".".into(),
            dir => dir.into(),
        },
        attribute: closure.attribute.clone(),
        name: closure.attribute.clone(),
        sha256,
        text,
    })
}

impl Code {
    fn contents(&self) -> Result<Contents> {
        Contents::new(&self.flake, &self.attribute, &self.sha256).map_err(trust::fail)
    }

    fn shown(&self) -> String {
        visible(&format!("{}#{}", self.root.display(), self.attribute))
    }

    /// Show the code, and record a yes to it. `Change::Contents` is for a
    /// command that names the project.
    fn ask(&self, store: &TrustStore, change: fn(Contents) -> Change) -> Result<bool> {
        eprintln!("{}:\n{}", self.shown(), visible(self.text.trim_end()));
        if let Some(foreign) = trust::foreign(&self.root, &self.flake) {
            eprintln!("{foreign}");
        }
        let yes = super::prompter()
            .confirm_trust(
                "Strict trust is on, and this code is new or has changed. Trust exactly this?",
                false,
            )?
            .is_yes();
        if yes {
            trust::change(store, &self.root, change(self.contents()?))?;
        }
        Ok(yes)
    }

    /// Whether the user said yes to exactly this. A no of the project or of the
    /// repository around it beats that.
    fn trusted(&self, store: &TrustStore) -> Result<bool> {
        if trust::ignored_or_not(store, &self.root)?.is_some() {
            return Ok(false);
        }
        store
            .contents_trusted(&self.root, &self.flake, &self.attribute, &self.sha256)
            .map_err(trust::fail)
    }

    /// Why this may not run, or None when it may.
    fn refusal(&self, store: &TrustStore, ask: Ask, path_source: bool) -> Result<Option<String>> {
        if self.trusted(store)? {
            return Ok(None);
        }
        if let Some(Some(ignored)) = trust::ignored_or_not(store, &self.root)? {
            return Ok(Some(ignored));
        }
        if ask == Ask::Person
            && super::prompter().can_ask()
            && self.ask(store, Change::AllowContents)?
        {
            return Ok(None);
        }
        let named = Named::source(&self.root, &self.flake, path_source);
        let foreign = match trust::foreign(&self.root, &self.flake) {
            Some(foreign) => format!(" {foreign}."),
            None => String::new(),
        };
        Ok(Some(format!(
            "strict trust is on, and the code of {} is new or has changed.{foreign} Review it, then run:\n  {}",
            self.shown(),
            named.trust(&format!("--attribute {} ", trust::shell_word(&self.name)))
        )))
    }

    fn check(&self, path_source: bool) -> Result<()> {
        match self.refusal(&trust::store()?, Ask::Person, path_source)? {
            Some(why) => Err(Error::msg(why)),
            None => Ok(()),
        }
    }
}

fn is_path(reference: Option<&str>) -> bool {
    reference.is_some_and(|text| text.starts_with("path:"))
}

/// Fail unless all of the dev shell may run. True when strict trust decided:
/// not when it is off, or for a flake that is no local project.
pub fn check_shell(ctx: &Context, captured: &Captured, reference: Option<&str>) -> Result<bool> {
    if !ctx.config.strict_trust {
        return Ok(false);
    }
    match shell(ctx, captured)? {
        Some(code) => code.check(is_path(reference)).map(|()| true),
        None => Ok(false),
    }
}

/// Fail unless what `resolved` selects may run.
pub fn check(ctx: &Context, flake: &Flake, resolved: &ResolvedInstallable) -> Result<()> {
    let code = ctx
        .config
        .strict_trust
        .then(|| installable(flake, resolved))
        .flatten();
    // Only `path:` leaves Git out at the top of a worktree.
    code.map_or(Ok(()), |code| code.check(flake.git.is_none()))
}

/// Without a yes to the dev shell, leave out its Bash, its functions and the
/// variables that carry code or steer, whatever grants there are. Returns a
/// warning if there are any, or None when strict trust doesn't decide.
pub fn data_only(
    ctx: &Context,
    captured: &mut Captured,
    reference: Option<&str>,
    ask: Ask,
) -> Result<Option<Vec<String>>> {
    if !ctx.config.strict_trust {
        return Ok(None);
    }
    let Some(code) = shell(ctx, captured)? else {
        return Ok(None);
    };
    let mut data = Captured {
        env: captured.env.clone(),
        outputs: captured.outputs.clone(),
        prefix: captured.prefix.clone(),
        origin: captured.origin.clone(),
    };
    let mut left_out = data.data_only(&[]);
    if let Some(vars) = data.env["variables"].as_object_mut() {
        vars.remove("BASH");
    }
    if data.env["bashFunctions"]
        .as_object()
        .is_some_and(|functions| !functions.is_empty())
    {
        data.env["bashFunctions"] = json!({});
        left_out.push("its functions".into());
    }
    let why = match left_out.is_empty() {
        true => None,
        false => match code.refusal(&trust::store()?, ask, is_path(reference))? {
            None => return Ok(Some(Vec::new())),
            why => why,
        },
    };
    *captured = data;
    Ok(Some(
        why.into_iter()
            .map(|why| {
                format!(
                    "left out {} from the dev shell: {why}",
                    visible(&left_out.join(", "))
                )
            })
            .collect(),
    ))
}

/// `jdix trust` with strict trust: a yes to `attribute` as it is now, or to the
/// default dev shell. On a terminal it asks. Returns false after a no.
pub fn trust_now(
    ctx: &Context,
    store: &TrustStore,
    (root, flake): (&Path, &jdix_flake::flakeref::FlakeRef),
    attribute: Option<&str>,
) -> Result<bool> {
    let session = ctx.session()?;
    let attribute = attribute.unwrap_or_default();
    let select = match attribute.split('.').next() {
        Some("apps") => Some(Select::App(Some(attribute))),
        Some("packages" | "legacyPackages") => Some(Select::Package(attribute)),
        _ => None,
    };
    let code = match select {
        Some(select) => {
            let fetches = session.fetches();
            let evaluation = session.evaluate_available(flake, select, &fetches)?;
            installable(&evaluation.flake, &evaluation.resolved)
        }
        None => {
            let captured = devenv::capture_flake_available(&session, flake, attribute)?;
            shell(ctx, &captured)?
        }
    }
    .ok_or_else(|| Error::msg("this flake is not a local project"))?;
    if code.root != root {
        return Err(Error::msg(format!(
            "{} belongs to the project {}, not {}",
            code.shown(),
            visible(&code.root.display().to_string()),
            visible(&root.display().to_string())
        )));
    }
    if super::prompter().can_ask() {
        if code.trusted(store)? {
            println!("exactly this code of {} was already trusted", code.shown());
            return Ok(true);
        }
        if !code.ask(store, Change::Contents)? {
            println!("nothing was recorded for {}", code.shown());
            return Ok(false);
        }
    } else {
        trust::change(store, root, Change::Contents(code.contents()?))?;
    }
    println!("trusted exactly the current code of {}", code.shown());
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_digest_is_for_one_kind_and_contents() {
        let of = |kind, contents| digest(kind, &json!(contents));
        assert_eq!(of("app", "/a"), of("app", "/a"));
        assert_ne!(of("app", "/a"), of("shell", "/a"));
        assert_ne!(of("app", "/a"), of("app", "/b"));
    }
}
