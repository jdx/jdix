//! Development environments for `print-dev-env` and `develop`.
//!
//! stdenv setup runs once per shell derivation in mise-pkg's sandbox. Its
//! variables and functions are relocated to host paths and kept, in the
//! JSON form `print-dev-env --json` prints, beside the relocated inputs.
//! Later calls reuse that record, so shell activation (direnv) never runs
//! package code.
use crate::flakeref::Installable;
use crate::realise::{Prefix, Runtime, Session};
use crate::{Error, Result, store};
#[cfg(target_os = "linux")]
use mise_pkg_nix_build::ShellVariable;
use mise_pkg_nix_build::{DevShellPlan, DevShellReceipt, Installable as Select, check_sandbox};
use serde::{Deserialize, Serialize};
use serde_json::Value;
#[cfg(target_os = "linux")]
use serde_json::{Map, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

/// Variables the script leaves out, as upstream does: the shell sets them.
const NOT_IN_SCRIPT: &[&str] = &[
    "HOME",
    "NIX_BUILD_TOP",
    "NIX_ENFORCE_PURITY",
    "NIX_LOG_FD",
    "TEMP",
    "TEMPDIR",
    "TERM",
    "TMP",
    "TMPDIR",
    "TZ",
];

/// Variables setup's shell has only because it ran in mise-pkg's sandbox.
#[cfg(target_os = "linux")]
const SANDBOX_ONLY: &[&str] = &[
    "HOSTNAME",
    "NIX_SSL_CERT_FILE",
    "OPTIND",
    "PWD",
    "SHLVL",
    "SSL_CERT_FILE",
];

/// A captured environment and where its inputs live.
#[derive(Serialize, Deserialize)]
pub struct Captured {
    /// `{"bashFunctions":…,"variables":…}`, with host paths for inputs and
    /// logical store paths for the shell's own outputs.
    pub env: Value,
    /// Output name to logical store path.
    pub outputs: BTreeMap<String, String>,
    /// The kept prefix id.
    pub prefix: String,
    /// Where this capture came from. Not kept with the record: the same
    /// shell can come from more than one checkout.
    #[serde(skip)]
    pub origin: Option<Origin>,
}

/// The flake and attribute a capture was requested for, which a hook grant
/// names.
#[derive(Clone, Debug)]
pub struct Origin {
    /// The project root: the Git worktree or the flake directory.
    pub root: PathBuf,
    /// The flake's directory below `root`, slash-separated, or `.`.
    pub flake: String,
    /// The dev-shell attribute, such as `devShells.x86_64-linux.default`.
    /// A bare name stands for `devShells.<system>.<name>`.
    pub attribute: String,
}

impl Captured {
    /// The prefix directory, which also holds profile targets.
    pub fn dir(&self, root: &Path) -> PathBuf {
        root.join(&self.prefix)
    }

    /// The `--json` document. Keys are sorted, as upstream prints them.
    pub fn json(&self) -> String {
        self.env.to_string()
    }

    /// The Bash script, with outputs under `$PWD/outputs`. It ends by
    /// running the shell hook, as upstream's does.
    pub fn script(&self, cwd: &Path) -> String {
        self.script_with(cwd, true)
    }

    /// The Bash script, running the shell hook only when `hook` is set.
    pub fn script_with(&self, cwd: &Path, hook: bool) -> String {
        let mut out = String::from(
            "unset shellHook\nPATH=${PATH:-}\nnix_saved_PATH=\"$PATH\"\nXDG_DATA_DIRS=${XDG_DATA_DIRS:-}\nnix_saved_XDG_DATA_DIRS=\"$XDG_DATA_DIRS\"\n",
        );
        let local = |text: &str| self.local(cwd, text);
        if let Some(vars) = self.env["variables"].as_object() {
            for (name, var) in vars {
                if NOT_IN_SCRIPT.contains(&name.as_str()) {
                    continue;
                }
                match (var["type"].as_str(), &var["value"]) {
                    (Some("exported"), Value::String(v)) => {
                        out += &format!("{name}={}\nexport {name}\n", quote(&local(v)));
                    }
                    (Some("var"), Value::String(v)) => {
                        out += &format!("{name}={}\n", quote(&local(v)));
                    }
                    (Some("array"), Value::Array(items)) => {
                        out += &format!("declare -a {name}=(");
                        for item in items {
                            out += &quote(&local(item.as_str().unwrap_or_default()));
                            out += " ";
                        }
                        out += ")\n";
                    }
                    (Some("associative"), Value::Object(items)) => {
                        out += &format!("declare -A {name}=(");
                        for (key, item) in items {
                            out += &format!(
                                "[{}]={} ",
                                quote(key),
                                quote(&local(item.as_str().unwrap_or_default()))
                            );
                        }
                        out += ")\n";
                    }
                    _ => {}
                }
            }
        }
        if let Some(functions) = self.env["bashFunctions"].as_object() {
            for (name, body) in functions {
                out += &format!("{name} ()\n{{\n{}}}\n", body.as_str().unwrap_or_default());
            }
        }
        out += "PATH=\"$PATH${nix_saved_PATH:+:$nix_saved_PATH}\"\n";
        out += "XDG_DATA_DIRS=\"$XDG_DATA_DIRS${nix_saved_XDG_DATA_DIRS:+:$nix_saved_XDG_DATA_DIRS}\"\n";
        out += "export NIX_BUILD_TOP=\"$(mktemp -d -t nix-shell.XXXXXX)\"\n";
        for name in ["TMP", "TMPDIR", "TEMP", "TEMPDIR"] {
            out += &format!("export {name}=\"$NIX_BUILD_TOP\"\n");
        }
        if hook {
            out += "eval \"${shellHook:-}\"\n";
        } else {
            out += "unset shellHook\n";
        }
        out
    }

    /// The shell's own outputs under `$PWD/outputs`, as the script has them.
    fn local(&self, cwd: &Path, text: &str) -> String {
        let mut text = text.to_owned();
        for (name, logical) in &self.outputs {
            let host = cwd.join("outputs").join(name);
            text = text.replace(logical.as_str(), &host.display().to_string());
        }
        text
    }

    /// Exported variables the script sets, in name order, for shells other
    /// than Bash. `PATH` and `XDG_DATA_DIRS` hold only the shell's entries;
    /// the caller appends the current value.
    pub fn exported(&self, cwd: &Path) -> Vec<(String, String)> {
        let Some(vars) = self.env["variables"].as_object() else {
            return Vec::new();
        };
        vars.iter()
            .filter(|(name, _)| !NOT_IN_SCRIPT.contains(&name.as_str()))
            .filter_map(|(name, var)| match (var["type"].as_str(), &var["value"]) {
                (Some("exported"), Value::String(v)) => Some((name.clone(), self.local(cwd, v))),
                _ => None,
            })
            .collect()
    }

    /// The `shellHook` text, when the shell has one.
    pub fn shell_hook(&self) -> Option<&str> {
        self.env["variables"]["shellHook"]["value"]
            .as_str()
            .filter(|hook| !hook.is_empty())
    }

    /// The host path of the shell's Bash, for `develop`.
    pub fn bash(&self) -> Option<PathBuf> {
        let value = self.env["variables"]["BASH"]["value"].as_str()?;
        let path = PathBuf::from(value);
        path.is_file().then_some(path)
    }
}

/// Bash single quoting.
pub fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// Upstream keeps a function's body between its braces.
#[cfg(any(target_os = "linux", test))]
fn function_body(declared: &str) -> String {
    let body = declared.strip_prefix('{').unwrap_or(declared);
    let body = body.strip_suffix('\n').unwrap_or(body);
    let body = body.strip_suffix('}').unwrap_or(body);
    body.to_owned()
}

/// Evaluate and capture the development environment of an installable.
pub fn capture(session: &Session, text: Option<&str>) -> Result<Captured> {
    let text = text.unwrap_or(".");
    let Installable::Flake { flake, attr, .. } = session.installable(text)? else {
        return Err(Error::Unsupported(
            "store paths as development shells".into(),
        ));
    };
    let (flake, inputs) = session.open(&flake)?;
    let fetches = session.fetches();
    let selected = (!attr.is_empty()).then_some(attr.as_str());
    let resolved = session.resolve(&flake, &inputs, Select::DevShell(selected), &fetches)?;
    let closure = &resolved.closure;
    let origin = Origin {
        root: flake.root.clone(),
        flake: if flake.flake_dir.is_empty() {
            ".".into()
        } else {
            flake.flake_dir.clone()
        },
        attribute: match selected {
            None => format!("devShells.{}.default", session.system()),
            Some(name) if !name.contains('.') => {
                format!("devShells.{}.{name}", session.system())
            }
            Some(path) => path.to_owned(),
        },
    };
    let with_origin = |mut captured: Captured| {
        captured.origin = Some(origin.clone());
        captured
    };

    let identity = format!("devenv-v2:{}", closure.drv_path);
    let runtime = Runtime::open(&session.root, &identity)?;
    if let Some(saved) = runtime.read::<Captured>()?
        && Prefix::existing(&session.root, &saved.prefix).is_some()
    {
        return Ok(with_origin(saved));
    }

    let plan = dev_shell_plan(session, &flake.snapshot, closure, &runtime, &fetches)?;
    capture_plan(session, &plan, closure.drv_path.as_str(), &runtime).map(with_origin)
}

fn dev_shell_plan(
    session: &Session,
    snapshot: &mise_pkg_nix_build::LocalFlake,
    closure: &mise_pkg_nix_build::FlakeClosure,
    runtime: &Runtime,
    fetches: &mise_pkg_nix_build::LockedFetches<'_, crate::realise::Send>,
) -> Result<DevShellPlan> {
    #[derive(Serialize, Deserialize)]
    struct Saved {
        receipt: DevShellReceipt,
    }
    let identity = format!("devshell:{}", closure.drv_path);
    if let Some(saved) = runtime.read_for::<Saved>(&identity)? {
        return Ok(saved.receipt.replay(
            snapshot,
            closure,
            &session.client.borrow(),
            &runtime.store,
        )?);
    }
    match snapshot.dev_shell_recorded(closure, &session.client.borrow(), &runtime.store, |key| {
        session.substitute(key)
    }) {
        Ok((plan, receipt)) => {
            runtime.publish_for(&identity, &Saved { receipt })?;
            Ok(plan)
        }
        Err(substitution) => {
            if session.settings.offline {
                return Err(substitution.into());
            }
            session.report.debug(&format!(
                "building the development shell's inputs: {substitution}"
            ));
            local_plan(session, snapshot, closure, fetches)
        }
    }
}

fn local_plan(
    session: &Session,
    snapshot: &mise_pkg_nix_build::LocalFlake,
    closure: &mise_pkg_nix_build::FlakeClosure,
    fetches: &mise_pkg_nix_build::LockedFetches<'_, crate::realise::Send>,
) -> Result<DevShellPlan> {
    match check_sandbox() {
        Ok(mise_pkg_nix_build::SandboxCheck::Verified) => {}
        Ok(_) => return Err(Error::msg("could not verify the build sandbox")),
        Err(err) => {
            return Err(Error::msg(format!(
                "the build sandbox is unavailable: {err}"
            )));
        }
    }
    let key = hex::encode(Sha256::digest(closure.drv_path.as_bytes()));
    let work = session.root.join("local").join(format!("shell-{key}"));
    crate::realise::remove_tree(&work)?;
    let (store, builds) = (work.join("store"), work.join("builds"));
    crate::fs::private_dir(&store)?;
    crate::fs::private_dir(&builds)?;
    let recorded = snapshot.plan_dev_shell_recorded(
        closure,
        &session.client.borrow(),
        mise_pkg_nix_build::BuildDirs::new(&store, &builds),
        mise_pkg_nix_build::PlanOptions::new().with_fetches(fetches),
        |key: &str| session.substitute(key),
    )?;
    crate::realise::announce(&*session.report, recorded.plan());
    let http = session.http.clone();
    let (plan, _receipt) =
        recorded.realize_dev_shell_trusted_with_downloads(closure, |url: &str| http.get(url))?;
    Ok(plan)
}

#[cfg(target_os = "linux")]
fn capture_plan(
    session: &Session,
    plan: &DevShellPlan,
    drv_path: &str,
    runtime: &Runtime,
) -> Result<Captured> {
    let mut env = plan.environment_trusted()?;
    let mut prefix = Prefix::new(&session.root)?;
    let report = plan.relocate_inputs(&prefix.path(), &prefix.path())?;
    env.relocate(&report)?;

    let placeholders: Vec<(String, String)> = env
        .outputs
        .values()
        .map(|o| (o.path.clone(), o.store_path.clone()))
        .collect();
    let logical = |text: &str| {
        let mut text = text.to_owned();
        for (placeholder, store_path) in &placeholders {
            text = text.replace(placeholder.as_str(), store_path);
        }
        text
    };
    let mut variables = Map::new();
    for (name, var) in &env.variables {
        // The sandbox's shell state, which upstream does not record.
        if SANDBOX_ONLY.contains(&name.as_str()) {
            continue;
        }
        let value = match var {
            ShellVariable::Exported(v) | ShellVariable::Var(v) => {
                // passAsFile values name files in the sandbox's build directory.
                if name.ends_with("Path") && v.starts_with("/build/") {
                    continue;
                }
                let v = match name.as_str() {
                    "name" => format!("{v}-env"),
                    "OLDPWD" => String::new(),
                    // As a builder sees it with `cores = 0`: every CPU.
                    "NIX_BUILD_CORES" => std::thread::available_parallelism()
                        .map_or(1, usize::from)
                        .to_string(),
                    _ => logical(v),
                };
                let kind = if matches!(var, ShellVariable::Exported(_)) {
                    "exported"
                } else {
                    "var"
                };
                json!({ "type": kind, "value": v })
            }
            ShellVariable::Array(items) => json!({
                "type": "array",
                "value": items.iter().map(|i| logical(i)).collect::<Vec<_>>(),
            }),
            ShellVariable::Associative(items) => json!({
                "type": "associative",
                "value": items.iter().map(|(k, v)| (k.clone(), logical(v))).collect::<BTreeMap<_, _>>(),
            }),
        };
        variables.insert(name.clone(), value);
    }
    variables.insert(
        "IN_NIX_SHELL".into(),
        json!({ "type": "exported", "value": "impure" }),
    );
    let functions: Map<String, Value> = env
        .functions
        .iter()
        .map(|(name, body)| (name.clone(), Value::String(function_body(body))))
        .collect();
    let captured = Captured {
        env: json!({ "bashFunctions": functions, "variables": variables }),
        outputs: env
            .outputs
            .iter()
            .map(|(name, o)| (name.clone(), o.store_path.clone()))
            .collect(),
        prefix: prefix.id(),
        origin: None,
    };
    prefix.retain(drv_path, &prefix.path())?;
    runtime.publish(&captured)?;
    Ok(captured)
}

#[cfg(not(target_os = "linux"))]
fn capture_plan(
    _session: &Session,
    _plan: &DevShellPlan,
    _drv_path: &str,
    _runtime: &Runtime,
) -> Result<Captured> {
    Err(Error::Unsupported(
        "development environments on macOS yet".into(),
    ))
}

/// Point `profile` at a new generation holding this environment, unless the
/// current generation already holds the same one.
pub fn write_profile(root: &Path, profile: &Path, captured: &Captured) -> Result<()> {
    let json = captured.json();
    let digest = hex::encode(&Sha256::digest(json.as_bytes())[..16]);
    let target = captured.dir(root).join(format!("env-{digest}.json"));
    if !target.exists() {
        let temp = captured.dir(root).join(format!(".env-{digest}.tmp"));
        fs::write(&temp, &json)?;
        fs::rename(&temp, &target)?;
    }
    let profile = std::path::absolute(profile)?;
    let parent = profile
        .parent()
        .ok_or_else(|| Error::msg("invalid profile path"))?;
    let name = profile
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| Error::msg("invalid profile path"))?;
    fs::create_dir_all(parent)?;
    let generations = generations(parent, name)?;
    let current = fs::read_link(&profile).ok();
    if let Some((_, link)) = generations
        .iter()
        .find(|(_, link)| current.as_deref() == Some(Path::new(link)))
        && fs::read_link(parent.join(link)).is_ok_and(|t| t == target)
    {
        return Ok(());
    }
    let next = generations.iter().map(|(n, _)| *n).max().unwrap_or(0) + 1;
    let link = format!("{name}-{next}-link");
    symlink(&target, parent.join(&link))?;
    let temp = parent.join(format!(".{name}.jdix-tmp-{}", std::process::id()));
    let _ = fs::remove_file(&temp);
    symlink(&link, &temp)?;
    fs::rename(&temp, &profile)?;
    let lock = parent.join(format!("{name}.lock"));
    if !lock.exists() {
        fs::File::create(&lock)?;
    }
    store::register(root, &profile)
}

