//! `jdix flake ...`.
use super::args::{FlakeLock, FlakeMetadata, FlakePrefetch, FlakeShow, FlakeUpdate};
use super::flakeref;

use super::source::{self, Flake};
use super::{Context, Error, Result};
use jdix_core::printable::{printable_lines, printable_text};
use jdix_flake::http::redact_text;
use jdix_nix_eval::verified::{Attribute, AttributeRequest};
use jdix_nix_eval::{CompatibilityTarget, Expression};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::io::Write;
use std::path::{Path, PathBuf};

/// The directory `~/` in a flake reference names: `$HOME`, if set.
pub(super) fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
}

fn open_flake(ctx: &Context, text: Option<&str>) -> Result<Flake> {
    let flake = flakeref::parse_flake(text.unwrap_or("."), home().as_deref())?;
    if flake.remote_url()?.is_some() {
        Ok(ctx.session_for_lock()?.open_flake(&flake)?)
    } else {
        let spool = ctx.spool();
        Ok(source::open_spooled(
            &ctx.report(),
            ctx.config.warn_dirty,
            &flake,
            spool.as_ref(),
        )?)
    }
}

/// The flake's top-level `description`, if it is a string.
fn description(flake: &Flake) -> Option<String> {
    let path = if flake.flake_dir.is_empty() {
        "flake.nix".to_owned()
    } else {
        format!("{}/flake.nix", flake.flake_dir)
    };
    let source = flake.snapshot.source().ok()?;
    let text = std::str::from_utf8(source.file(&path).ok()?)
        .ok()?
        .to_owned();
    let mut expression = Expression::new(&text);
    expression.file = "flake.nix";
    expression.attribute = "description";
    match CompatibilityTarget::Nix2_36
        .evaluate_printed(&expression)
        .ok()?
    {
        jdix_nix_eval::Printed::String(text) => Some(text),
        _ => None,
    }
}

/// The lock file of the snapshot, or an empty one.
fn lock_file(flake: &Flake) -> Value {
    let path = if flake.flake_dir.is_empty() {
        "flake.lock".to_owned()
    } else {
        format!("{}/flake.lock", flake.flake_dir)
    };
    flake
        .snapshot
        .source()
        .ok()
        .and_then(|source| source.file(&path).ok().map(<[u8]>::to_vec))
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_else(|| json!({"nodes":{"root":{}},"root":"root","version":7}))
}

/// Seconds since the epoch, in local time as upstream prints it.
fn local_time(seconds: u64) -> String {
    let Ok(ts) = jiff::Timestamp::from_second(seconds as i64) else {
        return seconds.to_string();
    };
    ts.to_zoned_datetime(jiff::tz::TimeZone::system())
        .strftime("%Y-%m-%d %H:%M:%S")
        .to_string()
}

fn encode(value: &str) -> String {
    value
        .replace('%', "%25")
        .replace('=', "%3D")
        .replace('&', "%26")
}

/// A locked input as upstream writes it in `flake metadata`, without URL
/// credentials.
fn locked_url(locked: &Value) -> String {
    let s = |key: &str| locked[key].as_str().unwrap_or_default().to_owned();
    let url = || jdix_flake::http::redact_url(&s("url"));
    let mut query = Vec::new();
    let base = match locked["type"].as_str().unwrap_or_default() {
        "github" | "gitlab" | "sourcehut" => {
            let kind = s("type");
            let mut base = format!("{kind}:{}/{}", s("owner"), s("repo"));
            if let Some(rev) = locked["rev"].as_str() {
                base += &format!("/{rev}");
            } else if let Some(r) = locked["ref"].as_str() {
                base += &format!("/{r}");
            }
            if let Some(dir) = locked["dir"].as_str() {
                query.push(format!("dir={}", encode(dir)));
            }
            if let Some(hash) = locked["narHash"].as_str() {
                query.push(format!("narHash={}", encode(hash)));
            }
            base
        }
        "git" => {
            for key in ["dir", "ref", "rev"] {
                if let Some(v) = locked[key].as_str() {
                    query.push(format!("{key}={}", encode(v)));
                }
            }
            format!("git+{}", url())
        }
        "path" => {
            if let Some(n) = locked["lastModified"].as_u64() {
                query.push(format!("lastModified={n}"));
            }
            if let Some(hash) = locked["narHash"].as_str() {
                query.push(format!("narHash={}", encode(hash)));
            }
            format!("path:{}", s("path"))
        }
        "tarball" | "file" => {
            if let Some(hash) = locked["narHash"].as_str() {
                query.push(format!("narHash={}", encode(hash)));
            }
            url()
        }
        other => format!("{other}:{}", url()),
    };
    if query.is_empty() {
        base
    } else {
        format!("{base}?{}", query.join("&"))
    }
}

fn input_tree(
    lock: &Value,
    node: &str,
    prefix: &str,
    out: &mut String,
    seen: &mut BTreeSet<String>,
) {
    let Some(inputs) = lock["nodes"][node]["inputs"].as_object() else {
        return;
    };
    let count = inputs.len();
    for (i, (name, target)) in inputs.iter().enumerate() {
        let last = i + 1 == count;
        let branch = if last { "└───" } else { "├───" };
        let child = format!("{prefix}{}", if last { "    " } else { "│   " });
        let name = printable_text(name);
        match target {
            Value::String(key) => {
                let locked = &lock["nodes"][key.as_str()]["locked"];
                let date = locked["lastModified"]
                    .as_u64()
                    .map(|t| format!(" ({})", local_time(t)))
                    .unwrap_or_default();
                let url = printable_text(&locked_url(locked));
                let _ = writeln!(out, "{prefix}{branch}{name}: {url}{date}");
                if seen.insert(key.clone()) {
                    input_tree(lock, key, &child, out, seen);
                    seen.remove(key);
                }
            }
            Value::Array(path) => {
                let path: Vec<&str> = path.iter().filter_map(Value::as_str).collect();
                let _ = writeln!(
                    out,
                    "{prefix}{branch}{name} follows input '{}'",
                    printable_text(&path.join("/"))
                );
            }
            _ => {}
        }
    }
}

