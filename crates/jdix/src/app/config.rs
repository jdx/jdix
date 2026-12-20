//! Read nix.conf for the settings jdix uses. jdix never writes it.
//!
//! Order, later wins: `$NIX_CONF_DIR/nix.conf` (default /etc/nix), each
//! `$XDG_CONFIG_DIRS/nix/nix.conf` from lowest priority, then
//! `$XDG_CONFIG_HOME/nix/nix.conf`, or `$NIX_USER_CONF_FILES` in place of
//! the last two, then `$NIX_CONFIG`, then `--option` and dedicated flags.
use super::args::Globals;
use super::{Error, Result};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

pub const DEFAULT_SUBSTITUTER: &str = "https://cache.nixos.org";
pub const DEFAULT_KEY: &str = "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=";

#[derive(Clone, Debug)]
pub struct Config {
    pub substituters: Vec<String>,
    pub trusted_public_keys: Vec<String>,
    pub accept_flake_config: bool,
    /// The caller refused flake settings for this command, so neither a
    /// remembered answer nor a prompt may accept one.
    pub refuse_flake_config: bool,
    pub warn_dirty: bool,
    pub system: Option<String>,
    pub bash_prompt: Option<String>,
    pub bash_prompt_prefix: Option<String>,
    pub bash_prompt_suffix: Option<String>,
    pub connect_timeout: u64,
    /// `cores` from nix.conf, `--option cores`, or `--cores`. `0` means every
    /// available CPU, as in Nix.
    pub cores: Option<u32>,
    /// `host[:port]=token` entries from `access-tokens` / `extra-access-tokens`.
    pub access_tokens: Vec<String>,
    /// `offline = true` in jdix's own configuration.
    pub offline: bool,
    /// Settings jdix read but does not use, for `-v`.
    pub ignored: BTreeSet<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            substituters: vec![DEFAULT_SUBSTITUTER.into()],
            trusted_public_keys: vec![DEFAULT_KEY.into()],
            accept_flake_config: false,
            refuse_flake_config: false,
            warn_dirty: true,
            system: None,
            bash_prompt: None,
            bash_prompt_prefix: None,
            bash_prompt_suffix: None,
            connect_timeout: 10,
            cores: None,
            access_tokens: Vec::new(),
            offline: false,
            ignored: BTreeSet::new(),
        }
    }
}

fn words(value: &str) -> Vec<String> {
    value.split_whitespace().map(str::to_owned).collect()
}

fn boolean(name: &str, value: &str) -> Result<bool> {
    match value {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(Error::msg(format!(
            "invalid Boolean value '{value}' for setting '{name}'"
        ))),
    }
}

impl Config {
    pub fn load(globals: &Globals) -> Result<Self> {
        let mut config = Self::default();
        for file in files() {
            config.read_file(&file, false, 0)?;
        }
        if let Some(text) = std::env::var_os("NIX_CONFIG") {
            config.read_text(&text.to_string_lossy(), Path::new("."), 0)?;
        }
        for (name, value) in &globals.options {
            config.set(name, value)?;
        }
        if let Some(accept) = globals.accept_flake_config {
            config.accept_flake_config = accept;
        }
        config.refuse_flake_config = refused(globals);
        if let Some(cores) = globals.cores {
            config.cores = Some(cores);
        }
        if globals.no_warn_dirty {
            config.warn_dirty = false;
        }
        if let Some(system) = &globals.system {
            config.system = Some(system.clone());
        }
        if globals.verbosity >= 1 {
            for name in &config.ignored {
                super::warn(&format!("jdix ignores the setting '{name}'"));
            }
        }
        Ok(config)
    }

    /// The native CLI's configuration: caches and keys from nix.conf, then
    /// `$XDG_CONFIG_HOME/jdix/config.toml`, then the project's `jdix.toml`.
    /// A project file cannot add caches or keys by itself: those need a
    /// `nix-config` grant, so the file comes back for the caller with the
    /// path it was read from.
    pub fn load_native(globals: &Globals) -> Result<(Self, Option<(PathBuf, Native)>)> {
        let nix = Self::load(&Globals::default())?;
        let mut config = Self {
            substituters: nix.substituters,
            trusted_public_keys: nix.trusted_public_keys,
            cores: nix.cores,
            access_tokens: nix.access_tokens,
            ..Self::default()
        };
        let user = xdg_config().map(|dir| dir.join("jdix").join("config.toml"));
        if let Some(file) = user.as_deref().map(Native::read).transpose()?.flatten() {
            config.apply_native(&file, true);
        }
        let mut project = None;
        if let Some(path) = project_file()?
            && let Some(file) = Native::read(&path)?
        {
            config.apply_native(&file, false);
            project = Some((path, file));
        }
        if globals.no_warn_dirty {
            config.warn_dirty = false;
        }
        if let Some(cores) = globals.cores {
            config.cores = Some(cores);
        }
        if let Some(system) = &globals.system {
            config.system = Some(system.clone());
        }
        Ok((config, project))
    }

