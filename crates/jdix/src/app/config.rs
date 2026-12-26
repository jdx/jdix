//! Read nix.conf for the settings jdix uses. jdix never writes it.
//!
//! Order, later wins: `$NIX_CONF_DIR/nix.conf` (default /etc/nix), each
//! `$XDG_CONFIG_DIRS/nix/nix.conf` from lowest priority, then
//! `$XDG_CONFIG_HOME/nix/nix.conf`, or `$NIX_USER_CONF_FILES` in place of
//! the last two, then `$NIX_CONFIG`, then `--option` and dedicated flags.
use super::args::{self, Globals};
use super::{Error, Result};
use jdix_nix_build::MaxJobs;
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
    /// `max-jobs` from nix.conf, `--option max-jobs`, or `--max-jobs`.
    pub max_jobs: Option<MaxJobs>,
    /// nix.conf says `max-jobs = 0`, which forbids local builds. Caches
    /// still work, so only a command that has to build something fails. The
    /// flags refuse 0 themselves.
    pub no_local_builds: bool,
    /// `allow-import-from-derivation`: whether evaluation may read the outputs of
    /// derivations, which builds them.
    pub import_from_derivation: bool,
    /// `host[:port]=token` entries from `access-tokens` / `extra-access-tokens`.
    pub access_tokens: Vec<String>,
    /// `offline = true` in jdix's own configuration.
    pub offline: bool,
    /// Private store root override from `JDIX_ROOT` or global `config.toml`.
    pub root: Option<PathBuf>,
    /// Source cache override from `JDIX_CACHE_DIR` or global `config.toml`.
    pub cache_dir: Option<PathBuf>,
    /// Enable opportunistic automatic garbage collection of unrooted prefixes.
    pub auto_gc: bool,
    /// Days to keep unrooted prefixes since last use before routine auto-GC.
    pub gc_grace_days: u64,
    /// Minimum hours between routine auto-GC checks.
    pub gc_interval_hours: u64,
    /// Minimum free bytes on the store filesystem before auto-GC evicts oldest
    /// unrooted prefixes (`0` disables). Mirrors `nix.conf` `min-free`.
    pub min_free: u64,
    /// Target free bytes for a `min-free` collection (`0` frees up to
    /// `min-free`). Mirrors `nix.conf` `max-free`.
    pub max_free: u64,
    /// Supply Mesa to the programs that `run`, `x` and `dev` start.
    pub gpu: bool,
    /// Run nothing of a project outside of the sandbox without a yes to its
    /// exact contents.
    pub strict_trust: bool,
    /// Why nobody can tell whether `strict_trust` is on.
    pub strict_trust_unknown: Option<String>,
    /// The caches and keys that the user allows for every project, without those
    /// that a project was granted. Only for a command of jdix itself, which reads
    /// `JDIX_EXTRA_SUBSTITUTERS` and jdix's config.toml. The Nix-compatible ones
    /// read only nix.conf.
    pub user_caches: Option<(Vec<String>, Vec<String>)>,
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
            user_caches: None,
            bash_prompt: None,
            bash_prompt_prefix: None,
            bash_prompt_suffix: None,
            connect_timeout: 10,
            cores: None,
            max_jobs: None,
            no_local_builds: false,
            import_from_derivation: true,
            access_tokens: Vec::new(),
            offline: false,
            root: None,
            cache_dir: None,
            auto_gc: true,
            gc_grace_days: 7,
            gc_interval_hours: 24,
            min_free: 0,
            max_free: 0,
            gpu: false,
            strict_trust: false,
            strict_trust_unknown: None,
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
            "the setting '{name}' must be true or false"
        ))),
    }
}

/// The value itself is not quoted, since a line in the wrong place can have a
/// password in it.
fn invalid(name: &str) -> Error {
    Error::msg(format!("the setting '{name}' has an invalid value"))
}

/// `err` with the place in a settings file that it is about.
fn at(origin: &Path, line: usize, err: Error) -> Error {
    match err {
        Error::Msg(text) => Error::Msg(format!("{}:{line}: {text}", origin.display())),
        err => err,
    }
}

fn no_setting(origin: &Path, line: usize) -> Error {
    let text = "syntax error: expected 'name = value' or 'include file'";
    at(origin, line, Error::msg(text))
}