pub fn metadata(ctx: &Context, cmd: FlakeMetadata) -> Result<()> {
    let flake = open_flake(ctx, cmd.flake.as_deref())?;
    let description = description(&flake);
    let path = flake.snapshot.source()?.source_path()?;
    let lock = lock_file(&flake);
    let mut out = std::io::stdout().lock();
    if cmd.json {
        let mut m = Map::new();
        if let Some(d) = &description {
            m.insert("description".into(), d.clone().into());
        }
        m.insert("lastModified".into(), flake.last_modified.into());
        m.insert("locked".into(), flake.locked_json());
        m.insert("locks".into(), lock);
        m.insert("original".into(), flake.original_json());
        m.insert("originalUrl".into(), flake.original_url().into());
        m.insert("path".into(), path.into());
        m.insert("resolved".into(), flake.resolved_json());
        m.insert("resolvedUrl".into(), flake.url().into());
        match &flake.git {
            Some(git) if !git.dirty => {
                if let Some(n) = git.rev_count {
                    m.insert("revCount".into(), n.into());
                }
                m.insert("revision".into(), git.rev.clone().into());
            }
            Some(git) => {
                m.insert("dirtyRevision".into(), format!("{}-dirty", git.rev).into());
            }
            None => {}
        }
        m.insert("url".into(), flake.locked_url().into());
        writeln!(out, "{}", super::sorted(Value::Object(m)))?;
        return Ok(());
    }
    let mut text = String::new();
    let _ = writeln!(text, "Resolved URL:  {}", printable_text(&flake.url()));
    let _ = writeln!(
        text,
        "Locked URL:    {}",
        printable_text(&flake.locked_url())
    );
    if let Some(d) = &description {
        let _ = writeln!(text, "Description:   {}", printable_lines(d));
    }
    let _ = writeln!(text, "Path:          {path}");
    match &flake.git {
        Some(git) if !git.dirty => {
            let _ = writeln!(text, "Revision:      {}", git.rev);
            if let Some(n) = git.rev_count {
                let _ = writeln!(text, "Revisions:     {n}");
            }
        }
        Some(git) => {
            let _ = writeln!(text, "Dirty revision: {}-dirty", git.rev);
        }
        None => {}
    }
    let _ = writeln!(text, "Last modified: {}", local_time(flake.last_modified));
    text += &inputs_text(&lock);
    write!(out, "{text}")?;
    Ok(())
}

/// The `Inputs:` section, from the lock's declared root, or nothing when
/// that root has no inputs.
fn inputs_text(lock: &Value) -> String {
    let root = lock["root"].as_str().unwrap_or("root");
    let mut text = String::new();
    if lock["nodes"][root]["inputs"]
        .as_object()
        .is_some_and(|i| !i.is_empty())
    {
        text += "Inputs:\n";
        input_tree(lock, root, "", &mut text, &mut BTreeSet::new());
    }
    text
}

/// Classify the outputs set in Nix, forcing only what each category needs.
const CLASSIFIER: &str = r#"outputs:
let
  system = @SYSTEM@;
  all = @ALL@;
  legacy = @LEGACY@;
  isDrv = v: builtins.isAttrs v && (v.type or null) == "derivation";
  drv = v: if isDrv v then { t = "drv"; name = v.name or ""; description = v.meta.description or ""; } else { t = "unknown"; };
  app = v: { t = "app"; description = v.meta.description or null; };
  set = children: { t = "set"; inherit children; };
  named = leaf: v: set (builtins.mapAttrs (_: leaf) v);
  systems = leaf: v: set (builtins.mapAttrs (s: per:
    if s == system || all then named leaf per
    else set (builtins.mapAttrs (_: _: { t = "omitted"; }) per)) v);
  systemsDirect = leaf: v: set (builtins.mapAttrs (s: x:
    if s == system || all then leaf x else { t = "omitted"; }) v);
  jobs = v: if isDrv v then drv v
    else if builtins.isAttrs v then set (builtins.mapAttrs (_: jobs) v)
    else { t = "unknown"; };
  classify = name: v:
    if name == "packages" || name == "devShells" || name == "checks" then systems drv v
    else if name == "apps" then systems app v
    else if name == "legacyPackages" then set (builtins.mapAttrs (s: per:
      if legacy && (s == system || all) then named drv per else { t = "legacy"; }) v)
    else if name == "formatter" || name == "defaultPackage" || name == "devShell" then systemsDirect drv v
    else if name == "defaultApp" then systemsDirect app v
    else if name == "overlays" then named (_: { t = "overlay"; }) v
    else if name == "overlay" then { t = "overlay"; }
    else if name == "nixosModules" then named (_: { t = "module"; }) v
    else if name == "nixosModule" then { t = "module"; }
    else if name == "nixosConfigurations" then named (_: { t = "configuration"; }) v
    else if name == "templates" then named (x: { t = "template"; description = x.description or ""; }) v
    else if name == "defaultTemplate" then { t = "template"; description = v.description or ""; }
    else if name == "hydraJobs" then jobs v
    else { t = "unknown"; };
in builtins.mapAttrs classify outputs
"#;