    fn apply_native(&mut self, file: &Native, caches: bool) {
        if caches {
            if let Some(list) = &file.substituters {
                self.substituters = list.clone();
            }
            self.substituters
                .extend(file.extra_substituters.iter().cloned());
            if let Some(list) = &file.trusted_public_keys {
                self.trusted_public_keys = list.clone();
            }
            self.trusted_public_keys
                .extend(file.extra_trusted_public_keys.iter().cloned());
        }
        if let Some(system) = &file.system {
            self.system = Some(system.clone());
        }
        if let Some(seconds) = file.connect_timeout {
            self.connect_timeout = seconds;
        }
        if let Some(warn) = file.warn_dirty {
            self.warn_dirty = warn;
        }
        if let Some(offline) = file.offline {
            self.offline = offline;
        }
    }

    fn read_file(&mut self, path: &Path, optional: bool, depth: u32) -> Result<()> {
        if depth > 16 {
            return Err(Error::msg("too many nested nix.conf includes"));
        }
        match std::fs::read_to_string(path) {
            Ok(text) => self.read_text(&text, path.parent().unwrap_or(Path::new("/")), depth),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound && optional => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound && depth == 0 => Ok(()),
            Err(err) => Err(Error::msg(format!("reading {}: {err}", path.display()))),
        }
    }

    fn read_text(&mut self, text: &str, base: &Path, depth: u32) -> Result<()> {
        for line in text.lines() {
            let line = line.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            if let Some(rest) = line
                .strip_prefix("include ")
                .map(|r| (r, false))
                .or_else(|| line.strip_prefix("!include ").map(|r| (r, true)))
            {
                let (file, optional) = rest;
                self.read_file(&base.join(file.trim()), optional, depth + 1)?;
                continue;
            }
            let Some((name, value)) = line.split_once('=') else {
                return Err(Error::msg(format!(
                    "syntax error in configuration line '{line}'"
                )));
            };
            self.set(name.trim(), value.trim())?;
        }
        Ok(())
    }

    /// Apply one setting. `extra-` appends instead of replacing.
    pub fn set(&mut self, name: &str, value: &str) -> Result<()> {
        let (extra, base) = match name.strip_prefix("extra-") {
            Some(base) => (true, base),
            None => (false, name),
        };
        let list = |target: &mut Vec<String>| {
            if extra {
                for word in words(value) {
                    if !target.contains(&word) {
                        target.push(word);
                    }
                }
            } else {
                *target = words(value);
            }
        };
        match base {
            "substituters" => list(&mut self.substituters),
            "trusted-public-keys" => list(&mut self.trusted_public_keys),
            "access-tokens" => list(&mut self.access_tokens),
            "require-sigs" => {
                if !boolean(name, value)? {
                    return Err(Error::Unsupported(
                        "'require-sigs = false': every object in jdix's store must be signed or built locally".into(),
                    ));
                }
            }
            "accept-flake-config" => self.accept_flake_config = boolean(name, value)?,
            "warn-dirty" => self.warn_dirty = boolean(name, value)?,
            "system" => self.system = Some(value.to_owned()),
            "bash-prompt" => self.bash_prompt = Some(value.to_owned()),
            "bash-prompt-prefix" => self.bash_prompt_prefix = Some(value.to_owned()),
            "bash-prompt-suffix" => self.bash_prompt_suffix = Some(value.to_owned()),
            "connect-timeout" => {
                self.connect_timeout = value.parse().map_err(|_| {
                    Error::msg(format!("invalid value '{value}' for setting '{name}'"))
                })?
            }
            "cores" => {
                self.cores = Some(value.parse().map_err(|_| {
                    Error::msg(format!("invalid value '{value}' for setting '{name}'"))
                })?)
            }
            "experimental-features" => {}
            _ => {
                self.ignored.insert(name.to_owned());
            }
        }
        Ok(())
    }
}

/// Whether this command line refuses flake settings: its last word on
/// `accept-flake-config`, where the dedicated flags win over `--option`.
fn refused(globals: &Globals) -> bool {
    let option = || {
        globals
            .options
            .iter()
            .rev()
            .find(|(name, _)| name.strip_prefix("extra-").unwrap_or(name) == "accept-flake-config")
            .map(|(_, value)| value == "false")
    };
    match globals.accept_flake_config {
        Some(accept) => !accept,
        None => option().unwrap_or(false),
    }
}

fn files() -> Vec<PathBuf> {
    let env = |name| std::env::var_os(name).filter(|v| !v.is_empty());
    let mut files = vec![
        PathBuf::from(env("NIX_CONF_DIR").unwrap_or_else(|| "/etc/nix".into())).join("nix.conf"),
    ];
    if let Some(list) = env("NIX_USER_CONF_FILES") {
        files.extend(std::env::split_paths(&list));
        return files;
    }
    let dirs = env("XDG_CONFIG_DIRS").unwrap_or_else(|| "/etc/xdg".into());
    let mut system: Vec<PathBuf> = std::env::split_paths(&dirs)
        .map(|d| d.join("nix/nix.conf"))
        .collect();
    // XDG lists the most important directory first; read it last.
    system.reverse();
    files.extend(system);
    let home = env("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| env("HOME").map(|h| PathBuf::from(h).join(".config")));
    if let Some(home) = home {
        files.push(home.join("nix/nix.conf"));
    }
    files
}

/// `config.toml` and `jdix.toml`. Unknown keys are errors, so a typo is
/// not silently ignored.
#[derive(Clone, Debug, Default, serde::Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct Native {
    pub substituters: Option<Vec<String>>,
    #[serde(default)]
    pub extra_substituters: Vec<String>,
    pub trusted_public_keys: Option<Vec<String>>,
    #[serde(default)]
    pub extra_trusted_public_keys: Vec<String>,
    pub offline: Option<bool>,
    pub system: Option<String>,
    pub connect_timeout: Option<u64>,
    pub warn_dirty: Option<bool>,
}