/// Parse a Nix byte-size setting (`min-free`, `max-free`), supporting plain
/// integers, binary unit suffixes (`K`/`M`/`G`/`T` and `KiB`/`MiB`/`GiB`/`TiB`),
/// and `-1` (unlimited, `u64::MAX`) when `allow_unlimited` is true.
fn parse_nix_bytes(name: &str, value: &str, allow_unlimited: bool) -> Result<u64> {
    let trimmed = value.trim();
    if allow_unlimited && trimmed == "-1" {
        return Ok(u64::MAX);
    }
    let split = trimmed
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(trimmed.len());
    let (digits, suffix) = trimmed.split_at(split);
    let base: u64 = digits.parse().map_err(|_| invalid(name))?;
    let multiplier: u64 = match suffix.to_ascii_lowercase().as_str() {
        "" => 1,
        "k" | "kib" => 1 << 10,
        "m" | "mib" => 1 << 20,
        "g" | "gib" => 1 << 30,
        "t" | "tib" => 1 << 40,
        _ => {
            return Err(invalid(name));
        }
    };
    base.checked_mul(multiplier).ok_or_else(|| invalid(name))
}

impl Config {
    pub fn load(globals: &Globals) -> Result<Self> {
        let mut config = Self::default();
        for file in files() {
            config.read_file(&file, false, 0)?;
        }
        if let Some(text) = std::env::var_os("NIX_CONFIG") {
            config.read_text(&text.to_string_lossy(), Path::new("NIX_CONFIG"), 0)?;
        }
        match super::settings::load_strict_trust() {
            Ok(strict) => config.strict_trust = strict,
            Err(err) => config.strict_trust_unknown = Some(err.to_string()),
        }
        let gc = super::settings::load_global_gc_overrides();
        if let Some(v) = gc.auto_gc {
            config.auto_gc = v;
        }
        if let Some(v) = gc.gc_grace_days {
            config.gc_grace_days = v;
        }
        if let Some(v) = gc.gc_interval_hours {
            config.gc_interval_hours = v;
        }
        if let Some(v) = gc.min_free {
            config.min_free = v;
        }
        if let Some(v) = gc.max_free {
            config.max_free = v;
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
        if let Some(max_jobs) = globals.max_jobs {
            config.max_jobs = Some(max_jobs);
            config.no_local_builds = false;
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

    fn read_file(&mut self, path: &Path, optional: bool, depth: u32) -> Result<()> {
        if depth > 16 {
            return Err(Error::msg("too many nested nix.conf includes"));
        }
        match std::fs::read_to_string(path) {
            Ok(text) => self.read_text(&text, path, depth),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound && optional => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound && depth == 0 => Ok(()),
            Err(err) => Err(Error::msg(format!("reading {}: {err}", path.display()))),
        }
    }

    fn read_text(&mut self, text: &str, origin: &Path, depth: u32) -> Result<()> {
        let base = origin.parent().unwrap_or(Path::new("/"));
        for (number, line) in text.lines().enumerate() {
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
                return Err(no_setting(origin, number + 1));
            };
            self.set(name.trim(), value.trim())
                .map_err(|err| at(origin, number + 1, err))?;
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
            "connect-timeout" => self.connect_timeout = value.parse().map_err(|_| invalid(name))?,
            "cores" => self.cores = Some(value.parse().map_err(|_| invalid(name))?),
            "max-jobs" => {
                self.max_jobs = args::parse_max_jobs(value).ok_or_else(|| invalid(name))?;
                self.no_local_builds = self.max_jobs.is_none();
            }
            "allow-import-from-derivation" => {
                self.import_from_derivation = boolean(name, value)?;
            }
            "min-free" => self.min_free = parse_nix_bytes(name, value, false)?,
            "max-free" => self.max_free = parse_nix_bytes(name, value, true)?,
            "experimental-features" => {}
            _ => {
                self.ignored.insert(name.to_owned());
            }
        }
        Ok(())
    }
}

/// Caches and keys read from `nix.conf` files and `NIX_CONFIG` for the native
/// CLI, along with provenance for `jdix config explain` and `jdix config files`.
#[derive(Clone, Debug)]
pub struct NixCaches {
    pub substituters: Vec<String>,
    pub substituters_origin: Option<String>,
    pub trusted_public_keys: Vec<String>,
    pub trusted_public_keys_origin: Option<String>,
    pub cores: Option<u32>,
    pub max_jobs: Option<MaxJobs>,
    pub no_local_builds: bool,
    /// `allow-import-from-derivation`: whether evaluation may read the outputs of
    /// derivations, which builds them.
    pub import_from_derivation: bool,
    pub access_tokens: Vec<String>,
    pub min_free: Option<(u64, String)>,
    pub max_free: Option<(u64, String)>,
    pub active_files: Vec<PathBuf>,
}

impl Default for NixCaches {
    fn default() -> Self {
        Self {
            substituters: vec![DEFAULT_SUBSTITUTER.into()],
            substituters_origin: None,
            trusted_public_keys: vec![DEFAULT_KEY.into()],
            trusted_public_keys_origin: None,
            cores: None,
            max_jobs: None,
            no_local_builds: false,
            import_from_derivation: true,
            access_tokens: Vec::new(),
            min_free: None,
            max_free: None,
            active_files: Vec::new(),
        }
    }
}

#[derive(Default)]
struct TrackedNixKeys {
    subs: bool,
    keys: bool,
    min_free: bool,
    max_free: bool,
}

/// Load `substituters`, `trusted-public-keys`, `min-free`, and `max-free` from
/// `nix.conf` and `NIX_CONFIG` while tracking which file or variable set them.
pub fn load_nix_caches() -> Result<NixCaches> {
    let mut config = Config::default();
    let mut out = NixCaches::default();
    for file in files() {
        if file.is_file() {
            out.active_files.push(file.clone());
        }
        let before_subs = config.substituters.clone();
        let before_keys = config.trusted_public_keys.clone();
        let mut tracked = TrackedNixKeys::default();
        read_file_tracked(&mut config, &file, false, 0, &mut tracked)?;
        if tracked.subs || config.substituters != before_subs {
            out.substituters_origin = Some(format!("{}#substituters", file.display()));
        }
        if tracked.keys || config.trusted_public_keys != before_keys {
            out.trusted_public_keys_origin =
                Some(format!("{}#trusted-public-keys", file.display()));
        }
        if tracked.min_free {
            out.min_free = Some((config.min_free, format!("{}#min-free", file.display())));
        }
        if tracked.max_free {
            out.max_free = Some((config.max_free, format!("{}#max-free", file.display())));
        }
    }
    if let Some(text) = std::env::var_os("NIX_CONFIG") {
        let mut tracked = TrackedNixKeys::default();
        read_text_tracked(
            &mut config,
            &text.to_string_lossy(),
            Path::new("NIX_CONFIG"),
            0,
            &mut tracked,
        )?;
        if tracked.subs {
            out.substituters_origin = Some("NIX_CONFIG".to_owned());
        }
        if tracked.keys {
            out.trusted_public_keys_origin = Some("NIX_CONFIG".to_owned());
        }
        if tracked.min_free {
            out.min_free = Some((config.min_free, "NIX_CONFIG".to_owned()));
        }
        if tracked.max_free {
            out.max_free = Some((config.max_free, "NIX_CONFIG".to_owned()));
        }
    }
    out.substituters = config.substituters;
    out.trusted_public_keys = config.trusted_public_keys;
    out.cores = config.cores;
    out.max_jobs = config.max_jobs;
    out.no_local_builds = config.no_local_builds;
    out.import_from_derivation = config.import_from_derivation;
    out.access_tokens = config.access_tokens;
    Ok(out)
}

fn read_file_tracked(
    config: &mut Config,
    path: &Path,
    optional: bool,
    depth: u32,
    tracked: &mut TrackedNixKeys,
) -> Result<()> {
    if depth > 16 {
        return Err(Error::msg("too many nested nix.conf includes"));
    }
    match std::fs::read_to_string(path) {
        Ok(text) => read_text_tracked(config, &text, path, depth, tracked),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound && optional => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound && depth == 0 => Ok(()),
        Err(err) => Err(Error::msg(format!("reading {}: {err}", path.display()))),
    }
}

fn read_text_tracked(
    config: &mut Config,
    text: &str,
    origin: &Path,
    depth: u32,
    tracked: &mut TrackedNixKeys,
) -> Result<()> {
    let base = origin.parent().unwrap_or(Path::new("/"));
    for (number, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if let Some((file, optional)) = line
            .strip_prefix("include ")
            .map(|r| (r, false))
            .or_else(|| line.strip_prefix("!include ").map(|r| (r, true)))
        {
            read_file_tracked(
                config,
                &base.join(file.trim()),
                optional,
                depth + 1,
                tracked,
            )?;
            continue;
        }
        let Some((name, value)) = line.split_once('=') else {
            return Err(no_setting(origin, number + 1));
        };
        let name = name.trim();
        let base_name = name.strip_prefix("extra-").unwrap_or(name);
        match base_name {
            "substituters" => tracked.subs = true,
            "trusted-public-keys" => tracked.keys = true,
            "min-free" => tracked.min_free = true,
            "max-free" => tracked.max_free = true,
            _ => {}
        }
        config
            .set(name, value.trim())
            .map_err(|err| at(origin, number + 1, err))?;
    }
    Ok(())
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
    fn an_error_names_the_line_but_not_its_text() {
        for (line, setting) in [
            ("bad https://user:SECRET@h/x", "syntax error"),
            ("cores = https://user:SECRET@h/x", "'cores'"),
            ("warn-dirty = SECRET", "'warn-dirty'"),
            ("max-jobs = SECRET", "'max-jobs'"),
            ("max-free = 1SECRET", "'max-free'"),
        ] {
            let text = format!("system = x\n\n{line}\n");
            let origin = Path::new("/etc/nix/nix.conf");
            let mut tracked = TrackedNixKeys::default();
            for result in [
                Config::default().read_text(&text, origin, 0),
                read_text_tracked(&mut Config::default(), &text, origin, 0, &mut tracked),
            ] {
                let err = result.unwrap_err().to_string();
                assert!(err.starts_with("/etc/nix/nix.conf:3: "), "{err}");
                assert!(err.contains(setting) && !err.contains("SECRET"), "{err}");
            }
        }
    }

    #[test]
    fn includes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("other.conf"), "warn-dirty = false\n").unwrap();
        let mut c = Config::default();
        c.read_text(
            "include other.conf\n!include missing.conf\n",
            &dir.path().join("nix.conf"),
            0,
        )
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
    fn max_jobs_setting_is_a_number_or_auto() {
        let limit = |jobs| Some(MaxJobs::Limit(std::num::NonZeroU32::new(jobs).unwrap()));
        let mut c = Config::default();
        assert_eq!((c.max_jobs, c.no_local_builds), (None, false));
        c.read_text("max-jobs = 4\n", Path::new("/"), 0).unwrap();
        assert_eq!((c.max_jobs, c.no_local_builds), (limit(4), false));
        assert!(!c.ignored.contains("max-jobs"));
        // 0 forbids local builds, until a later file or a flag allows them.
        c.set("max-jobs", "0").unwrap();
        assert_eq!((c.max_jobs, c.no_local_builds), (None, true));
        c.set("max-jobs", "auto").unwrap();
        assert_eq!(
            (c.max_jobs, c.no_local_builds),
            (Some(MaxJobs::Auto), false)
        );
        assert!(c.set("max-jobs", "many").is_err());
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

    #[test]
    fn min_free_and_max_free_are_parsed_and_not_ignored() {
        let mut c = Config::default();
        c.read_text(
            "min-free = 1073741824\nmax-free = 4294967296\n",
            Path::new("/"),
            0,
        )
        .unwrap();
        assert_eq!(c.min_free, 1_073_741_824);
        assert_eq!(c.max_free, 4_294_967_296);
        assert!(!c.ignored.contains("min-free"));
        assert!(!c.ignored.contains("max-free"));

        c.set("min-free", "512M").unwrap();
        assert_eq!(c.min_free, 512 << 20);
        c.set("min-free", "2G").unwrap();
        assert_eq!(c.min_free, 2 << 30);
        c.set("min-free", "1024KiB").unwrap();
        assert_eq!(c.min_free, 1024 << 10);
        c.set("max-free", "1T").unwrap();
        assert_eq!(c.max_free, 1 << 40);
        c.set("max-free", "-1").unwrap();
        assert_eq!(c.max_free, u64::MAX);

        assert!(c.set("min-free", "-1").is_err());
        assert!(c.set("min-free", "lots").is_err());
        assert!(c.set("max-free", "5Z").is_err());
    }
}