/// The text a leaf shows after its name, by top-level category. A description can
/// have several lines.
fn leaf_text(category: &str, node: &Value) -> String {
    let s = |key: &str| {
        let text = node[key].as_str().unwrap_or_default();
        match key {
            "description" => printable_lines(text),
            _ => printable_text(text),
        }
    };
    match node["t"].as_str().unwrap_or_default() {
        "drv" => match category {
            "devShells" | "devShell" => format!("development environment '{}'", s("name")),
            "checks" | "hydraJobs" => format!("derivation '{}'", s("name")),
            _ => format!("package '{}'", s("name")),
        },
        "app" => {
            let d = s("description");
            if d.is_empty() {
                "app: no description".into()
            } else {
                format!("app: {d}")
            }
        }
        "overlay" => "Nixpkgs overlay".into(),
        "module" => "NixOS module".into(),
        "configuration" => "NixOS configuration".into(),
        "template" => format!("template: {}", s("description")),
        _ => "unknown".into(),
    }
}

fn leaf_json(node: &Value) -> Value {
    let s = |key: &str| node[key].as_str().unwrap_or_default().to_owned();
    match node["t"].as_str().unwrap_or_default() {
        "drv" => json!({"description": s("description"), "name": s("name"), "type": "derivation"}),
        "app" if node["description"].is_string() => {
            json!({"description": s("description"), "type": "app"})
        }
        "app" => json!({"type": "app"}),
        "overlay" => json!({"type": "nixpkgs-overlay"}),
        "module" => json!({"type": "nixos-module"}),
        "configuration" => json!({"type": "nixos-configuration"}),
        "template" => json!({"description": s("description"), "type": "template"}),
        "omitted" | "legacy" => json!({}),
        _ => json!({"type": "unknown"}),
    }
}

struct Show {
    text: String,
    warnings: Vec<String>,
}

impl Show {
    fn node(&mut self, category: &str, path: &[&str], node: &Value, prefix: &str) -> Value {
        let name = path.last().copied().unwrap_or_default();
        match node["t"].as_str() {
            Some("set") => {
                let empty = Map::new();
                let children = node["children"].as_object().unwrap_or(&empty);
                let mut json = Map::new();
                let count = children.len();
                for (i, (child, value)) in children.iter().enumerate() {
                    // An empty set of NixOS configurations is not shown.
                    if path.is_empty()
                        && child == "nixosConfigurations"
                        && value["children"].as_object().is_some_and(Map::is_empty)
                    {
                        continue;
                    }
                    let last = i + 1 == count;
                    let branch = if last { "└───" } else { "├───" };
                    let next = format!("{prefix}{}", if last { "    " } else { "│   " });
                    let mut child_path = path.to_vec();
                    child_path.push(child);
                    let category = if path.is_empty() {
                        child.as_str()
                    } else {
                        category
                    };
                    let label = self.label(category, &child_path, value);
                    let _ = writeln!(self.text, "{prefix}{branch}{label}");
                    json.insert(
                        child.clone(),
                        self.node(category, &child_path, value, &next),
                    );
                }
                Value::Object(json)
            }
            _ => {
                let _ = name;
                leaf_json(node)
            }
        }
    }

    fn label(&mut self, category: &str, path: &[&str], node: &Value) -> String {
        let name = printable_text(path.last().copied().unwrap_or_default());
        let path = printable_text(&path.join("."));
        match node["t"].as_str().unwrap_or_default() {
            "set" => name,
            "omitted" => {
                self.warnings
                    .push(format!("{path} omitted (use '--all-systems' to show)"));
                format!("{name} omitted (use '--all-systems' to show)")
            }
            "legacy" => {
                self.warnings
                    .push(format!("{path} omitted (use '--legacy' to show)"));
                format!("{name} omitted (use '--legacy' to show)")
            }
            _ => format!("{name}: {}", leaf_text(category, node)),
        }
    }
}

pub fn show(ctx: &Context, cmd: FlakeShow) -> Result<()> {
    let session = ctx.session()?;
    let flake = flakeref::parse_flake(cmd.flake.as_deref().unwrap_or("."), home().as_deref())?;
    let (flake, inputs) = session.open_available(&flake)?;
    let fetches = session.fetches();
    let classifier = CLASSIFIER
        .replace("@SYSTEM@", &format!("\"{}\"", session.system()))
        .replace("@ALL@", if cmd.all_systems { "true" } else { "false" })
        .replace("@LEGACY@", if cmd.legacy { "true" } else { "false" });
    let mut request = AttributeRequest::new(Attribute::Outputs);
    request.apply = Some(&classifier);
    request.environment = session.environment.as_ref();
    let evaluated = session.evaluate_attribute(&flake, &inputs, request, &fetches)?;
    session.warn_skipped(&flake, &inputs);
    let tree: Value = serde_json::from_str(
        &evaluated
            .value
            .to_json()
            .map_err(|err| Error::msg(err.to_string()))?,
    )?;
    let root = super::sorted(json!({"t": "set", "children": tree}));
    let mut show = Show {
        text: String::new(),
        warnings: Vec::new(),
    };
    let json = show.node("", &[], &root, "");
    let mut out = std::io::stdout().lock();
    if cmd.json {
        for warning in &show.warnings {
            ctx.warn(warning);
        }
        writeln!(out, "{}", super::sorted(json))?;
    } else {
        writeln!(out, "{}", printable_text(&flake.locked_url()))?;
        write!(out, "{}", show.text)?;
    }
    Ok(())
}

/// The directory of a local flake, for its `flake.nix` and `flake.lock`, and
/// the reference to open it with.
fn local_dir(text: Option<&str>) -> Result<(PathBuf, flakeref::FlakeRef)> {
    let mut flake = flakeref::parse_flake(text.unwrap_or("."), home().as_deref())?;
    let selected = source::selected_dir(&flake)?;
    let flakeref::FlakeRef::Local { path, git, params } = &mut flake else {
        return Err(Error::Unsupported(
            "locking a remote flake yet; lock a local checkout".into(),
        ));
    };
    // Open what was found here, also if a link in the reference changes.
    let dir = if let Some(selected) = selected {
        let dir = selected.dir.strip_prefix(&selected.root);
        let dir = dir.unwrap_or(&selected.dir).display().to_string();
        params.insert("dir".into(), source::encode_dir(&dir));
        *path = selected.root;
        *git = Some(selected.git);
        selected.dir
    } else if git.is_none() {
        // As in Nix, only a plain path searches upward.
        *path = source::find_flake_dir(path)?;
        path.clone()
    } else {
        *path = path.canonicalize().map_err(|err| {
            Error::msg(format!(
                "cannot open flake '{}': {err}",
                source::shown_path(path)
            ))
        })?;
        path.clone()
    };
    if git.is_none() {
        *git = Some(source::project_root(&dir)?.join(".git").exists());
    }
    Ok((dir, flake))
}