impl Native {
    pub fn read(path: &Path) -> Result<Option<Self>> {
        match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text)
                .map(Some)
                .map_err(|err| Error::msg(format!("{}: {err}", path.display()))),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(Error::msg(format!("reading {}: {err}", path.display()))),
        }
    }

    /// Caches and keys the project asks for, which need a grant.
    pub fn caches(&self) -> (Vec<String>, Vec<String>) {
        let mut substituters = self.substituters.clone().unwrap_or_default();
        substituters.extend(self.extra_substituters.iter().cloned());
        let mut keys = self.trusted_public_keys.clone().unwrap_or_default();
        keys.extend(self.extra_trusted_public_keys.iter().cloned());
        (substituters, keys)
    }
}

fn xdg_config() -> Option<PathBuf> {
    match std::env::var_os("XDG_CONFIG_HOME") {
        Some(dir) if Path::new(&dir).is_absolute() => Some(PathBuf::from(dir)),
        _ => std::env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .map(|home| PathBuf::from(home).join(".config")),
    }
}

/// The nearest `jdix.toml` at or above the current directory.
pub fn project_file() -> Result<Option<PathBuf>> {
    let cwd = std::env::current_dir()?;
    Ok(cwd
        .ancestors()
        .map(|dir| dir.join("jdix.toml"))
        .find(|file| file.is_file()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extra_appends_and_plain_replaces() {
        let mut c = Config::default();
        c.read_text(
            "substituters = https://a\nextra-substituters = https://b https://a # note\nextra-trusted-public-keys = k:1\n",
            Path::new("/"),
            0,
        )
        .unwrap();
        assert_eq!(c.substituters, ["https://a", "https://b"]);
        assert_eq!(c.trusted_public_keys, [DEFAULT_KEY, "k:1"]);
    }

    #[test]
    fn require_sigs_false_is_refused() {
        let mut c = Config::default();
        assert!(matches!(
            c.set("require-sigs", "false"),
            Err(Error::Unsupported(_))
        ));
    }

    #[test]
    fn unknown_settings_are_recorded() {
        let mut c = Config::default();
        c.read_text("max-jobs = 4\nsandbox = true\n", Path::new("/"), 0)
            .unwrap();
        assert!(c.ignored.contains("sandbox"));
    }

    #[test]
    fn the_last_command_line_answer_decides_a_refusal() {
        let options = |values: &[&str]| {
            values
                .iter()
                .map(|v| ("accept-flake-config".to_owned(), v.to_string()))
                .collect()
        };
        let globals = |accept, values: &[&str]| Globals {
            accept_flake_config: accept,
            options: options(values),
            ..Globals::default()
        };
        assert!(!refused(&globals(None, &[])));
        assert!(refused(&globals(None, &["true", "false"])));
        assert!(!refused(&globals(None, &["false", "true"])));
        assert!(refused(&globals(Some(false), &["true"])));
        assert!(!refused(&globals(Some(true), &["false"])));
    }

    #[test]
    fn includes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("other.conf"), "warn-dirty = false\n").unwrap();
        let mut c = Config::default();
        c.read_text("include other.conf\n!include missing.conf\n", dir.path(), 0)
            .unwrap();
        assert!(!c.warn_dirty);
    }

    #[test]
    fn cores_setting_is_parsed_and_not_ignored() {
        let mut c = Config::default();
        c.read_text("cores = 4\n", Path::new("/"), 0).unwrap();
        assert_eq!(c.cores, Some(4));
        assert!(!c.ignored.contains("cores"));
        c.set("cores", "0").unwrap();
        assert_eq!(c.cores, Some(0));
        assert!(c.set("cores", "all").is_err());
    }

    #[test]
    fn access_tokens_setting_is_parsed_and_netrc_file_remains_ignored() {
        let mut c = Config::default();
        c.read_text(
            "access-tokens = github.com=tok1\nextra-access-tokens = gitlab.com=tok2 github.com=tok1\nnetrc-file = /tmp/netrc\n",
            Path::new("/"),
            0,
        )
        .unwrap();
        assert_eq!(c.access_tokens, ["github.com=tok1", "gitlab.com=tok2"]);
        assert!(!c.ignored.contains("access-tokens"));
        assert!(!c.ignored.contains("extra-access-tokens"));
        assert!(c.ignored.contains("netrc-file"));
    }
}
