//! `jdix config` (alias `settings`): inspect, explain, and edit configuration.

use super::settings::{DiscoveredFile, Settings};
use super::{Error, Result};
use serde::Serialize;
use std::path::{Path, PathBuf};
use usage_config::{FileScope, LayerCtx, PropMeta, Resolved, Scope, SourceKind, Value};
use usage_rs::{Args, Subcommands};

/// Inspect, explain, and modify jdix configuration
#[derive(Args, Debug)]
#[usage(args_conflicts_with_subcommands = true, effect = "read")]
pub struct ConfigCmd {
    #[usage(subcommand)]
    pub command: Option<ConfigVerb>,

    /// Print JSON
    #[usage(long)]
    pub json: bool,
}

#[derive(Subcommands, Debug)]
pub enum ConfigVerb {
    /// List every setting and its resolved value
    #[usage(alias = "ls")]
    List(ListCmd),
    /// Print the resolved value of one setting
    Get(GetCmd),
    /// Set a setting in a TOML configuration file
    Set(SetCmd),
    /// Remove a setting from a TOML configuration file
    Unset(UnsetCmd),
    /// Show where a setting's value came from and what else was considered
    #[usage(alias = "why")]
    Explain(ExplainCmd),
    /// List active configuration files in load order (lowest to highest precedence)
    Files(FilesCmd),
}

/// List every setting and its resolved value
#[derive(Args, Debug)]
#[usage(effect = "read")]
pub struct ListCmd {
    /// Print JSON
    #[usage(long)]
    pub json: bool,
}

/// Print the resolved value of one setting
#[derive(Args, Debug)]
#[usage(effect = "read")]
pub struct GetCmd {
    /// Print JSON
    #[usage(long)]
    pub json: bool,
    /// Setting key (e.g. offline, substituters, connect-timeout)
    #[usage(arg)]
    pub key: String,
}

/// Set a setting in a TOML configuration file
#[derive(Args, Debug)]
#[usage(effect = "write")]
pub struct SetCmd {
    /// Write to the user's global config ($XDG_CONFIG_HOME/jdix/config.toml)
    #[usage(long)]
    pub global: bool,
    /// Write to a local override file (jdix.local.toml or .config/jdix.local.toml)
    #[usage(long)]
    pub local: bool,
    /// Write to the project file (jdix.toml or .config/jdix.toml; the default)
    #[usage(long)]
    pub project: bool,
    /// Setting key
    #[usage(arg)]
    pub key: String,
    /// Value to write (comma-separated for list settings)
    #[usage(arg)]
    pub value: String,
}

/// Remove a setting from a TOML configuration file
#[derive(Args, Debug)]
#[usage(effect = "destructive")]
pub struct UnsetCmd {
    /// Edit the user's global config ($XDG_CONFIG_HOME/jdix/config.toml)
    #[usage(long)]
    pub global: bool,
    /// Edit the local override file (jdix.local.toml or .config/jdix.local.toml)
    #[usage(long)]
    pub local: bool,
    /// Edit the project file (jdix.toml or .config/jdix.toml; the default)
    #[usage(long)]
    pub project: bool,
    /// Setting key
    #[usage(arg)]
    pub key: String,
}

/// Show where a setting's value came from and what else was considered
#[derive(Args, Debug)]
#[usage(effect = "read")]
pub struct ExplainCmd {
    /// Setting key
    #[usage(arg)]
    pub key: String,
}

/// List active configuration files in load order (lowest to highest precedence)
#[derive(Args, Debug)]
#[usage(effect = "read")]
pub struct FilesCmd {
    /// Print JSON
    #[usage(long)]
    pub json: bool,
}

#[derive(Serialize)]
struct JsonSetting<'a> {
    key: &'a str,
    value: serde_json::Value,
    default: serde_json::Value,
    r#type: String,
    env: Option<&'a str>,
    origin: Option<String>,
    is_default: bool,
}

#[derive(Serialize)]
struct JsonConfigFile {
    path: String,
    scope: &'static str,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TargetScope {
    Global,
    Local,
    Project,
}

pub fn run(cmd: ConfigCmd, resolved: &Resolved, active_files: &[DiscoveredFile]) -> Result<()> {
    match cmd.command {
        None => list(resolved, cmd.json),
        Some(ConfigVerb::List(sub)) => list(resolved, sub.json || cmd.json),
        Some(ConfigVerb::Get(sub)) => get(resolved, &sub.key, sub.json || cmd.json),
        Some(ConfigVerb::Set(sub)) => set(&sub),
        Some(ConfigVerb::Unset(sub)) => unset(&sub),
        Some(ConfigVerb::Explain(sub)) => explain(resolved, &sub.key),
        Some(ConfigVerb::Files(sub)) => files(active_files, sub.json || cmd.json),
    }
}

