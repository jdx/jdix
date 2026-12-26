//! Whether the code of a project may run. Every command asks here, so that one
//! place decides, in this order:
//!
//! 1. A project that the user ignores never runs, whoever asks.
//! 2. With strict trust, [strict] decides.
//! 3. One that the user trusted runs.
//! 4. One that isn't the user's own needs a yes in so many words.
//! 5. CI trusts it for this run, and records nothing.
//! 6. A command that a person types trusts it, records that and says so. See
//!    [Who::now] for what counts as that.
//! 7. For any other, a `shellHook` needs an answer, and `jdix env` and `jdix x`
//!    leave out the functions and the variables that carry code or steer.
//!
//! What ran without a question in every release, such as `jdix run`, needs no
//! answer in 4 and 7 either.
use super::strict;
use super::trust::{self, Named, Standing, fail, shown, visible};
use super::{Context, Error, Result, warn};
use jdix_flake::devenv::Captured;
use jdix_flake::flakeref::{FlakeRef, Installable};
use jdix_flake::source::{self, Flake};
use jdix_nix_build::LocalFlake;
use jdix_trust::{Answer, Change, TrustStore, check_owner};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

/// The project whose code would run.
pub struct Source<'a> {
    root: &'a Path,
    /// The flake's directory below `root`, or `.`.
    flake: &'a str,
    /// Whether the user named it with `path:`.
    path_source: bool,
    /// All of its files. None only in tests.
    files: Option<&'a LocalFlake>,
}

impl<'a> Source<'a> {
    /// None for a flake that is no local project.
    pub fn new(flake: &'a Flake) -> Option<Self> {
        (!flake.is_remote()).then(|| Self {
            root: &flake.root,
            flake: match &*flake.flake_dir {
                "" => ".",
                dir => dir,
            },
            // Only `path:` leaves Git out at the top of a worktree.
            path_source: flake.git.is_none(),
            files: Some(&flake.snapshot),
        })
    }

    /// How to trust it, with every no that stands in the way.
    fn command(&self, standing: &Standing) -> String {
        let named = Named::source(self.root, self.flake, self.path_source);
        let name = |root: &Path| match root == self.root {
            true => named.clone(),
            false => Named::path(root),
        };
        let nos: Vec<Named> = standing.nos.iter().map(|no| name(&no.root)).collect();
        match nos.is_empty() {
            true => named.trust(""),
            false => trust::chain(&nos.iter().map(|named| (named, "")).collect::<Vec<_>>()),
        }
    }

    /// Why nothing may trust this unasked: it isn't the user's own, or nobody can
    /// tell. `around` is the project that would be trusted.
    ///
    /// Only with `whole` this looks at every file, which takes a while in a large
    /// project. Without it, None allows nothing: it is for messages alone.
    fn foreign(&self, around: &Path, whole: bool) -> Option<String> {
        let unknown = |what: &dyn std::fmt::Display| {
            Some(format!(
                "nobody can tell whose {} is ({what})",
                shown(around)
            ))
        };
        let Some(home) = std::env::home_dir().filter(|home| home.is_absolute()) else {
            return unknown(&"there is no home directory");
        };
        let dir = match self.flake {
            "." => self.root.to_owned(),
            dir => self.root.join(dir),
        };
        let mut files = trust::own_files(around, &dir);
        // A yes is for all of the repository, not only this part of it.
        if around != self.root {
            files.extend(trust::own_files(around, around));
        }
        if around != self.root && whole {
            match super::flake::git_files(around) {
                Ok(tracked) => files.extend(tracked),
                Err(err) => return unknown(&err),
            }
        }
        match git_files(around) {
            Ok(git) => files.extend(git),
            Err(err) => return unknown(&err),
        }
        if let Some(flake) = self.files.filter(|_| whole) {
            match flake.source() {
                Ok(source) => files.extend(source.entries().map(|(path, _)| {
                    use std::os::unix::ffi::OsStrExt;
                    self.root.join(std::ffi::OsStr::from_bytes(path))
                })),
                Err(err) => return unknown(&err),
            }
        }
        let err = check_owner(around, Some(&home), files).err()?;
        Some(visible(&err.to_string()).replace('\n', "\\n"))
    }
}

