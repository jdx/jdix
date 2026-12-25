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
use std::sync::atomic::{AtomicBool, Ordering};

static ON: AtomicBool = AtomicBool::new(false);

/// Tell messages whether strict trust is on, since that decides which commands
/// they can name.
pub fn tell(ctx: &Context) {
    ON.store(undecided(ctx), Ordering::Relaxed);
}

/// The same when nobody can tell.
pub fn assume() {
    ON.store(true, Ordering::Relaxed);
}

pub fn is_on() -> bool {
    ON.load(Ordering::Relaxed)
}

/// Something of a project that would run.
pub struct Code {
    root: PathBuf,
    /// The flake's directory below `root`, or `.`.
    flake: String,
    attribute: String,
    /// `dev shell`, `app` or `package`.
    kind: &'static str,
    /// What `jdix trust --attribute` takes to find exactly this again.
    name: Option<String>,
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
    // Objects are sorted by key, or a yes would not be found again.
    let contents = json!({ "format": 1, "kind": kind, "contents": contents });
    let text = super::sorted(contents).to_string();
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
        kind: "dev shell",
        name: Some(match kind_of(&origin.attribute) {
            Some(Kind::Shell) => origin.attribute.clone(),
            _ => format!(".{}", origin.attribute),
        }),
        sha256: digest("shell", &json!(derivation)),
        text,
    }))
}

enum Kind {
    Shell,
    App,
    Package,
}

/// What `jdix trust --attribute` takes a full attribute for. It then means only
/// that one. A project can have the same names in several places, so a short
/// name can lead to other code. With a dot before it, any attribute means its
/// dev shell.
fn kind_of(attribute: &str) -> Option<Kind> {
    match attribute.split('.').next() {
        Some("devShells" | "devShell") => Some(Kind::Shell),
        Some("apps" | "defaultApp") => Some(Kind::App),
        Some("packages" | "legacyPackages" | "defaultPackage") => Some(Kind::Package),
        _ => None,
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
    let kind = kind_of(&closure.attribute);
    let app = matches!(kind, Some(Kind::App));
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
        kind: if app { "app" } else { "package" },
        name: match kind {
            Some(Kind::App) => resolved.program.is_some(),
            Some(Kind::Package) => true,
            Some(Kind::Shell) | None => false,
        }
        .then(|| closure.attribute.clone()),
        sha256,
        text,
    })
}

impl Code {
    fn contents(&self) -> Result<Contents> {
        Contents::new(&self.flake, &self.attribute, &self.sha256).map_err(trust::fail)
    }