/// What to do about a `flake.lock` that Git does not track.
#[derive(Clone, Copy)]
pub enum Untracked {
    /// Add it to the index without its contents, as Nix does. That leaves out
    /// an ignored one, so [warn_untracked] still applies.
    Add,
    /// Leave the index alone and only warn.
    Warn,
}

/// Resolve and, when anything changed, write `flake.lock`.
fn relock(
    ctx: &Context,
    text: Option<&str>,
    untracked: Untracked,
    update: impl FnOnce(jdix_nix_build::FlakeLocker) -> jdix_nix_build::FlakeLocker,
) -> Result<()> {
    let session = ctx.session_for_lock()?;
    let (dir, reference) = local_dir(text)?;
    // Held until the new lock is in place, so a concurrent lock or update
    // of this flake waits and then starts from this one's result.
    let guard = lock_dir(&dir)?;
    // Opening the source warns about a dirty Git tree, as upstream does.
    let flake = source::open_spooled(
        &ctx.report(),
        ctx.config.warn_dirty,
        &reference,
        Some(&session.spool()),
    )?;
    let lock_path = dir.join("flake.lock");
    let (flake_nix, old) = flake_files(&dir, &reference, &flake)?;
    let mut locker = update(jdix_nix_build::FlakeLocker::new(&flake_nix, old.as_deref()));
    for (input, reference) in &ctx.globals.overrides {
        locker = locker.override_input(input, reference);
    }
    let locker = locker.with_spool(session.spool());
    let mut send = session.sender();
    let outcome = locker.resolve_with_source(&flake.snapshot, |request| send(request))?;
    for warning in outcome.warnings() {
        ctx.warn(warning);
    }
    if let Some(message) = outcome.message(&lock_path) {
        eprint!("{}", redact_text(&message));
    }
    if outcome.should_write() {
        publish(&guard, &lock_path, old.as_deref(), outcome.lock())?;
    }
    let by_git = matches!(
        &reference,
        flakeref::FlakeRef::Local {
            git: Some(true),
            ..
        }
    );
    if by_git && (old.is_some() || outcome.should_write()) {
        if let Untracked::Add = untracked
            && let Ok(file) = lock_path.strip_prefix(&flake.root)
            && let Ok(None) = tracked_name(&flake.root, file)
        {
            source::track(&flake.root, &file.to_string_lossy())?;
        }
        warn_untracked(ctx, &flake, &lock_path);
    }
    Ok(())
}

/// Warn if Git leaves the lock out of the flake's source. Nix then ignores its
/// contents, and so does evaluation. An index that cannot be read says nothing.
fn warn_untracked(ctx: &Context, flake: &source::Flake, lock: &Path) {
    let Ok(file) = lock.strip_prefix(&flake.root) else {
        return;
    };
    let shown = |path: &Path| jdix_nix_build::printable_text(&source::shown_path(path));
    let name = shown(lock);
    match tracked_name(&flake.root, file) {
        // `-f` also adds a file that `.gitignore` names, and makes no difference
        // for another one. Git would expand a `*` or `[` in the path itself.
        Ok(None) => ctx.warn(&format!(
            "Git does not track '{name}', so evaluation and Nix ignore it; {}",
            match (flake.root.to_str(), lock.to_str()) {
                (Some(root), Some(path)) if path == name => format!(
                    "run: git -C {} --literal-pathspecs add -f {}",
                    jdix_flake::devenv::quote(root),
                    jdix_flake::devenv::quote(path)
                ),
                // Escaped or redacted, so no command can name it.
                _ => "add it with git add -f".into(),
            }
        )),
        Ok(Some(other)) if other != file => ctx.warn(&format!(
            "Git tracks '{name}' as '{}', so evaluation and Nix ignore it; rename it with git mv",
            shown(&other)
        )),
        _ => {}
    }
}

/// The `flake.nix` and `flake.lock` to lock `flake` from, which is open and in `dir`.
/// If the reference has a hash, they are what the hash was checked for: a file that
/// has changed since is not used.
fn flake_files(
    dir: &Path,
    reference: &flakeref::FlakeRef,
    flake: &source::Flake,
) -> Result<(String, Option<String>)> {
    let read = |name: &str| {
        let path = dir.join(name);
        std::fs::read_to_string(&path)
            .map(Some)
            .or_else(|err| match err.kind() {
                std::io::ErrorKind::NotFound => Ok(None),
                _ => Err(Error::msg(format!("{}: {err}", path.display()))),
            })
    };
    let old = read("flake.lock")?;
    let (pinned, by_git) = match reference {
        flakeref::FlakeRef::Local { params, git, .. } => {
            (params.contains_key("narHash"), *git == Some(true))
        }
        _ => (false, false),
    };
    if !pinned {
        let path = dir.join("flake.nix");
        let flake_nix = std::fs::read_to_string(&path)
            .map_err(|err| Error::msg(format!("{}: {err}", path.display())))?;
        return Ok((flake_nix, old));
    }
    // The search for a flake can end above `dir`.
    if flake.root.join(&flake.flake_dir) != dir {
        return Err(Error::msg(format!("'{}' has no flake.nix", dir.display())));
    }
    let tree = flake.snapshot.source()?;
    let checked = |name: &str| {
        let path = Path::new(&flake.flake_dir).join(name);
        match tree.file(&path.to_string_lossy()) {
            Ok(bytes) => String::from_utf8(bytes.to_vec())
                .map(Some)
                .map_err(|_| Error::msg(format!("'{}' is not UTF-8", path.display()))),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(Error::msg(format!("'{}': {err}", path.display()))),
        }
    };
    // Git leaves out a lock that it does not track. The hash does not cover it.
    let checked_lock = checked("flake.lock")?;
    let left_out = || -> Result<bool> {
        let file = Path::new(&flake.flake_dir).join("flake.lock");
        Ok(checked_lock.is_none() && by_git && tracked_name(&flake.root, &file)?.is_none())
    };
    if checked_lock != old && !left_out()? {
        return Err(Error::msg(format!(
            "{} changed while the flake was read; run the command again",
            dir.join("flake.lock").display()
        )));
    }
    let flake_nix = checked("flake.nix")?
        .ok_or_else(|| Error::msg(format!("'{}' has no flake.nix", dir.display())))?;
    Ok((flake_nix, old))
}