fn list(resolved: &Resolved, json: bool) -> Result<()> {
    if !json {
        for line in usage_config::explain::list(resolved) {
            println!("{line}");
        }
        return Ok(());
    }
    let registry = resolved.registry();
    let mut ids: Vec<_> = registry
        .ids()
        .filter(|id| !registry.get(*id).hide && registry.get(*id).renamed_to.is_none())
        .collect();
    ids.sort_by_key(|id| registry.get(*id).key);

    let entries: Vec<JsonSetting<'_>> = ids
        .into_iter()
        .map(|id| {
            let meta = registry.get(id);
            let value = resolved.get(id).map_or(serde_json::Value::Null, to_json);
            let default = meta
                .default
                .map_or(serde_json::Value::Null, |c| to_json(&c.to_value()));
            let origin = resolved.origin(id);
            let is_default = origin.is_none_or(|o| o.kind == SourceKind::DEFAULTS);
            JsonSetting {
                key: meta.key,
                value,
                default,
                r#type: meta.ty.name(),
                env: meta.envs.first().copied(),
                origin: origin.map(|o| o.describe().to_owned()),
                is_default,
            }
        })
        .collect();
    println!("{}", serde_json::to_string_pretty(&entries)?);
    Ok(())
}

fn get(resolved: &Resolved, key: &str, json: bool) -> Result<()> {
    let registry = resolved.registry();
    let found = registry
        .lookup(key)
        .ok_or_else(|| Error::msg(format!("unknown setting '{key}'")))?;
    let val = resolved.get(found.id);
    if json {
        let out = val.map_or(serde_json::Value::Null, to_json);
        println!("{}", serde_json::to_string(&out)?);
        return Ok(());
    }
    match val {
        None => {}
        Some(Value::List(items)) => {
            for item in items {
                println!("{}", item.display());
            }
        }
        Some(other) => println!("{}", other.display()),
    }
    Ok(())
}

fn explain(resolved: &Resolved, key: &str) -> Result<()> {
    let text = usage_config::explain(resolved, key)
        .ok_or_else(|| Error::msg(format!("unknown setting '{key}'")))?;
    print!("{text}");
    Ok(())
}

fn files(active_files: &[DiscoveredFile], json: bool) -> Result<()> {
    if !json {
        for file in active_files {
            println!("{}", file.path.display());
        }
        return Ok(());
    }
    let out: Vec<JsonConfigFile> = active_files
        .iter()
        .map(|f| JsonConfigFile {
            path: f.path.display().to_string(),
            scope: match f.scope {
                FileScope::System => "system",
                FileScope::Global => "global",
                FileScope::Project => "project",
            },
        })
        .collect();
    println!("{}", serde_json::to_string_pretty(&out)?);
    Ok(())
}

fn set(cmd: &SetCmd) -> Result<()> {
    let target = pick_scope(cmd.global, cmd.local, cmd.project)?;
    let registry = Settings::SETTINGS_REGISTRY;
    let found = registry
        .lookup(&cmd.key)
        .ok_or_else(|| Error::msg(format!("unknown setting '{}'", cmd.key)))?;
    let meta = registry.get(found.id);
    check_writable_scope(meta, target)?;

    let ctx = LayerCtx::new(registry);
    let parsed = ctx.parse(found.id, &cmd.value).map_err(|err| {
        Error::msg(format!(
            "invalid value for '{}': expected {}",
            meta.key, err.expected
        ))
    })?;
    let toml_val = to_toml(&parsed)?;

    let path = target_file(target)?;
    let mut table = read_toml_table(&path)?;
    for alias in meta.aliases {
        table.remove(*alias);
    }
    table.insert(meta.key.to_owned(), toml_val);
    write_toml_table(&path, &table)
}

fn unset(cmd: &UnsetCmd) -> Result<()> {
    let target = pick_scope(cmd.global, cmd.local, cmd.project)?;
    let registry = Settings::SETTINGS_REGISTRY;
    let found = registry
        .lookup(&cmd.key)
        .ok_or_else(|| Error::msg(format!("unknown setting '{}'", cmd.key)))?;
    let meta = registry.get(found.id);
    check_writable_scope(meta, target)?;

    let path = target_file(target)?;
    if !path.is_file() {
        return Ok(());
    }
    let mut table = read_toml_table(&path)?;
    table.remove(meta.key);
    for alias in meta.aliases {
        table.remove(*alias);
    }
    write_toml_table(&path, &table)
}