    fn shown(&self) -> String {
        let shown = format!(
            "the {} {}#{}",
            self.kind,
            match &*self.flake {
                "." => self.root.clone(),
                dir => self.root.join(dir),
            }
            .display(),
            self.attribute
        );
        visible(&shown)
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
    /// repository around it beats that, also one that came just now.
    fn trusted(&self, store: &TrustStore) -> Result<bool> {
        let trusted = store
            .contents_trusted(&self.root, &self.flake, &self.attribute, &self.sha256)
            .map_err(trust::fail);
        Ok(trust::ignored_or_not(store, &self.root)?.is_none() && trusted?)
    }

    /// Why this may not run, or None when it may.
    fn refusal(&self, store: &TrustStore, ask: Ask, path_source: bool) -> Result<Option<String>> {
        if self.trusted(store)? {
            return Ok(None);
        }
        let ignored = || Ok::<_, Error>(trust::ignored_or_not(store, &self.root)?.flatten());
        if let Some(ignored) = ignored()? {
            return Ok(Some(ignored));
        }
        if ask == Ask::Person
            && super::asks_about_code()
            && self.ask(store, Change::AllowContents)?
        {
            if self.trusted(store)? {
                return Ok(None);
            }
            if let Some(ignored) = ignored()? {
                return Ok(Some(ignored));
            }
        }
        let foreign = match trust::foreign(&self.root, &self.flake) {
            Some(foreign) => format!(" {foreign}."),
            None => String::new(),
        };
        let how = match self.command(path_source) {
            Some(command) => format!("Review it, then run:\n  {command}"),
            None => "Run the same command on a terminal to review it".into(),
        };
        Ok(Some(format!(
            "strict trust is on, and the code of {} is new or has changed.{foreign} {how}",
            self.shown(),
        )))
    }

    /// The command that allows exactly this.
    fn command(&self, path_source: bool) -> Option<String> {
        let name = trust::shell_word(self.name.as_ref()?);
        let args = format!("--attribute {name} --digest {} ", self.sha256);
        Some(Named::flake(&self.root, &self.flake, path_source).trust(&args))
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
    if !undecided(ctx) {
        return Ok(false);
    }
    let Some(code) = shell(ctx, captured)? else {
        return Ok(false);
    };
    known(ctx)?;
    code.check(is_path(reference)).map(|()| true)
}

/// Whether strict trust is on, or can't be known.
pub fn undecided(ctx: &Context) -> bool {
    ctx.config.strict_trust || ctx.config.strict_trust_unknown.is_some()
}

/// Fail when nobody can tell whether strict trust is on. What runs none of a
/// project's code works anyway.
pub fn known(ctx: &Context) -> Result<()> {
    match &ctx.config.strict_trust_unknown {
        Some(why) => Err(Error::msg(why)),
        None => Ok(()),
    }
}

/// Fail unless what `resolved` selects may run.
pub fn check(ctx: &Context, flake: &Flake, resolved: &ResolvedInstallable) -> Result<()> {
    if !undecided(ctx) {
        return Ok(());
    }
    let Some(code) = installable(flake, resolved) else {
        return Ok(());
    };
    known(ctx)?;
    // Only `path:` leaves Git out at the top of a worktree.
    code.check(flake.git.is_none())
}

pub fn copy(captured: &Captured) -> Captured {
    Captured {
        env: captured.env.clone(),
        outputs: captured.outputs.clone(),
        prefix: captured.prefix.clone(),
        origin: captured.origin.clone(),
    }
}

/// Leave out the dev shell's own Bash and its functions, whatever grants there
/// are.
pub fn without_bash(captured: &mut Captured) {
    if let Some(vars) = captured.env["variables"].as_object_mut() {
        vars.remove("BASH");
    }
    captured.env["bashFunctions"] = json!({});
}

/// How many functions the dev shell has.
pub fn functions(captured: &Captured) -> usize {
    let functions = captured.env["bashFunctions"].as_object();
    functions.map_or(0, serde_json::Map::len)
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
    if !undecided(ctx) {
        return Ok(None);
    }
    let Some(code) = shell(ctx, captured)? else {
        return Ok(None);
    };
    known(ctx)?;
    let mut data = copy(captured);
    let mut left_out = data.data_only(&[]);
    if functions(captured) > 0 {
        left_out.push("its functions".into());
    }
    let why = match left_out.is_empty() {
        // Only `BASH`, `SHELL` and `XDG_DATA_DIRS`, which nobody is asked or told
        // about.
        true if trust::store().is_ok_and(|store| code.trusted(&store).unwrap_or(false)) => {
            return Ok(Some(Vec::new()));
        }
        true => {
            trust::warn_unread(&code.root);
            None
        }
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
/// default dev shell. With a digest, only to that code. On a terminal it asks,
/// and without one it needs the digest: nobody else sees that something is
/// trusted that no message showed. Returns false after a no.
pub fn trust_now(
    ctx: &Context,
    store: &TrustStore,
    (root, flake): (&Path, &jdix_flake::flakeref::FlakeRef),
    attribute: Option<&str>,
    digest: Option<&str>,
    path_source: bool,
) -> Result<bool> {
    let session = ctx.session()?;
    let attribute = attribute.unwrap_or_default();
    let kind = kind_of(attribute);
    // With a dot, no other attribute with this name at its end is found.
    let exact = match kind {
        Some(_) => format!(".{attribute}"),
        None => attribute.to_owned(),
    };
    let select = match kind {
        Some(Kind::App) => Some(Select::App(Some(&exact))),
        Some(Kind::Package) => Some(Select::Package(&exact)),
        Some(Kind::Shell) | None => None,
    };
    let code = match select {
        Some(select) => {
            let fetches = session.fetches();
            let evaluation = session.evaluate_available(flake, select, &fetches)?;
            installable(&evaluation.flake, &evaluation.resolved)
        }
        None => {
            let captured = devenv::capture_flake_available(&session, flake, &exact)
                .map_err(|err| trust::strict_hint(attribute, err.into()))?;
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
    if let Some(digest) = digest
        && !digest.eq_ignore_ascii_case(&code.sha256)
    {
        return Err(Error::msg(format!(
            "nothing was recorded: the code of {} is not the one with the digest {}. It has changed, or the digest is for something else. Run the refused command again to see what to review",
            code.shown(),
            visible(digest)
        )));
    }
    let asks = super::asks_about_code();
    if (asks || digest.is_none()) && code.trusted(store)? {
        println!("exactly this code of {} was already trusted", code.shown());
        return Ok(true);
    }
    if asks {
        if !code.ask(store, Change::Contents)? {
            println!("nothing was recorded for {}", code.shown());
            return Ok(false);
        }
    } else if digest.is_some() {
        trust::change(store, root, Change::Contents(code.contents()?))?;
    } else {
        eprintln!("{}:\n{}", code.shown(), visible(code.text.trim_end()));
        let how = match code.command(path_source) {
            Some(command) => format!("run:\n  {command}"),
            None => "run the same command on a terminal".into(),
        };
        return Err(Error::msg(format!(
            "nothing was recorded: strict trust is on, and without a terminal it needs the digest of the code. Review the code of {} above, then {how}",
            code.shown()
        )));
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