/// The name that the index of the Git repository at `root` has for `file`, a path
/// below it. On a file system that ignores case it can be spelled differently.
/// A missing index is an error.
fn tracked_name(root: &Path, file: &Path) -> Result<Option<PathBuf>> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    let wanted = root.join(file);
    let place = |path: &Path| {
        let found = std::fs::symlink_metadata(path).ok()?;
        Some((found.dev(), found.ino()))
    };
    let mut other = None;
    for path in index_files(root, false)? {
        if path.as_os_str() == wanted.as_os_str() {
            return Ok(Some(file.to_owned()));
        }
        let bytes = path.as_os_str().as_bytes();
        if bytes.eq_ignore_ascii_case(wanted.as_os_str().as_bytes())
            && place(&path).is_some_and(|found| place(&wanted) == Some(found))
        {
            other = path.strip_prefix(root).ok().map(Path::to_owned);
        }
    }
    Ok(other)
}

/// Every file that the Git repository at `root` tracks. None before its first
/// `git add`, which makes the index.
pub fn git_files(root: &Path) -> Result<Vec<PathBuf>> {
    index_files(root, true)
}

/// An index that cannot be read, or that leaves out files, is an error.
fn index_files(root: &Path, may_miss: bool) -> Result<Vec<PathBuf>> {
    use jdix_core::git_error;
    use std::os::unix::ffi::OsStrExt;
    let context =
        |reason: String| Error::msg(format!("reading Git index at {}: {reason}", root.display()));
    let repo = gix::open_opts(root, gix::open::Options::isolated())
        .map_err(|err| context(git_error::open_reason(root, &err)))?;
    let index = match may_miss {
        true => repo.index_or_empty(),
        false => repo.index(),
    };
    let index = index.map_err(|err| context(git_error::reason(repo.git_dir(), &err)))?;
    if index.is_sparse() {
        return Err(Error::Unsupported("sparse Git indexes".into()));
    }
    let entries = index.entries().iter();
    Ok(entries
        .map(|entry| {
            let path: &[u8] = entry.path(&index).as_ref();
            root.join(std::ffi::OsStr::from_bytes(path))
        })
        .collect())
}

/// Open `dir` and hold an exclusive `flock` on it until the file is
/// dropped. A filesystem without `flock` leaves only [publish]'s check
/// for a changed lock.
fn lock_dir(dir: &Path) -> Result<std::fs::File> {
    use rustix::fs::{FlockOperation, flock};
    use rustix::io::Errno;
    let file =
        std::fs::File::open(dir).map_err(|err| Error::msg(format!("{}: {err}", dir.display())))?;
    loop {
        match flock(&file, FlockOperation::LockExclusive) {
            Ok(()) | Err(Errno::NOLCK | Errno::OPNOTSUPP) => return Ok(file),
            Err(Errno::INTR) => continue,
            Err(err) => {
                return Err(Error::msg(format!("locking {}: {err}", dir.display())));
            }
        }
    }
}

/// Replace the lock at `path` with `text`, unless it no longer holds `old`:
/// write a temporary file in the same directory (`dir`, opened), flush it to
/// disk and rename it over the lock, so a failed write leaves the old lock.
fn publish(dir: &std::fs::File, path: &Path, old: Option<&str>, text: &str) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let context = |err: std::io::Error| Error::msg(format!("{}: {err}", path.display()));
    let current = match std::fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(context(err)),
    };
    if current.as_deref() != old {
        return Err(Error::msg(format!(
            "{} changed while it was being resolved; run the command again",
            path.display()
        )));
    }
    let parent = path.parent().unwrap_or(Path::new("."));
    let mut temp = tempfile::Builder::new()
        .prefix(".flake.lock.")
        .permissions(std::fs::Permissions::from_mode(0o666))
        .tempfile_in(parent)
        .map_err(context)?;
    // Keep the old lock's mode; a new one gets the default, as a plain write
    // would.
    if let Ok(meta) = std::fs::metadata(path) {
        temp.as_file()
            .set_permissions(meta.permissions())
            .map_err(context)?;
    }
    temp.write_all(text.as_bytes()).map_err(context)?;
    temp.as_file().sync_all().map_err(context)?;
    temp.persist(path).map_err(|err| context(err.error))?;
    dir.sync_all().map_err(context)
}

pub fn lock(ctx: &Context, cmd: FlakeLock, untracked: Untracked) -> Result<()> {
    relock(ctx, cmd.flake.as_deref(), untracked, |locker| locker)
}

pub fn update(ctx: &Context, cmd: FlakeUpdate, untracked: Untracked) -> Result<()> {
    let inputs = cmd.inputs;
    relock(ctx, cmd.flake.as_deref(), untracked, |locker| {
        if inputs.is_empty() {
            locker.update_all()
        } else {
            locker.update_inputs(&inputs)
        }
    })
}