/// `<name>-<n>-link` entries beside a profile.
pub fn generations(parent: &Path, name: &str) -> Result<Vec<(u64, String)>> {
    let mut found = Vec::new();
    let entries = match fs::read_dir(parent) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(found),
        Err(err) => return Err(err.into()),
    };
    for entry in entries {
        let file = entry?.file_name();
        let Some(file) = file.to_str() else { continue };
        if let Some(n) = file
            .strip_prefix(name)
            .and_then(|rest| rest.strip_prefix('-'))
            .and_then(|rest| rest.strip_suffix("-link"))
            .and_then(|n| n.parse::<u64>().ok())
        {
            found.push((n, file.to_owned()));
        }
    }
    found.sort();
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn captured() -> Captured {
        Captured {
            env: json!({
                "bashFunctions": { "greet": " \n    echo hi\n" },
                "variables": {
                    "FOO": { "type": "exported", "value": "it's" },
                    "BASH": { "type": "var", "value": "/x/bash" },
                    "HOME": { "type": "exported", "value": "/homeless-shelter" },
                    "list": { "type": "array", "value": ["a", "b c"] },
                    "none": { "type": "array", "value": [] },
                    "out": { "type": "exported", "value": "/nix/store/aaaa-shell" },
                    "flags": { "type": "exported", "value": "-L/nix/store/aaaa-shell/lib" },
                },
            }),
            outputs: BTreeMap::from([("out".into(), "/nix/store/aaaa-shell".into())]),
            prefix: "ab".into(),
            origin: None,
        }
    }

    #[test]
    fn script_matches_upstream_layout() {
        let script = captured().script(Path::new("/work"));
        let expected = "unset shellHook
PATH=${PATH:-}
nix_saved_PATH=\"$PATH\"
XDG_DATA_DIRS=${XDG_DATA_DIRS:-}
nix_saved_XDG_DATA_DIRS=\"$XDG_DATA_DIRS\"
BASH='/x/bash'
FOO='it'\\''s'
export FOO
flags='-L/work/outputs/out/lib'
export flags
declare -a list=('a' 'b c' )
declare -a none=()
out='/work/outputs/out'
export out
greet ()
{
\x20
    echo hi
}
PATH=\"$PATH${nix_saved_PATH:+:$nix_saved_PATH}\"
XDG_DATA_DIRS=\"$XDG_DATA_DIRS${nix_saved_XDG_DATA_DIRS:+:$nix_saved_XDG_DATA_DIRS}\"
export NIX_BUILD_TOP=\"$(mktemp -d -t nix-shell.XXXXXX)\"
export TMP=\"$NIX_BUILD_TOP\"
export TMPDIR=\"$NIX_BUILD_TOP\"
export TEMP=\"$NIX_BUILD_TOP\"
export TEMPDIR=\"$NIX_BUILD_TOP\"
eval \"${shellHook:-}\"
";
        assert_eq!(script, expected);
    }

    #[test]
    fn function_bodies_drop_their_braces() {
        assert_eq!(function_body("{ \n    echo hi\n}"), " \n    echo hi\n");
        assert_eq!(function_body("{ \n    echo hi\n}\n"), " \n    echo hi\n");
    }

    #[test]
    fn profiles_bump_only_on_change() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        std::fs::set_permissions(&root, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        fs::create_dir(root.join("ab")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("flake-profile");
        let mut c = captured();
        write_profile(&root, &profile, &c).unwrap();
        write_profile(&root, &profile, &c).unwrap();
        assert_eq!(
            fs::read_link(&profile).unwrap(),
            Path::new("flake-profile-1-link")
        );
        c.env["variables"]["FOO"]["value"] = json!("changed");
        write_profile(&root, &profile, &c).unwrap();
        assert_eq!(
            fs::read_link(&profile).unwrap(),
            Path::new("flake-profile-2-link")
        );
        assert!(dir.path().join("flake-profile.lock").exists());
        assert_eq!(generations(dir.path(), "flake-profile").unwrap().len(), 2);
    }
}