fn pick_scope(global: bool, local: bool, project: bool) -> Result<TargetScope> {
    match (global, local, project) {
        (true, false, false) => Ok(TargetScope::Global),
        (false, true, false) => Ok(TargetScope::Local),
        (false, false, _) => Ok(TargetScope::Project),
        _ => Err(Error::Usage(
            "pass at most one of '--global', '--local' or '--project'".into(),
        )),
    }
}

fn check_writable_scope(meta: &PropMeta, target: TargetScope) -> Result<()> {
    match meta.scope {
        Scope::Global if target != TargetScope::Global => Err(Error::msg(format!(
            "'{}' is a global setting; pass '--global' to write it to config.toml",
            meta.key
        ))),
        Scope::Env => Err(Error::msg(format!(
            "'{}' can only be set through an environment variable",
            meta.key
        ))),
        _ => Ok(()),
    }
}

fn target_file(target: TargetScope) -> Result<PathBuf> {
    match target {
        TargetScope::Global => {
            let base = match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
                Some(dir) if Path::new(&dir).is_absolute() => PathBuf::from(dir),
                _ => std::env::var_os("HOME")
                    .filter(|h| !h.is_empty())
                    .map(PathBuf::from)
                    .ok_or_else(|| Error::msg("neither XDG_CONFIG_HOME nor HOME is set"))?
                    .join(".config"),
            };
            Ok(base.join("jdix").join("config.toml"))
        }
        TargetScope::Local => {
            let cwd = std::env::current_dir()?;
            let plain_local = cwd.join("jdix.local.toml");
            let dot_local = cwd.join(".config/jdix.local.toml");
            if plain_local.is_file() {
                Ok(plain_local)
            } else if dot_local.is_file()
                || (!cwd.join("jdix.toml").is_file() && cwd.join(".config/jdix.toml").is_file())
            {
                Ok(dot_local)
            } else {
                Ok(plain_local)
            }
        }
        TargetScope::Project => {
            let cwd = std::env::current_dir()?;
            let plain = cwd.join("jdix.toml");
            let dot = cwd.join(".config/jdix.toml");
            if !plain.is_file() && dot.is_file() {
                Ok(dot)
            } else {
                Ok(plain)
            }
        }
    }
}

fn read_toml_table(path: &Path) -> Result<toml::Table> {
    match std::fs::read_to_string(path) {
        Ok(text) => toml::from_str(&text).map_err(|err| {
            let err = super::settings::without_source(&err.to_string());
            Error::msg(format!("{}: {err}", path.display()))
        }),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(toml::Table::new()),
        Err(err) => Err(Error::msg(format!("reading {}: {err}", path.display()))),
    }
}

fn write_toml_table(path: &Path, table: &toml::Table) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| Error::msg(format!("creating {}: {err}", parent.display())))?;
    }
    let text = toml::to_string_pretty(table)
        .map_err(|err| Error::msg(format!("formatting {}: {err}", path.display())))?;
    std::fs::write(path, text)
        .map_err(|err| Error::msg(format!("writing {}: {err}", path.display())))
}

fn to_json(val: &Value) -> serde_json::Value {
    match val {
        Value::Bool(b) => serde_json::Value::Bool(*b),
        Value::Int(i) => serde_json::Value::Number((*i).into()),
        Value::Float(f) => serde_json::Number::from_f64(*f)
            .map_or(serde_json::Value::Null, serde_json::Value::Number),
        Value::String(s) => serde_json::Value::String(s.clone()),
        Value::List(items) => serde_json::Value::Array(items.iter().map(to_json).collect()),
        Value::Map(entries) => super::sorted(serde_json::Value::Object(
            entries
                .iter()
                .map(|(k, v)| (k.clone(), to_json(v)))
                .collect(),
        )),
    }
}

fn to_toml(val: &Value) -> Result<toml::Value> {
    Ok(match val {
        Value::Bool(b) => toml::Value::Boolean(*b),
        Value::Int(i) => toml::Value::Integer(*i),
        Value::Float(f) => toml::Value::Float(*f),
        Value::String(s) => toml::Value::String(s.clone()),
        Value::List(items) => {
            toml::Value::Array(items.iter().map(to_toml).collect::<Result<Vec<_>>>()?)
        }
        Value::Map(entries) => {
            let mut table = toml::Table::new();
            for (k, v) in entries {
                table.insert(k.clone(), to_toml(v)?);
            }
            toml::Value::Table(table)
        }
    })
}