pub fn prefetch(ctx: &Context, cmd: FlakePrefetch) -> Result<()> {
    let session = ctx.session_for_lock()?;
    // A local directory is a Git checkout or a plain path, as upstream reads it.
    let parsed = flakeref::parse_flake(&cmd.flake, home().as_deref())?;
    let indirect_original = parsed.indirect_original_json();
    let mut given_dir = None;
    let reference = match &parsed {
        flakeref::FlakeRef::Local { path, git, params } => {
            // The `dir` of a plain path starts from the flake that is found there.
            let selected = if git.is_none() && params.contains_key("dir") {
                source::selected_dir(&parsed)?
            } else {
                None
            };
            let (path, git) = match &selected {
                Some(selected) => (&selected.root, &Some(selected.git)),
                None => (path, git),
            };
            let path = path.canonicalize().map_err(|err| {
                Error::msg(format!(
                    "cannot open flake '{}': {err}",
                    source::shown_path(path)
                ))
            })?;
            let git = git.unwrap_or_else(|| path.join(".git").exists());
            // Selectors such as `ref` and `rev` pass through as written. Their names
            // are decoded.
            let mut query = Vec::new();
            for (name, value) in params {
                if name != "dir" {
                    query.push(format!("{}={value}", source::encode_dir(name)));
                    continue;
                }
                let decoded = flakeref::percent_decode(value);
                let normal = source::normal_dir(&decoded);
                if !normal.is_empty() {
                    query.push(format!("dir={}", source::encode_dir(&normal)));
                }
                given_dir = Some(decoded);
            }
            let query = if query.is_empty() {
                String::new()
            } else {
                format!("?{}", query.join("&"))
            };
            if git {
                format!("git+file://{}{query}", path.display())
            } else {
                format!("path:{}{query}", path.display())
            }
        }
        flakeref::FlakeRef::Indirect { .. } => {
            parsed.remote_url()?.unwrap_or_else(|| cmd.flake.clone())
        }
        _ => cmd.flake.clone(),
    };
    let mut send = session.sender();
    let mut prefetched = jdix_nix_build::prefetch_flake(&reference, |request| send(request))?;
    // As in Nix, the output has `dir` as it was given.
    if let Some(dir) = given_dir.filter(|dir| !dir.is_empty()) {
        for attrs in [&mut prefetched.original, &mut prefetched.locked] {
            attrs["dir"] = dir.clone().into();
        }
    }
    if let Some(original) = indirect_original {
        prefetched.original = original;
    }
    if cmd.json {
        println!("{}", prefetched.json());
    } else {
        eprintln!("{}", redact_text(&prefetched.message()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `jdix lock` opens the flake after it chose where to write the lock. Both
    /// have to be the same checkout.
    #[test]
    fn a_link_that_changes_does_not_split_a_lock() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        for path in ["old", "old/s ub", "new", "new/s ub"] {
            let path = dir.join(path);
            std::fs::create_dir(&path).unwrap();
            std::fs::write(path.join("flake.nix"), "{ outputs = _: { }; }").unwrap();
        }
        let link = dir.join("link");
        let point_to = |name: &str| {
            let _ = std::fs::remove_file(&link);
            std::os::unix::fs::symlink(dir.join(name), &link).unwrap();
        };
        for (form, query, sub) in [
            ("path:", "?dir=s%20ub", "s ub"),
            ("path:", "?dir=x/..", ""),
            ("", "?dir=x/../s%20ub", "s ub"),
            ("", "", ""),
        ] {
            point_to("old");
            let text = format!("{form}{}{query}", link.display());
            let (chosen, reference) = local_dir(Some(&text)).unwrap();
            point_to("new");
            let flake = source::open(&jdix_flake::Quiet, false, &reference).unwrap();
            assert_eq!(flake.root, dir.join("old"), "{text}");
            assert_eq!(flake.flake_dir, sub, "{text}");
            assert_eq!(chosen, flake.root.join(sub), "{text}");
        }
    }

    #[test]
    fn a_lock_with_a_hash_is_made_from_what_was_checked() {
        let base = tempfile::tempdir().unwrap();
        let base = base.path().canonicalize().unwrap();
        let input = |name: &str| {
            format!("{{ inputs.{name}.url = \"path:./{name}\"; outputs = _: {{ }}; }}")
        };
        let write = |path: &str, text: &str| std::fs::write(base.join(path), text).unwrap();
        for path in [
            "src",
            "src/s",
            "src/one",
            "src/two",
            "src/s/one",
            "src/s/two",
        ] {
            std::fs::create_dir(base.join(path)).unwrap();
        }
        for path in ["src/one", "src/two", "src/s/one", "src/s/two"] {
            write(&format!("{path}/flake.nix"), "{ outputs = _: { }; }");
        }
        let offline = |_: &jdix_nix_build::Request<'_>| -> std::io::Result<std::io::Empty> {
            Err(std::io::Error::other("offline"))
        };
        for (query, dir) in [("?", "src"), ("?dir=s&", "src/s")] {
            let declared = format!("{dir}/flake.nix");
            let lock = format!("{dir}/flake.lock");
            let open = |text: &str| {
                let (chosen, reference) = local_dir(Some(text)).unwrap();
                let flake = source::open(&jdix_flake::Quiet, false, &reference).unwrap();
                (chosen, reference, flake)
            };
            let plain = format!("path:{}{query}", base.join("src").display());
            let plain = plain.trim_end_matches(['?', '&']);
            for pinned in [false, true] {
                write(&declared, &input("one"));
                write(&lock, "{}");
                let hash = open(plain).2.snapshot.nar_hash().replace('+', "%2B");
                let text = match pinned {
                    true => format!("path:{}{query}narHash={hash}", base.join("src").display()),
                    false => plain.to_owned(),
                };
                let (chosen, reference, flake) = open(&text);
                // The file changes right after the hash was checked.
                write(&declared, &input("two"));
                let (flake_nix, old) = flake_files(&chosen, &reference, &flake).unwrap();
                assert_eq!(
                    flake_nix,
                    input(if pinned { "one" } else { "two" }),
                    "{text}"
                );
                assert_eq!(old.as_deref(), Some("{}"));
                if pinned {
                    let locker = jdix_nix_build::FlakeLocker::new(&flake_nix, None);
                    let new = locker
                        .resolve_with_source(&flake.snapshot, offline)
                        .unwrap();
                    assert!(new.lock().contains("./one") && !new.lock().contains("./two"));
                }
                for change in [Some("{ }"), None] {
                    match change {
                        Some(text) => write(&lock, text),
                        None => std::fs::remove_file(base.join(&lock)).unwrap(),
                    }
                    match flake_files(&chosen, &reference, &flake) {
                        Ok((_, old)) => assert!(!pinned && old.as_deref() == change),
                        Err(err) => assert!(pinned && err.to_string().contains("changed while")),
                    }
                }
            }
            std::fs::remove_file(base.join(&declared)).unwrap();
        }
    }

    /// Only a lock that Git does not track can be missing from what was checked.
    #[test]
    fn a_tracked_lock_that_comes_back_is_a_change() {
        let base = tempfile::tempdir().unwrap();
        let base = base.path().canonicalize().unwrap();
        for (sub, commit) in [("", true), ("s", true), ("", false), ("s", false)] {
            let root = base.join(format!("{sub}-{commit}"));
            let dir = root.join(sub);
            std::fs::create_dir_all(&dir).unwrap();
            let git = |args: &[&str]| {
                let status = std::process::Command::new("git")
                    .current_dir(&root)
                    .env_clear()
                    .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                    .env("HOME", &base)
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                    .args(["-c", "commit.gpgsign=false"])
                    .args(args)
                    .status();
                assert!(status.unwrap().success(), "{args:?}");
            };
            let lock = dir.join("flake.lock");
            for dir in [&root, &dir] {
                std::fs::write(dir.join("flake.nix"), "{ outputs = _: { }; }").unwrap();
            }
            std::fs::write(&lock, "{}").unwrap();
            git(&["init", "-q"]);
            git(&["add", "-A"]);
            if commit {
                git(&["commit", "-qm", "init"]);
            }
            for form in ["", "git+file://"] {
                let plain = format!("{form}{}?dir={sub}", root.display());
                let read = |text: &str| {
                    let _ = std::fs::remove_file(&lock);
                    let (chosen, reference) = local_dir(Some(text)).unwrap();
                    let flake = source::open(&jdix_flake::Quiet, false, &reference).unwrap();
                    std::fs::write(&lock, "{}").unwrap();
                    let files = flake_files(&chosen, &reference, &flake);
                    (flake, files.map(|(_, old)| old))
                };
                let (flake, files) = read(&plain);
                assert_eq!(files.unwrap().as_deref(), Some("{}"), "{plain}");
                let hash = flake.snapshot.nar_hash().replace('+', "%2B");
                let pinned = format!("{plain}&narHash={hash}");
                let err = read(&pinned).1.unwrap_err().to_string();
                assert!(err.contains("changed while"), "{pinned}: {err}");

                git(&["rm", "-q", "--cached", &format!("./{sub}/flake.lock")]);
                let files = read(&pinned).1;
                assert_eq!(files.unwrap().as_deref(), Some("{}"), "{pinned}");

                // Without an index, nobody knows.
                let (chosen, reference) = local_dir(Some(&pinned)).unwrap();
                let flake = source::open(&jdix_flake::Quiet, false, &reference).unwrap();
                let index = root.join(".git/index");
                std::fs::rename(&index, root.join(".git/away")).unwrap();
                assert!(flake_files(&chosen, &reference, &flake).is_err());
                std::fs::rename(root.join(".git/away"), &index).unwrap();
                git(&["add", "-A"]);
            }
        }
    }

    /// As on a file system that ignores case, both names here are one file.
    #[test]
    fn a_lock_can_be_tracked_under_a_name_in_another_case() {
        let base = tempfile::tempdir().unwrap();
        let root = base.path().canonicalize().unwrap();
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .current_dir(&root)
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .env("HOME", &root)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(args)
                .status();
            assert!(status.unwrap().success(), "{args:?}");
        };
        std::fs::write(root.join("flake.nix"), "{ outputs = _: { }; }").unwrap();
        std::fs::write(root.join("FLAKE.LOCK"), "{}").unwrap();
        git(&["init", "-q"]);
        git(&["add", "-A"]);
        let (lock, other) = (Path::new("flake.lock"), Path::new("FLAKE.LOCK"));
        let ignores_case = root.join(lock).exists();
        if !ignores_case {
            assert_eq!(tracked_name(&root, lock).unwrap(), None);
            std::fs::write(root.join(lock), "{}").unwrap();
            assert_eq!(tracked_name(&root, lock).unwrap(), None);
            std::fs::remove_file(root.join(lock)).unwrap();
            std::fs::hard_link(root.join(other), root.join(lock)).unwrap();
        }
        assert_eq!(tracked_name(&root, lock).unwrap().as_deref(), Some(other));

        // The hash covers such a lock only under the other name.
        let hash = |text: &str| {
            let (chosen, reference) = local_dir(Some(text)).unwrap();
            let flake = source::open(&jdix_flake::Quiet, false, &reference).unwrap();
            let files = flake_files(&chosen, &reference, &flake);
            (flake.snapshot.nar_hash().replace('+', "%2B"), files)
        };
        let plain = format!("git+file://{}", root.display());
        let pinned = format!("{plain}?narHash={}", hash(&plain).0);
        let err = hash(&pinned).1.unwrap_err().to_string();
        assert!(err.contains("changed while"), "{err}");

        if !ignores_case {
            git(&["add", "-A"]);
            assert_eq!(tracked_name(&root, lock).unwrap().as_deref(), Some(lock));
        }
    }

    #[test]
    fn locked_urls() {
        let _watchdog = crate::app::watchdog::Watchdog::start();
        assert_eq!(
            locked_url(
                &json!({"type":"github","owner":"NixOS","repo":"nixpkgs","rev":"dd3c","narHash":"sha256-T8K=","lastModified":1})
            ),
            "github:NixOS/nixpkgs/dd3c?narHash=sha256-T8K%3D"
        );
        assert_eq!(
            locked_url(
                &json!({"type":"git","url":"file:///work/dep","ref":"refs/heads/main","rev":"26a6","narHash":"x"})
            ),
            "git+file:///work/dep?ref=refs/heads/main&rev=26a6"
        );
        assert_eq!(
            locked_url(
                &json!({"type":"git","url":"https://user:secret@example.com/r","rev":"26a6"})
            ),
            "git+https://***@example.com/r?rev=26a6"
        );
    }

    #[test]
    fn inputs_start_at_the_declared_root() {
        let _watchdog = crate::app::watchdog::Watchdog::start();
        let lock = json!({
            "nodes": {
                "a": {"locked": {"type":"github","owner":"o","repo":"a","rev":"1"}},
                "root": {},
                "top": {"inputs": {"a": "a"}}
            },
            "root": "top", "version": 7
        });
        assert_eq!(inputs_text(&lock), "Inputs:\n└───a: github:o/a/1\n");
        let empty = json!({"nodes": {"root": {}}, "root": "root", "version": 7});
        assert_eq!(inputs_text(&empty), "");
    }

    #[test]
    fn publishes_the_lock_atomically_and_under_a_lock() {
        let _watchdog = crate::app::watchdog::Watchdog::start();
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("flake.lock");
        let guard = lock_dir(dir.path()).unwrap();
        // Another writer waits for the guard.
        let other = std::fs::File::open(dir.path()).unwrap();
        assert_eq!(
            rustix::fs::flock(&other, rustix::fs::FlockOperation::NonBlockingLockExclusive),
            Err(rustix::io::Errno::WOULDBLOCK)
        );
        publish(&guard, &path, None, "one\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\n");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        publish(&guard, &path, Some("one\n"), "two\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two\n");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o640);
        // A lock that changed since it was read is not overwritten.
        let err = publish(&guard, &path, Some("one\n"), "three\n").unwrap_err();
        assert!(err.to_string().contains("changed"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two\n");
        // Only the lock is left: no temporary files.
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, ["flake.lock"]);
        drop(guard);
        // Dropping the guard frees the lock. Wait for it rather than try
        // once: a process another test is starting shares the guard's open
        // file between its fork and its exec, which closes it. The
        // watchdog bounds the wait.
        rustix::fs::flock(&other, rustix::fs::FlockOperation::LockExclusive).unwrap();
    }

    #[test]
    fn names_from_a_flake_do_not_control_the_terminal() {
        let _watchdog = crate::app::watchdog::Watchdog::start();
        let (name, shown) = ("a\u{1b}[2J\nb\u{202e}", r"a\u{1b}[2J\u{a}b\u{202e}");
        let lock = json!({
            "nodes": {
                "a": {"locked": {"type":"github","owner":name,"repo":"a"}, "inputs": {name: [name, "b"]}},
                "root": {"inputs": {name: "a"}}
            },
            "root": "root", "version": 7
        });
        assert_eq!(
            inputs_text(&lock),
            format!(
                "Inputs:\n└───{shown}: github:{shown}/a\n    └───{shown} follows input '{shown}/b'\n"
            )
        );

        let mut show = Show {
            text: String::new(),
            warnings: Vec::new(),
        };
        let lines = "one\n\ttwo\u{1b}[2J";
        let tree = json!({"t": "set", "children": {
            name: {"t": "set", "children": {
                "1": {"t": "omitted"},
                "2": {"t": "legacy"},
                "3": {"t": "drv", "name": name, "description": lines},
                "4": {"t": "app", "description": lines},
                "5": {"t": "template", "description": lines},
            }},
        }});
        let json = show.node("", &[], &tree, "");
        assert_eq!(
            show.text,
            format!(
                "└───{shown}\n    \
                 ├───1 omitted (use '--all-systems' to show)\n    \
                 ├───2 omitted (use '--legacy' to show)\n    \
                 ├───3: package '{shown}'\n    \
                 ├───4: app: one\n\ttwo\\u{{1b}}[2J\n    \
                 └───5: template: one\n\ttwo\\u{{1b}}[2J\n"
            )
        );
        assert_eq!(
            show.warnings,
            [
                format!("{shown}.1 omitted (use '--all-systems' to show)"),
                format!("{shown}.2 omitted (use '--legacy' to show)"),
            ]
        );
        // Other programs read this.
        assert_eq!(json[name]["3"]["name"], name);
        assert_eq!(json[name]["3"]["description"], lines);
        assert_eq!(json[name]["4"]["description"], lines);
    }

    #[test]
    fn follows_and_nesting() {
        let _watchdog = crate::app::watchdog::Watchdog::start();
        let lock = json!({
            "nodes": {
                "a": {"locked": {"type":"github","owner":"o","repo":"a","rev":"1"}, "inputs": {"b": ["b"]}},
                "b": {"locked": {"type":"github","owner":"o","repo":"b","rev":"2"}},
                "root": {"inputs": {"a": "a", "b": "b"}}
            },
            "root": "root", "version": 7
        });
        let mut out = String::new();
        input_tree(&lock, "root", "", &mut out, &mut BTreeSet::new());
        assert_eq!(
            out,
            "├───a: github:o/a/1\n│   └───b follows input 'b'\n└───b: github:o/b/2\n"
        );
    }
}