/// What decides which files a repository has. In a linked worktree or a
/// submodule, `.git` is a file that names another directory, which can be another
/// account's.
fn git_files(root: &Path) -> std::io::Result<Vec<PathBuf>> {
    let git = root.join(".git");
    match git.metadata() {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return Ok(["HEAD", "index"].map(|name| git.join(name)).into()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    }
    let text = std::fs::read(&git)?;
    let text = text.strip_suffix(b"\n").unwrap_or(&text);
    let dir = text
        .strip_prefix(b"gitdir: ")
        .ok_or_else(|| std::io::Error::other("its .git file names no directory"))?;
    use std::os::unix::ffi::OsStrExt;
    let dir = root.join(std::ffi::OsStr::from_bytes(dir));
    if !dir.is_dir() {
        return Err(std::io::Error::other("its Git directory is missing"));
    }
    Ok(["HEAD", "index", "commondir"]
        .map(|name| dir.join(name))
        .into())
}

/// Who runs the command.
#[derive(Clone, Copy, Default)]
pub struct Who {
    ci: bool,
    /// The command, if a person typed it.
    typed: Option<&'static str>,
    can_ask: bool,
}

impl Who {
    fn now(ctx: &Context) -> Self {
        // A unit test has nobody.
        if cfg!(test) {
            return Self::default();
        }
        Self {
            ci: jdix_ui::Situation::detect().ci,
            typed: ctx.typed.filter(|_| a_person_types()),
            can_ask: super::asks_about_code(),
        }
    }
}

/// Whether a person typed this command, whichever it is.
fn a_person_types() -> bool {
    // `eval "$(jdix env)"` has two terminals.
    let alone = || std::io::stdout().is_terminal() && leads_terminal();
    let hidden = || jdix_ui::signs_turned_off(|name| std::env::var_os(name));
    super::asks_about_code() && alone() && !hidden()
}

/// Whether this process leads the terminal's foreground process group. A shell
/// makes each command that somebody types the leader of a group. What `make` or
/// a script starts is in the group of that program. This can't tell a typed
/// command from what a shell function or `PROMPT_COMMAND` starts.
fn leads_terminal() -> bool {
    let group = rustix::termios::tcgetpgrp(std::io::stdin());
    group.is_ok_and(|group| group == rustix::process::getpid())
}

#[derive(Debug, PartialEq)]
enum Verdict {
    Trusted,
    /// In CI: for this run, and nothing is recorded.
    ThisRun,
    /// For a typed command: to be recorded.
    Record(&'static str),
    /// The user chose that, with the text that says so.
    Ignored(String),
    /// The user may have chosen that, with the text that says so.
    Unclear(String),
    /// Not the user's own, and why.
    Foreign(String),
    Untrusted,
}

/// Decide without strict trust, and say what stands. The answer of a Git
/// repository around a `path:` source counts as well as the source's own.
/// `asks` tells whether a person is asked next, who should know all about whose
/// project it is.
fn decide(
    store: &TrustStore,
    source: &Source<'_>,
    who: Who,
    asks: bool,
) -> Result<(Verdict, Standing)> {
    let around = trust::env_project(source.root)?;
    let standing = trust::standing_of(store, source.root, around.clone())?;
    let mut trusted = false;
    if standing.nos.is_empty() {
        // A no that comes from now on is seen by [trust::not_ignored_in], before
        // anything starts.
        for root in [&*around, source.root] {
            trusted |= store.answer(root).map_err(fail)? == Some(Answer::Trusted);
        }
    }
    // Without anything below that could say yes, it only changes a message, which
    // isn't worth a look at every file each time that somebody enters it.
    let whole = who.ci || who.typed.is_some() || asks;
    // The only place that says which no is a lasting one. After any other, a
    // typed command or CI trusts the project again.
    let verdict = if let Some(ignored) = standing.ignored() {
        Verdict::Ignored(ignored)
    } else if let Some(why) = standing.lasting() {
        Verdict::Unclear(why)
    } else if trusted {
        Verdict::Trusted
    } else if let Some(why) = source.foreign(&around, whole) {
        Verdict::Foreign(why)
    } else if who.ci {
        Verdict::ThisRun
    } else if let Some(command) = who.typed {
        Verdict::Record(command)
    } else {
        Verdict::Untrusted
    };
    Ok((verdict, standing))
}

/// Record a yes that ends each no but an ignore. One that came just now, for the
/// source or for the repository around it, makes this fail.
fn record(store: &TrustStore, source: &Source<'_>, standing: &Standing) -> Result<PathBuf> {
    trust::not_ignored_in(store, source.root)?;
    let around = trust::env_project(source.root)?;
    let others = standing.nos.iter().map(|no| &no.root);
    for root in std::iter::once(&around).chain(others.filter(|root| **root != around)) {
        trust::change(store, root, Change::AllowAll)?;
    }
    Ok(around)
}

fn tell(text: &str) {
    jdix_ui::progress::eprintln(text);
}

/// [record] for a typed command, which says so.
fn record_typed(
    store: &TrustStore,
    source: &Source<'_>,
    standing: &Standing,
    command: &str,
) -> Result<()> {
    let root = record(store, source, standing)?;
    tell(&format!(
        "jdix trusted {} because you ran '{command}' there. Its code can now run as you, also when you enter it. Undo with: {}",
        shown(&root),
        Named::path(&root).trust("--untrust ")
    ));
    Ok(())
}

/// Says so once for each project: builders and variables both ask.
fn tell_ci(source: &Source<'_>) -> Result<()> {
    static SAID: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
    let root = trust::env_project(source.root)?;
    let mut said = SAID.lock().unwrap_or_else(PoisonError::into_inner);
    if !said.contains(&root) {
        tell(&format!(
            "jdix: CI is set, so {} is trusted for this run",
            shown(&root)
        ));
        said.push(root);
    }
    Ok(())
}

/// The root of the project that a reference selects, before it is read. None if
/// that isn't clear yet.
fn root_of(flake: &FlakeRef) -> Option<PathBuf> {
    let FlakeRef::Local { path, git, .. } = flake else {
        return None;
    };
    match source::selected_dir(flake).ok()? {
        Some(selected) => Some(selected.root),
        None if *git == Some(false) => path.canonicalize().ok(),
        None => source::project_root(path).ok(),
    }
}

/// Fail for an ignored project before anything of it is evaluated or built.
pub fn before(installable: &Installable) -> Result<()> {
    let Installable::Flake { flake, .. } = installable else {
        return Ok(());
    };
    root_of(flake).map_or(Ok(()), |root| {
        // As [so_far].
        trust::not_ignored(&root, false)
    })
}

/// Fail if the project is ignored, just before a program of it starts.
pub fn still(flake: &Flake) -> Result<()> {
    check(flake, true)
}

/// [still] while something else comes before the program, which looks again.
pub fn so_far(flake: &Flake) -> Result<()> {
    check(flake, false)
}

fn check(flake: &Flake, warns: bool) -> Result<()> {
    match flake.is_remote() {
        true => Ok(()),
        false => trust::not_ignored(&flake.root, warns),
    }
}

/// For what runs without an answer: `jdix run`, `jdix x REF`, and a dev shell
/// without a hook. Only an ignored project is refused. A typed command trusts
/// the project.
pub fn program(ctx: &Context, flake: &Flake) -> Result<()> {
    let Some(source) = Source::new(flake) else {
        return Ok(());
    };
    so_far(flake)?;
    typed(ctx, &source);
    still(flake)
}

/// Trust the project of a build that a person typed. A build runs nothing
/// outside of the sandbox, so it goes on in any case.
pub fn build(ctx: &Context, flake: &Flake) {
    if let Some(source) = Source::new(flake) {
        typed(ctx, &source);
    }
}

fn typed(ctx: &Context, source: &Source<'_>) {
    let who = Who::now(ctx);
    if who.typed.is_none() || strict::undecided(ctx) {
        return;
    }
    let decided = trust::store()
        .and_then(|store| decide(&store, source, who, false).map(|decided| (store, decided)));
    match decided {
        Ok((store, (Verdict::Record(command), standing))) => {
            if let Err(err) = record_typed(&store, source, &standing, command) {
                warn(&format!("could not trust {}: {err}", shown(source.root)));
            }
        }
        Ok(_) => {}
        // [still] can say the same.
        Err(err) => trust::warn_once(&err.to_string()),
    }
}

/// Whether to run the dev shell's `shellHook`, without strict trust. An error if
/// the shell must not start.
pub fn hook(ctx: &Context, captured: &Captured, flake: &Flake) -> Result<bool> {
    let Some(source) = Source::new(flake) else {
        // Nothing can hold an answer for it, and the user named it.
        return match strict::undecided(ctx) {
            true => trust::hook_once(captured),
            false => Ok(captured.shell_hook().is_some()),
        };
    };
    if captured.shell_hook().is_none() {
        program(ctx, flake)?;
        return Ok(false);
    }
    let store = trust::store()?;
    let runs = hook_in(&store, captured, &source, Who::now(ctx))?;
    // Also one that came during a question.
    trust::not_ignored_in(&store, source.root)?;
    Ok(runs)
}

fn hook_in(store: &TrustStore, captured: &Captured, source: &Source<'_>, who: Who) -> Result<bool> {
    // An answer from an earlier release, for exactly this text.
    if trust::hook_granted(store, captured)? {
        return Ok(true);
    }
    let attribute = captured.origin.as_ref().map_or("", |o| &*o.attribute);
    let name = visible(&format!("{}#{attribute}", source.root.display()));
    let (verdict, standing) = decide(store, source, who, who.can_ask)?;
    let foreign = match verdict {
        Verdict::Trusted => return Ok(true),
        Verdict::ThisRun => return tell_ci(source).map(|()| true),
        Verdict::Record(command) => {
            return record_typed(store, source, &standing, command).map(|()| true);
        }
        Verdict::Ignored(why) | Verdict::Unclear(why) => {
            return Err(Error::msg(format!(
                "not running the shellHook of {name}: {why}"
            )));
        }
        Verdict::Foreign(why) => Some(why),
        Verdict::Untrusted => None,
    };
    let root = shown(&trust::env_project(source.root)?);
    if who.can_ask {
        let hook = captured.shell_hook().unwrap_or_default();
        eprintln!("{name} has this shellHook:\n{}\n", visible(hook.trim_end()));
        if let Some(foreign) = &foreign {
            eprintln!("{foreign}.");
        }
        let question = format!("Trust {root} and run its code?");
        if super::prompter().confirm_trust(&question, false)?.is_yes() {
            record(store, source, &standing)?;
            return Ok(true);
        }
    }
    let command = source.command(&standing);
    Err(Error::msg(match foreign {
        Some(foreign) => {
            format!("not running the code of {root}: {foreign}. If you trust it, run:\n  {command}")
        }
        None => format!(
            "not running the shellHook of {name}: {root} is not trusted.\nReview it in 'jdix env --json' (variable shellHook). If you trust its code, run:\n  {command}"
        ),
    }))
}

/// What a command is for, as far as builders with network access are concerned.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Builders {
    /// It builds or runs what the user names, such as `jdix build`.
    Asked,
    /// It prints an environment for a shell to load, as on every `cd`.
    Loaded,
    /// `jdix trust --show hook` and the like. It builds the inputs of the
    /// development shell that the user asks about, as jdix 1.5 did, but what
    /// evaluation reads is for it as for [Self::Looks].
    Reviews,
    /// It only looks at a project, such as `jdix eval`. It builds nothing but what
    /// evaluation reads, which the user may not expect. A new command is one of
    /// these until somebody decides otherwise.
    #[default]
    Looks,
}

/// Which projects may start builders with network access: fixed outputs that
/// jdix can't fetch itself. Such a builder can send its inputs, which can be the
/// project's files, anywhere.
pub enum Network {
    /// Any project, for a command that builds because somebody asked for it.
    Any,
    /// Only one whose code may run, for what a shell runs when somebody enters
    /// a directory, and for a command that only looks at the project.
    Trusted {
        who: Who,
        looks: bool,
        /// Only for what evaluation reads. The other builders may start.
        evaluation: bool,
        /// With strict trust, only code that is built already has a yes.
        strict: bool,
    },
}

impl Network {
    pub fn new(ctx: &Context) -> Self {
        let in_envrc = std::env::var_os("DIRENV_IN_ENVRC").is_some();
        // `nix print-dev-env` never trusts a project, so typing it is enough.
        let asked = ctx.typed.is_none() && a_person_types();
        let trusted = match ctx.builders {
            Builders::Asked => in_envrc,
            Builders::Loaded => in_envrc || !asked,
            Builders::Reviews | Builders::Looks => true,
        };
        match trusted {
            true => Self::Trusted {
                who: Who::now(ctx),
                looks: matches!(ctx.builders, Builders::Reviews | Builders::Looks),
                evaluation: ctx.builders == Builders::Reviews && !in_envrc,
                strict: strict::undecided(ctx),
            },
            false => Self::Any,
        }
    }

    /// Fail unless the builders of `derivations` may start for `flake`. `read` tells
    /// whether evaluation reads what they make.
    pub fn check(&self, flake: &Flake, derivations: &[String], read: bool) -> Result<()> {
        let Self::Trusted {
            who,
            looks,
            evaluation,
            strict,
        } = *self
        else {
            return Ok(());
        };
        if evaluation && !read {
            return Ok(());
        }
        let why = match Source::new(flake) {
            Some(source) => match trust::store_if_any()? {
                Some(store) => network_in(&store, &source, who, strict)?,
                None => network_unrecorded(&source, who, strict)?,
            },
            // Its imports can be of any attribute, so no other command is sure to
            // have them.
            None if looks => Some(
                "this flake is not a local project, so it can't be trusted. To use it anyway, get a local copy, such as a Git clone, and trust that".into(),
            ),
            None => Some(
                "this flake is not a local project, so it can't be trusted. To use it anyway, run 'jdix dev' with it yourself first, or 'jdix build' for a package".into(),
            ),
        };
        why.map_or(Ok(()), |why| Err(not_started(derivations, &why)))
    }
}

fn not_started(derivations: &[String], why: &str) -> Error {
    let list: String = derivations
        .iter()
        .map(|drv| format!("\n  {}", visible(drv)))
        .collect();
    Error::msg(format!(
        "not starting builders that need network access:{list}\n{why}"
    ))
}

/// Why `source` may not start builders with network access, if it may not.
fn network_in(
    store: &TrustStore,
    source: &Source<'_>,
    who: Who,
    strict: bool,
) -> Result<Option<String>> {
    // Neither a typed command nor CI is a yes with strict trust.
    let who = if strict { Who::default() } else { who };
    let (verdict, standing) = decide(store, source, who, false)?;
    let command = source.command(&standing);
    let root = shown(&trust::env_project(source.root)?);
    let trusted = format!("If you trust its code, run:\n  {command}");
    let why = match verdict {
        Verdict::Ignored(why) | Verdict::Unclear(why) => why,
        _ if strict => format!(
            "With strict trust, 'jdix trust' builds and records the code of {root}. Run this, with '--attribute <ATTR>' for anything but its default dev shell:\n  {command}"
        ),
        Verdict::Foreign(why) => format!("{why}. {trusted}"),
        Verdict::Untrusted => format!("{root} is not trusted. {trusted}"),
        Verdict::Trusted => return still_trusted(store, source),
        Verdict::ThisRun => {
            tell_ci(source)?;
            return still_trusted(store, source);
        }
        Verdict::Record(typed) => {
            record_typed(store, source, &standing, typed)?;
            return still_trusted(store, source);
        }
    };
    Ok(Some(why))
}

/// None, unless an ignore came just now.
fn still_trusted(store: &TrustStore, source: &Source<'_>) -> Result<Option<String>> {
    trust::not_ignored_in(store, source.root)?;
    Ok(None)
}

/// [network_in] without a place for records.
fn network_unrecorded(source: &Source<'_>, who: Who, strict: bool) -> Result<Option<String>> {
    let around = trust::env_project(source.root)?;
    let mut why = None;
    if who.ci && !strict {
        why = source.foreign(&around, true);
        if why.is_none() {
            tell_ci(source)?;
            return Ok(None);
        }
    }
    let why = why.unwrap_or_else(|| format!("{} is not trusted", shown(&around)));
    Ok(Some(format!(
        "{why}. To trust it, set HOME or JDIX_TRUST_DIR, so that jdix has a place to record that"
    )))
}

/// What applies a dev shell without running its hook.
#[derive(Clone, Copy, PartialEq)]
pub enum Vars {
    /// `jdix x`, which starts a program.
    Command,
    /// `jdix env` that a person reads.
    Shown,
    /// `jdix env` that a shell loads, as on every `cd`.
    Loaded,
}

/// Without a yes, leave out of `captured` its Bash, its functions and the
/// variables that carry code or steer jdix, mise, Nix or Go, except those that an
/// old grant names. Returns the
/// warning about that. This is for when strict trust doesn't decide.
pub fn variables(
    ctx: &Context,
    captured: &mut Captured,
    flake: &Flake,
    vars: Vars,
) -> Result<Option<String>> {
    let Some(source) = Source::new(flake) else {
        let left_out = data_only(captured, &[]);
        return Ok(warning(
            &left_out,
            "this flake is not a local project, so it can't be trusted",
        ));
    };
    let who = Who::now(ctx);
    let Some(store) = trust::store_if_any()? else {
        return variables_unrecorded(captured, &source, who);
    };
    variables_in(&store, captured, &source, who, vars)
}

/// Without a place for records, there is no yes, and none can be recorded. CI
/// needs none.
fn variables_unrecorded(
    captured: &mut Captured,
    source: &Source<'_>,
    who: Who,
) -> Result<Option<String>> {
    let around = trust::env_project(source.root)?;
    let mut data = strict::copy(captured);
    let left_out = data_only(&mut data, &[]);
    let mut why = None;
    if who.ci {
        why = source.foreign(&around, true);
        if why.is_none() {
            tell_ci(source)?;
            return Ok(None);
        }
    }
    let why = why.unwrap_or_else(|| format!("{} is not trusted", shown(&around)));
    *captured = data;
    let how = "To trust it, set HOME or JDIX_TRUST_DIR, so that jdix has a place to record that";
    Ok(warning(&left_out, &format!("{why}. {how}")))
}

/// [Captured::data_only], with a word for the functions if other names are left
/// out too. Nearly every shell has functions, so they alone are no news.
fn data_only(captured: &mut Captured, accepted: &[&str]) -> Vec<String> {
    let before = strict::functions(captured);
    let mut left_out = captured.data_only(accepted);
    if !left_out.is_empty() && strict::functions(captured) < before {
        left_out.push("its functions".into());
    }
    left_out
}

fn warning(left_out: &[String], why: &str) -> Option<String> {
    (!left_out.is_empty()).then(|| {
        let names = visible(&left_out.join(", "));
        format!("left out {names} from the dev shell: {why}")
    })
}

fn variables_in(
    store: &TrustStore,
    captured: &mut Captured,
    source: &Source<'_>,
    who: Who,
    vars: Vars,
) -> Result<Option<String>> {
    let (mut verdict, standing) = decide(store, source, who, false)?;
    let accepted = standing
        .grants()
        .map(jdix_trust::ProjectGrants::env_names)
        .unwrap_or_default();
    let mut data = strict::copy(captured);
    let left_out = data_only(&mut data, &accepted);
    if let Verdict::Record(command) = verdict {
        verdict = match record_typed(store, source, &standing, command) {
            Ok(()) => Verdict::Trusted,
            Err(err) => {
                warn(&format!("could not trust {}: {err}", shown(source.root)));
                // It can be ignored by now.
                decide(store, source, Who::default(), false)?.0
            }
        };
    }
    // Also one that came just now.
    if matches!(verdict, Verdict::Trusted | Verdict::ThisRun)
        && let Some(Some(ignored)) = trust::ignored_or_not(store, source.root)?
    {
        verdict = Verdict::Ignored(ignored);
    }
    let trusted = "If you trust its code, run:";
    let command = source.command(&standing);
    let why = match verdict {
        Verdict::Trusted => return Ok(None),
        Verdict::ThisRun => {
            // Also without anything that is left out by name, such as `SHELL`.
            tell_ci(source)?;
            return Ok(None);
        }
        Verdict::Ignored(_) if vars == Vars::Loaded => None,
        Verdict::Ignored(ref why) | Verdict::Unclear(ref why) => Some(why.clone()),
        Verdict::Foreign(ref why) => Some(format!("{why}. {trusted} {command}")),
        Verdict::Untrusted | Verdict::Record(_) => {
            let root = shown(&trust::env_project(source.root)?);
            Some(format!("{root} is not trusted. {trusted} {command}"))
        }
    };
    // An old grant can name the Bash and functions. Nothing that starts here may
    // be the project's. A record that isn't
    // understood may have been an ignore.
    let lasting = matches!(verdict, Verdict::Ignored(_) | Verdict::Unclear(_));
    if vars == Vars::Command || lasting {
        strict::without_bash(&mut data);
    }
    *captured = data;
    // Nothing else says that a record can't be understood.
    if left_out.is_empty() && matches!(verdict, Verdict::Unclear(_)) {
        return Ok(why);
    }
    Ok(why.and_then(|why| warning(&left_out, &why)))
}

/// [hook] and [variables] of a kept shell, for a person who types nothing.
#[cfg(test)]
pub mod testing {
    use super::*;

    fn source(captured: &Captured, path_source: bool) -> Source<'_> {
        let origin = captured.origin.as_ref().unwrap();
        Source {
            root: &origin.root,
            flake: &origin.flake,
            path_source,
            files: None,
        }
    }

    pub fn hook(store: &TrustStore, captured: &Captured, path_source: bool) -> Result<bool> {
        let source = source(captured, path_source);
        hook_in(store, captured, &source, Who::default())
    }

    pub fn variables(store: &TrustStore, captured: &mut Captured) -> Result<Option<String>> {
        let whole = strict::copy(captured);
        let source = source(&whole, false);
        variables_in(store, captured, &source, Who::default(), Vars::Command)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DRVS: [&str; 2] = ["/nix/store/a-one.drv", "/nix/store/b-two.drv"];

    #[test]
    fn only_a_trusted_project_starts_network_builds() {
        let _watchdog = crate::app::watchdog::Watchdog::start();
        let nobody = Who::default();
        let ci = Who { ci: true, ..nobody };
        let typed = Who {
            typed: Some("jdix env"),
            can_ask: true,
            ..nobody
        };
        let cases = [
            // Answer, who, strict trust, whether they start, the answer after it.
            (None, nobody, false, false, None),
            (None, ci, false, true, None),
            (None, typed, false, true, Some(Answer::Trusted)),
            (Some(Answer::Trusted), nobody, false, true, None),
            (Some(Answer::Revoked), nobody, false, false, None),
            (Some(Answer::Declined), nobody, false, false, None),
            (Some(Answer::Declined), ci, false, false, None),
            (Some(Answer::Declined), typed, false, false, None),
            (Some(Answer::Trusted), typed, true, false, None),
            (None, ci, true, false, None),
        ];
        for (i, (answer, who, strict, starts, after)) in cases.into_iter().enumerate() {
            let dir = tempfile::tempdir().unwrap();
            let base = dir.path().canonicalize().unwrap();
            let root = base.join("project");
            std::fs::create_dir(&root).unwrap();
            let store = TrustStore::new(base.join("trust")).unwrap();
            if let Some(answer) = answer {
                store.set_answer(&root, answer, "test").unwrap();
            }
            let source = Source {
                root: &root,
                flake: ".",
                path_source: true,
                files: None,
            };
            let why = network_in(&store, &source, who, strict).unwrap();
            assert_eq!(why.is_none(), starts, "{i}");
            assert_eq!(store.answer(&root).unwrap(), after.or(answer), "{i}");
            let Some(why) = why else { continue };
            let err = not_started(&DRVS.map(String::from), &why).to_string();
            assert!(err.contains("jdix trust"), "{i}");
            assert!(DRVS.iter().all(|drv| err.contains(drv)), "{i}");
        }
    }
}
