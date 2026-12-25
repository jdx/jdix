//! Layered settings registry and resolution for the native `jdix` CLI.
//!
//! Settings are declared once on [`Settings`] via `#[derive(usage_rs::Config)]`,
//! which generates the registry, typed reader, and portable `config` spec block
//! attached to the CLI root.
//!
//! Precedence, highest first:
//! 1. Command-line flags (`--offline`, `--system`, `--no-warn-dirty`)
//! 2. `JDIX_*` environment variables
//! 3. Project configuration files, nearest directory first, and within each
//!    directory: `jdix.local.toml` > `jdix.toml` > `.config/jdix.local.toml` >
//!    `.config/jdix.toml`
//! 4. User and system XDG configuration (`$XDG_CONFIG_HOME/jdix/config.toml`,
//!    then `$XDG_CONFIG_DIRS/jdix/config.toml`)
//! 5. `nix.conf` (`substituters`, `extra-substituters`, `trusted-public-keys`,
//!    and `extra-trusted-public-keys` only)
//! 6. Built-in defaults
//!
//! Project files cannot set `scope = "global"` paths (`root`, `cache-dir`), and
//! their cache/key requests never replace operator settings: they are collected
//! per file and appended only when covered by a `nix-config` grant in the
//! shared trust store.

use super::config::{self, Config, DEFAULT_KEY, DEFAULT_SUBSTITUTER};
use super::{Error, Result};
use std::path::{Path, PathBuf};
use usage_config::{
    CliLayer, Entry, EnvLayer, FileLayer, FileScope, Layer, LayerCtx, LayerError, LayerOutput,
    Layers, Origin, PropId, Resolved, SourceKind, Trust, Value, WarningKind, resolve,
};

/// Project configuration filenames within one directory, ordered from lowest
/// to highest precedence.
pub const PROJECT_FILENAMES: [&str; 4] = [
    ".config/jdix.toml",
    ".config/jdix.local.toml",
    "jdix.toml",
    "jdix.local.toml",
];

/// Custom source kind for `nix.conf` settings inherited by the native CLI.
pub const NIX_CONF_SOURCE: SourceKind = SourceKind::new("nix-conf");

/// Every setting the native `jdix` CLI resolves across flags, environment
/// variables, TOML config files, and `nix.conf`.
#[derive(usage_rs::Config, Debug, Clone, PartialEq, Eq)]
#[usage(
    rename_all_keys = "kebab-case",
    file_format = "toml",
    source(kind = "nix-conf", name = "nix.conf", doc_hint = "nix.conf `{key}`"),
    file(path = "jdix/config.toml", xdg = "config"),
    file(
        paths(
            ".config/jdix.toml",
            ".config/jdix.local.toml",
            "jdix.toml",
            "jdix.local.toml"
        ),
        findup
    )
)]
pub struct Settings {
    /// Binary cache URLs consulted in order (`https://` or `file://`).
    ///
    /// Setting this in global configuration or `JDIX_SUBSTITUTERS` replaces
    /// the default cache list; an empty list disables substitution so every
    /// derivation builds locally. In a project file, caches are additive only
    /// and require a `nix-config` trust grant.
    #[usage(
        default("https://cache.nixos.org"),
        env = "JDIX_SUBSTITUTERS",
        parse = "list_by_comma",
        source("nix-conf", "substituters")
    )]
    pub substituters: Vec<String>,

    /// Additional binary cache URLs appended after `substituters`.
    ///
    /// In a project file, caches require a `nix-config` trust grant before
    /// they are added.
    #[usage(
        default(),
        alias("extra_substituters"),
        env = "JDIX_EXTRA_SUBSTITUTERS",
        parse = "list_by_comma",
        merge = "union",
        source("nix-conf", "extra-substituters")
    )]
    pub extra_substituters: Vec<String>,

    /// Ed25519 public keys (`name:base64`) trusted to sign binary cache narinfos.
    ///
    /// Setting this in global configuration or `JDIX_TRUSTED_PUBLIC_KEYS`
    /// replaces the default key list; an empty list trusts no signatures. In a
    /// project file, keys are additive only and require a `nix-config` trust
    /// grant.
    #[usage(
        default("cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY="),
        alias("trusted_public_keys"),
        env = "JDIX_TRUSTED_PUBLIC_KEYS",
        parse = "list_by_comma",
        source("nix-conf", "trusted-public-keys")
    )]
    pub trusted_public_keys: Vec<String>,

    /// Additional Ed25519 public keys (`name:base64`) appended after `trusted-public-keys`.
    ///
    /// In a project file, keys require a `nix-config` trust grant before they
    /// are added.
    #[usage(
        default(),
        alias("extra_trusted_public_keys"),
        env = "JDIX_EXTRA_TRUSTED_PUBLIC_KEYS",
        parse = "list_by_comma",
        merge = "union",
        source("nix-conf", "extra-trusted-public-keys")
    )]
    pub extra_trusted_public_keys: Vec<String>,

    /// Disable network access and fail when an input or store object is not cached locally.
    #[usage(default = false, cli("--offline"), env = "JDIX_OFFLINE")]
    pub offline: bool,

    /// Nix system triple to evaluate for (defaults to the host platform).
    #[usage(cli("--system"), env = "JDIX_SYSTEM")]
    pub system: Option<String>,

    /// Connection timeout in seconds for binary cache and source fetches.
    #[usage(default = 10, alias("connect_timeout"), env = "JDIX_CONNECT_TIMEOUT")]
    pub connect_timeout: u64,

    /// Warn when evaluating a flake from a dirty Git working tree.
    #[usage(
        default = true,
        alias("warn_dirty"),
        cli("--no-warn-dirty"),
        env = "JDIX_WARN_DIRTY"
    )]
    pub warn_dirty: bool,

    /// Root directory for jdix's private store, prefixes, and GC roots.
    ///
    /// Must be an absolute path outside `/nix`, short enough to fit relocated
    /// store aliases within `/nix/store/<hash>-<name>`. Global/operator only.
    #[usage(scope = "global", env = "JDIX_ROOT", default_note = "~/.jdix")]
    pub root: Option<PathBuf>,

    /// Directory for downloaded sources and lock resolutions, deletable at any time.
    ///
    /// Global/operator only.
    #[usage(
        scope = "global",
        alias("cache_dir"),
        env = "JDIX_CACHE_DIR",
        default_note = "$XDG_CACHE_HOME/jdix"
    )]
    pub cache_dir: Option<PathBuf>,

    /// Automatically reclaim unrooted store prefixes and old local builds past the grace period or when free disk space drops below `min-free`.
    ///
    /// Global/operator only.
    #[usage(
        scope = "global",
        default = true,
        alias("auto_gc"),
        env = "JDIX_AUTO_GC"
    )]
    pub auto_gc: bool,

    /// Days to keep unrooted store prefixes and local builds since last use before routine automatic GC removes them.
    ///
    /// Global/operator only.
    #[usage(
        scope = "global",
        default = 7,
        alias("gc_grace_days"),
        env = "JDIX_GC_GRACE_DAYS"
    )]
    pub gc_grace_days: u64,

    /// Minimum hours between routine automatic GC checks.
    ///
    /// Global/operator only.
    #[usage(
        scope = "global",
        default = 24,
        alias("gc_interval_hours"),
        env = "JDIX_GC_INTERVAL_HOURS"
    )]
    pub gc_interval_hours: u64,

    /// Minimum free bytes on the store filesystem before automatic GC evicts oldest unrooted prefixes (`0` disables).
    ///
    /// Global/operator only. Inherited from `nix.conf` `min-free`.
    #[usage(
        scope = "global",
        default = 0,
        alias("min_free"),
        env = "JDIX_MIN_FREE",
        source("nix-conf", "min-free")
    )]
    pub min_free: u64,

    /// Target free bytes when `min-free` triggers automatic GC (`0` frees up to `min-free`).
    ///
    /// Global/operator only. Inherited from `nix.conf` `max-free`.
    #[usage(
        scope = "global",
        default = 0,
        alias("max_free"),
        env = "JDIX_MAX_FREE",
        source("nix-conf", "max-free")
    )]
    pub max_free: u64,

    /// Supply Mesa from the program's nixpkgs to `run`, `x` and `dev`, as `--gpu` does.
    ///
    /// Linux only; ignored elsewhere. Global/operator only.
    #[usage(scope = "global", default = false, env = "JDIX_GPU")]
    pub gpu: bool,

    /// Trust exact contents instead of projects: a hook, variable, script or program that is new or has changed asks again.
    ///
    /// Global/operator only. `JDIX_STRICT_TRUST` can turn it on but not off. It also applies to `jdix nix`.
    #[usage(
        scope = "global",
        default = false,
        alias("strict_trust"),
        env = "JDIX_STRICT_TRUST"
    )]
    pub strict_trust: bool,
}

impl Default for Settings {
    fn default() -> Self {
        let resolved = resolve(Self::SETTINGS_REGISTRY, Layers::new())
            .expect("resolving declared defaults cannot fail");
        Self::read(&resolved).expect("every setting has a declared default or Option")
    }
}

/// Caches and public keys requested by one project configuration file, which
/// require a `nix-config` grant in the shared trust store before taking effect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectCaches {
    /// The project directory where this file was discovered (for `.config/jdix.toml`,
    /// the directory holding `.config/`, not `.config` itself).
    pub dir: PathBuf,
    /// Full path to the configuration file.
    pub file: PathBuf,
    pub substituters: Vec<String>,
    pub trusted_public_keys: Vec<String>,
}

/// One discovered configuration file and its scope.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredFile {
    pub path: PathBuf,
    pub scope: FileScope,
    /// For project files, the directory that owns the file.
    pub project_dir: Option<PathBuf>,
}

/// Everything resolving native settings produced.
pub struct NativeResolution {
    pub config: Config,
    pub resolved: Resolved,
    pub project_caches: Vec<ProjectCaches>,
    pub active_files: Vec<DiscoveredFile>,
}

/// Custom layer carrying settings inherited from `nix.conf` and `NIX_CONFIG`.
pub struct NixConfLayer {
    substituters: Option<(Vec<String>, String)>,
    trusted_public_keys: Option<(Vec<String>, String)>,
    min_free: Option<(u64, String)>,
    max_free: Option<(u64, String)>,
}

impl NixConfLayer {
    pub fn from_nix(nix: &config::NixCaches) -> Self {
        Self {
            substituters: nix
                .substituters_origin
                .as_ref()
                .map(|origin| (nix.substituters.clone(), origin.clone())),
            trusted_public_keys: nix
                .trusted_public_keys_origin
                .as_ref()
                .map(|origin| (nix.trusted_public_keys.clone(), origin.clone())),
            min_free: nix.min_free.clone(),
            max_free: nix.max_free.clone(),
        }
    }
}

impl Layer for NixConfLayer {
    fn source(&self) -> SourceKind {
        NIX_CONF_SOURCE
    }

    fn load(&self, ctx: &LayerCtx) -> std::result::Result<LayerOutput, LayerError> {
        let mut out = LayerOutput::new();
        for (key, slot) in [
            ("substituters", &self.substituters),
            ("trusted-public-keys", &self.trusted_public_keys),
        ] {
            if let Some((items, source)) = slot
                && let Some(found) = ctx.prop(key)
            {
                let value = Value::List(items.iter().cloned().map(Value::String).collect());
                let origin =
                    Origin::new(NIX_CONF_SOURCE, source.clone()).trusted_as(Trust::Operator);
                out.push(Entry::new(found.id, value, origin));
            }
        }
        for (key, slot) in [("min-free", &self.min_free), ("max-free", &self.max_free)] {
            if let Some((bytes, source)) = slot
                && let Some(found) = ctx.prop(key)
            {
                let value = Value::Int(i64::try_from(*bytes).unwrap_or(i64::MAX));
                let origin =
                    Origin::new(NIX_CONF_SOURCE, source.clone()).trusted_as(Trust::Operator);
                out.push(Entry::new(found.id, value, origin));
            }
        }
        Ok(out)
    }
}

/// Environment lookup trait so tests can resolve XDG and settings layers
/// without mutating process environment variables.
pub fn process_env_layer() -> EnvLayer {
    EnvLayer::new(
        std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
            .filter(|(k, v)| !is_blank_optional_var(k, v)),
    )
}

/// Blank values on optional scalar/path settings mean "unset" rather than an
/// empty path or system string. List settings such as `JDIX_SUBSTITUTERS=""`
/// are kept so an exported empty value intentionally clears the default list.
pub fn is_blank_optional_var(name: &str, value: &str) -> bool {
    matches!(
        name,
        "JDIX_ROOT" | "JDIX_CACHE_DIR" | "JDIX_SYSTEM" | "JDIX_STRICT_TRUST"
    ) && value.trim().is_empty()
}

/// System and user `jdix/config.toml` candidates in ascending precedence
/// (lowest priority first, user file last), deduplicated by path so
/// `XDG_CONFIG_DIRS == XDG_CONFIG_HOME` never reads the same file twice.
pub fn xdg_config_files(env_var: impl Fn(&str) -> Option<String>) -> Vec<(PathBuf, FileScope)> {
    let mut candidates: Vec<(PathBuf, FileScope)> = Vec::new();
    let dirs_raw = env_var("XDG_CONFIG_DIRS").filter(|v| !v.is_empty());
    let system_dirs: Vec<PathBuf> = match dirs_raw {
        Some(raw) => std::env::split_paths(&raw)
            .filter(|d| d.is_absolute())
            .collect(),
        None => vec![PathBuf::from("/etc/xdg")],
    };
    for dir in system_dirs.into_iter().rev() {
        candidates.push((dir.join("jdix").join("config.toml"), FileScope::System));
    }

    let user_dir = match env_var("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        Some(dir) if Path::new(&dir).is_absolute() => Some(PathBuf::from(dir)),
        _ => env_var("HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
            .filter(|h| h.is_absolute())
            .map(|h| h.join(".config")),
    };
    if let Some(dir) = user_dir {
        candidates.push((dir.join("jdix").join("config.toml"), FileScope::Global));
    }

    // Deduplicate while keeping the highest-precedence (latest) entry.
    let mut deduped: Vec<(PathBuf, FileScope)> = Vec::with_capacity(candidates.len());
    for (path, scope) in candidates.into_iter().rev() {
        if !deduped.iter().any(|(existing, _)| existing == &path) {
            deduped.push((path, scope));
        }
    }
    deduped.reverse();
    deduped
}

/// Returns true when `dir.join(rel)` would read `$HOME/.config/jdix*.toml` via
/// the `.config/` lookup on `$HOME` itself. `$HOME/.config` is the XDG config
/// directory rather than a project `.config/` subdirectory, so walking up to
/// `$HOME` from another project must not treat `$HOME/.config/jdix.toml` as a
/// project file, while a project rooted inside `$HOME/.config` still loads its
/// own direct `jdix.toml` / `jdix.local.toml`.
pub(crate) fn is_home_dotconfig_entry(dir: &Path, rel: &str, home: Option<&Path>) -> bool {
    if !rel.starts_with(".config/") {
        return false;
    }
    let Some(home) = home else {
        return false;
    };
    if dir == home {
        return true;
    }
    match (std::fs::canonicalize(dir), std::fs::canonicalize(home)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Discover project configuration files from `start_dir` upward, returned in
/// ascending precedence (farthest directory first, and within each directory
/// `.config/jdix.toml` < `.config/jdix.local.toml` < `jdix.toml` < `jdix.local.toml`).
///
/// Optionally stops at `ceiling` (inclusive) when `Some`. Any path matching an
/// XDG global/system config file is excluded, and `$HOME`'s `.config/` lookup is
/// skipped unless `start_dir` itself is inside `$HOME/.config`.
pub fn discover_project_files(
    start_dir: &Path,
    ceiling: Option<&Path>,
    excluded: &[PathBuf],
    home: Option<&Path>,
) -> Vec<(PathBuf, PathBuf)> {
    let mut dirs: Vec<&Path> = start_dir
        .ancestors()
        .take_while(|dir| ceiling.is_none_or(|top| dir.starts_with(top)))
        .collect();
    // Farthest ancestor first so nearer directories override farther ones.
    dirs.reverse();

    let mut files = Vec::new();
    for dir in dirs {
        for rel in PROJECT_FILENAMES {
            if is_home_dotconfig_entry(dir, rel, home) {
                continue;
            }
            let candidate = dir.join(rel);
            if excluded.iter().any(|ex| ex == &candidate) {
                continue;
            }
            if exists_or_broken_link(&candidate) {
                files.push((dir.to_path_buf(), candidate));
            }
        }
    }
    files
}

fn exists_or_broken_link(path: &Path) -> bool {
    path.is_file() || path.symlink_metadata().is_ok()
}

/// Resolve native settings from the process environment, `nix.conf`, XDG
/// config files, project files above the current directory, and `cli_layer`.
pub fn load_native(cli_layer: &CliLayer) -> Result<NativeResolution> {
    let cwd = std::env::current_dir()?;
    let nix = config::load_nix_caches()?;
    let env_layer = process_env_layer();
    let xdg = xdg_config_files(|name| std::env::var_os(name).and_then(|v| v.into_string().ok()));
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from);
    let excluded: Vec<PathBuf> = xdg.iter().map(|(p, _)| p.clone()).collect();
    let mut native = resolve_native_with_excluded(
        &cwd,
        cli_layer,
        &env_layer,
        &xdg,
        &nix,
        &excluded,
        home.as_deref(),
    )?;
    if let Err(err) = config_dirs_are_text() {
        native.config.strict_trust_unknown = Some(err.to_string());
    }
    Ok(native)
}

/// Pure, injectable native resolution entry point used by unit tests.
#[cfg(test)]
pub fn resolve_native(
    cwd: &Path,
    cli_layer: &CliLayer,
    env_layer: &EnvLayer,
    xdg_files: &[(PathBuf, FileScope)],
    nix_caches: &config::NixCaches,
) -> Result<NativeResolution> {
    let excluded: Vec<PathBuf> = xdg_files.iter().map(|(p, _)| p.clone()).collect();
    resolve_native_with_excluded(
        cwd, cli_layer, env_layer, xdg_files, nix_caches, &excluded, None,
    )
}

fn resolve_native_with_excluded(
    cwd: &Path,
    cli_layer: &CliLayer,
    env_layer: &EnvLayer,
    xdg_files: &[(PathBuf, FileScope)],
    nix_caches: &config::NixCaches,
    excluded: &[PathBuf],
    home: Option<&Path>,
) -> Result<NativeResolution> {
    let nix_layer = NixConfLayer::from_nix(nix_caches);
    let project_paths = discover_project_files(cwd, None, excluded, home);

    // Build file layers in descending precedence (highest first) for `Layers`.
    let project_layers: Vec<(PathBuf, PathBuf, FileLayer)> = project_paths
        .iter()
        .rev()
        .map(|(dir, path)| {
            (
                dir.clone(),
                path.clone(),
                FileLayer::at(path.clone(), FileScope::Project),
            )
        })
        .collect();
    let xdg_layers: Vec<(PathBuf, FileScope, FileLayer)> = xdg_files
        .iter()
        .rev()
        .map(|(path, scope)| (path.clone(), *scope, FileLayer::at(path.clone(), *scope)))
        .collect();

    let mut layers = Layers::new().then(cli_layer).then(env_layer);
    for (_, _, layer) in &project_layers {
        layers = layers.then(layer);
    }
    for (_, _, layer) in &xdg_layers {
        layers = layers.then(layer);
    }
    layers = layers.then(&nix_layer);

    let mut resolved = resolve(Settings::SETTINGS_REGISTRY, layers)
        .map_err(|err| Error::msg(without_source(&err.to_string())))?;
    check_warnings(&resolved)?;

    // Compute operator-only caches layer by layer (nix.conf -> system XDG ->
    // user XDG -> JDIX_* env), where setting `substituters` replaces lower
    // layers (including lower `extra-substituters`) and `extra-substituters`
    // in the same or higher layers appends without duplicates.
    let (op_subs, op_subs_origin, op_keys, op_keys_origin) =
        resolve_operator_caches(env_layer, xdg_files, &nix_layer)?;

    // Collect each project file's requested caches (lowest to highest
    // precedence) without applying them yet: `project_caches` applies only
    // those covered by a `nix-config` grant.
    let mut project_caches = Vec::new();
    for (dir, path) in &project_paths {
        let single = FileLayer::at(path.clone(), FileScope::Project);
        let file_res = resolve(Settings::SETTINGS_REGISTRY, Layers::new().then(&single))
            .map_err(|err| Error::msg(without_source(&err.to_string())))?;
        let subs = project_file_list(&file_res, "substituters", "extra-substituters");
        let keys = project_file_list(
            &file_res,
            "trusted-public-keys",
            "extra-trusted-public-keys",
        );
        if !subs.is_empty() || !keys.is_empty() {
            project_caches.push(ProjectCaches {
                dir: dir.clone(),
                file: path.clone(),
                substituters: subs,
                trusted_public_keys: keys,
            });
        }
    }

    sync_cache_resolution(
        &mut resolved,
        "substituters",
        &op_subs,
        op_subs_origin.as_deref(),
    );
    sync_cache_resolution(
        &mut resolved,
        "trusted-public-keys",
        &op_keys,
        op_keys_origin.as_deref(),
    );

    // Strip any ungranted project contributions from `extra-substituters` and
    // `extra-trusted-public-keys` so `jdix config get` never displays ungranted
    // project caches as active.
    let mut op_layers = Layers::new().then(env_layer);
    for (_, _, layer) in &xdg_layers {
        op_layers = op_layers.then(layer);
    }
    op_layers = op_layers.then(&nix_layer);
    let op_resolved = resolve(Settings::SETTINGS_REGISTRY, op_layers)
        .map_err(|err| Error::msg(without_source(&err.to_string())))?;
    for extra_key in ["extra-substituters", "extra-trusted-public-keys"] {
        let op_list = read_string_list(&op_resolved, extra_key).unwrap_or_default();
        let op_note = op_resolved
            .origin_key(extra_key)
            .map(|o| o.describe().to_owned());
        sync_cache_resolution(&mut resolved, extra_key, &op_list, op_note.as_deref());
    }

    let settings = Settings::read(&resolved).map_err(|err| unread(&err))?;
    // The environment, which a project can reach, never turns it off.
    let (strict_trust, strict_trust_unknown) = match strict_trust_in(xdg_files) {
        Ok(strict) => (strict || settings.strict_trust, None),
        Err(err) => (settings.strict_trust, Some(err.to_string())),
    };
    if strict_trust
        && !settings.strict_trust
        && let Some(found) = Settings::SETTINGS_REGISTRY.lookup("strict-trust")
    {
        let why = "config.toml, which JDIX_STRICT_TRUST can't overrule";
        resolved.coerced(found.id, Value::Bool(true), why);
    }

    let mut active_files = Vec::new();
    for path in &nix_caches.active_files {
        active_files.push(DiscoveredFile {
            path: path.clone(),
            scope: FileScope::System,
            project_dir: None,
        });
    }
    for (path, scope) in xdg_files {
        if path.is_file() {
            active_files.push(DiscoveredFile {
                path: path.clone(),
                scope: *scope,
                project_dir: None,
            });
        }
    }
    for (dir, path) in &project_paths {
        if path.is_file() {
            active_files.push(DiscoveredFile {
                path: path.clone(),
                scope: FileScope::Project,
                project_dir: Some(dir.clone()),
            });
        }
    }

    let mut config = Config {
        substituters: op_subs,
        trusted_public_keys: op_keys,
        warn_dirty: settings.warn_dirty,
        system: settings.system,
        connect_timeout: settings.connect_timeout,
        cores: nix_caches.cores,
        max_jobs: nix_caches.max_jobs,
        no_local_builds: nix_caches.no_local_builds,
        import_from_derivation: nix_caches.import_from_derivation,
        access_tokens: nix_caches.access_tokens.clone(),
        offline: settings.offline,
        root: settings.root,
        cache_dir: settings.cache_dir,
        auto_gc: settings.auto_gc,
        gc_grace_days: settings.gc_grace_days,
        gc_interval_hours: settings.gc_interval_hours,
        min_free: settings.min_free,
        max_free: settings.max_free,
        gpu: settings.gpu,
        strict_trust,
        strict_trust_unknown,
        ..Config::default()
    };
    config.user_caches = Some((
        config.substituters.clone(),
        config.trusted_public_keys.clone(),
    ));

    Ok(NativeResolution {
        config,
        resolved,
        project_caches,
        active_files,
    })
}

/// Read the substituters and trusted public keys requested by a single project
/// TOML file, validating its schema through [`Settings::SETTINGS_REGISTRY`].
pub fn read_project_caches(path: &Path) -> Result<(Vec<String>, Vec<String>)> {
    let single = FileLayer::at(path.to_path_buf(), FileScope::Project);
    let resolved = resolve(Settings::SETTINGS_REGISTRY, Layers::new().then(&single))
        .map_err(|err| Error::msg(without_source(&err.to_string())))?;
    check_warnings(&resolved)?;
    let subs = project_file_list(&resolved, "substituters", "extra-substituters");
    let keys = project_file_list(
        &resolved,
        "trusted-public-keys",
        "extra-trusted-public-keys",
    );
    Ok((subs, keys))
}

/// Explicitly configured global automatic-GC overrides from XDG
/// `jdix/config.toml` and `JDIX_*` environment variables, used by the `nix`
/// shim so opt-outs and thresholds apply consistently across both CLIs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GlobalGcOverrides {
    pub auto_gc: Option<bool>,
    pub gc_grace_days: Option<u64>,
    pub gc_interval_hours: Option<u64>,
    pub min_free: Option<u64>,
    pub max_free: Option<u64>,
}

/// `strict-trust` for the `nix` shim, which reads nothing else that is about
/// trust from jdix's configuration.
pub fn load_strict_trust() -> Result<bool> {
    config_dirs_are_text()?;
    let files = xdg_config_files(|name| std::env::var(name).ok());
    let value = std::env::var_os("JDIX_STRICT_TRUST").unwrap_or_default();
    Ok(strict_trust_in(&files)? || strict_trust_by(&value.to_string_lossy()))
}

/// Whether this value of `JDIX_STRICT_TRUST` turns it on. An odd one does.
fn strict_trust_by(value: &str) -> bool {
    !matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "" | "0" | "false" | "no" | "off"
    )
}

/// `strict-trust` in these files, where the last one that has it wins. One
/// that can't be read, or is wrong and names the setting, is an error: it could
/// turn it on.
fn strict_trust_in(files: &[(PathBuf, FileScope)]) -> Result<bool> {
    let mut strict = false;
    for (path, scope) in files {
        let unknown = |why: &str| {
            Error::msg(format!(
                "{}: {why}, so jdix can't tell whether strict-trust is on",
                path.display()
            ))
        };
        let text = match std::fs::read(path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound && !dangles(path) => continue,
            Err(err) => return Err(unknown(&err.to_string())),
        };
        let layer = FileLayer::at(path.clone(), *scope);
        let read = resolve(Settings::SETTINGS_REGISTRY, Layers::new().then(&layer))
            .ok()
            .filter(|resolved| !resolved.warnings.iter().any(|w| is_error(&w.kind)));
        match read {
            Some(resolved) if is_explicit(&resolved, "strict-trust") => {
                strict = resolved.get_key("strict-trust") == Some(&Value::Bool(true));
            }
            Some(_) => {}
            None if names_strict_trust(&String::from_utf8_lossy(&text)) => {
                return Err(unknown("it names strict-trust and has an error"));
            }
            None => {}
        }
    }
    Ok(strict)
}

/// Whether a link on the way to `path` leads to nothing.
fn dangles(path: &Path) -> bool {
    path.ancestors()
        .any(|part| part.is_symlink() && !part.exists())
}

/// Whether a file with an error has the setting's name outside of a comment.
fn names_strict_trust(text: &str) -> bool {
    text.split(['\n', '\r'])
        .filter_map(|line| line.split('#').next())
        .map(unescaped)
        .any(|line| line.contains("strict-trust") || line.contains("strict_trust"))
}

/// `text` with the characters that TOML strings and quoted keys can give by
/// their number.
fn unescaped(text: &str) -> String {
    let mut parts = text.split('\\');
    let mut out = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let digits = match part.chars().next() {
            Some('x') => 2,
            Some('u') => 4,
            Some('U') => 8,
            _ => 0,
        };
        let c = part
            .get(1..=digits)
            .and_then(|hex| u32::from_str_radix(hex, 16).ok())
            .and_then(char::from_u32);
        match c {
            Some(c) => {
                out.push(c);
                out += &part[digits + 1..];
            }
            None => out += part,
        }
    }
    out
}

/// Fail if a variable that says where `config.toml` is can't be read.
fn config_dirs_are_text() -> Result<()> {
    let absolute =
        |name: &str| std::env::var_os(name).is_some_and(|dir| Path::new(&dir).is_absolute());
    let home = (!absolute("XDG_CONFIG_HOME")).then_some("HOME");
    for name in ["XDG_CONFIG_DIRS", "XDG_CONFIG_HOME"]
        .into_iter()
        .chain(home)
    {
        if std::env::var_os(name).is_some_and(|value| value.to_str().is_none()) {
            return Err(Error::msg(format!(
                "{name} is not UTF-8, so jdix can't tell whether strict-trust is on"
            )));
        }
    }
    Ok(())
}

pub fn load_global_gc_overrides() -> GlobalGcOverrides {
    let env_layer = process_env_layer();
    let xdg_files = xdg_config_files(|name| std::env::var(name).ok());
    load_global_gc_overrides_with(&env_layer, &xdg_files)
}

fn extract_explicit_gc(resolved: &Resolved) -> Option<GlobalGcOverrides> {
    let settings = Settings::read(resolved).ok()?;
    let is_explicit = |key: &str| {
        resolved
            .origin_key(key)
            .is_some_and(|origin| origin.kind != SourceKind::DEFAULTS)
    };
    Some(GlobalGcOverrides {
        auto_gc: is_explicit("auto-gc").then_some(settings.auto_gc),
        gc_grace_days: is_explicit("gc-grace-days").then_some(settings.gc_grace_days),
        gc_interval_hours: is_explicit("gc-interval-hours").then_some(settings.gc_interval_hours),
        min_free: is_explicit("min-free").then_some(settings.min_free),
        max_free: is_explicit("max-free").then_some(settings.max_free),
    })
}

pub(crate) fn load_global_gc_overrides_with(
    env_layer: &EnvLayer,
    xdg_files: &[(PathBuf, FileScope)],
) -> GlobalGcOverrides {
    // Resolve XDG config files and JDIX_* env vars independently so a
    // malformed or unreadable config.toml never discards an explicit env
    // override such as `JDIX_AUTO_GC=false`.
    let mut out = GlobalGcOverrides::default();
    for (path, scope) in xdg_files {
        let layer = FileLayer::at(path.clone(), *scope);
        if let Ok(resolved) = resolve(Settings::SETTINGS_REGISTRY, Layers::new().then(&layer))
            && let Some(file_gc) = extract_explicit_gc(&resolved)
        {
            if file_gc.auto_gc.is_some() {
                out.auto_gc = file_gc.auto_gc;
            }
            if file_gc.gc_grace_days.is_some() {
                out.gc_grace_days = file_gc.gc_grace_days;
            }
            if file_gc.gc_interval_hours.is_some() {
                out.gc_interval_hours = file_gc.gc_interval_hours;
            }
            if file_gc.min_free.is_some() {
                out.min_free = file_gc.min_free;
            }
            if file_gc.max_free.is_some() {
                out.max_free = file_gc.max_free;
            }
        }
    }
    if let Ok(resolved) = resolve(Settings::SETTINGS_REGISTRY, Layers::new().then(env_layer))
        && let Some(env_gc) = extract_explicit_gc(&resolved)
    {
        if env_gc.auto_gc.is_some() {
            out.auto_gc = env_gc.auto_gc;
        }
        if env_gc.gc_grace_days.is_some() {
            out.gc_grace_days = env_gc.gc_grace_days;
        }
        if env_gc.gc_interval_hours.is_some() {
            out.gc_interval_hours = env_gc.gc_interval_hours;
        }
        if env_gc.min_free.is_some() {
            out.min_free = env_gc.min_free;
        }
        if env_gc.max_free.is_some() {
            out.max_free = env_gc.max_free;
        }
    }
    out
}

/// Record granted project caches onto `resolved` so `jdix config` / `explain`
/// reflect the exact active substituters and trusted public keys.
pub fn record_granted_caches(
    resolved: &mut Resolved,
    substituters: &[String],
    trusted_public_keys: &[String],
    granted_files: &[PathBuf],
) {
    if granted_files.is_empty() {
        return;
    }
    let files = granted_files
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let reason = format!("nix-config grant for {files}");
    for (key, items) in [
        ("substituters", substituters),
        ("trusted-public-keys", trusted_public_keys),
    ] {
        if let Some(found) = Settings::SETTINGS_REGISTRY.lookup(key) {
            let val = Value::List(items.iter().cloned().map(Value::String).collect());
            if resolved.get(found.id) != Some(&val) {
                resolved.coerced(found.id, val, reason.clone());
            }
        }
    }
}

/// An error of the TOML parser, or one that quotes it, without the line of the
/// file that it shows. Its number stays.
pub fn without_source(error: &str) -> String {
    let shown = |line: &&str| {
        let text = line
            .trim_start()
            .trim_start_matches(|c: char| c.is_ascii_digit());
        !text.trim_start().starts_with('|')
    };
    error.lines().filter(shown).collect::<Vec<_>>().join("\n")
}

/// The settings that can't be read, without their values.
fn unread(errors: &usage_config::ReadErrors) -> Error {
    let text = |error: &usage_config::ReadError| {
        let mut text = match &error.kind {
            usage_config::ReadErrorKind::Type(err) => {
                format!(
                    "{} has an invalid value: expected {}",
                    error.key, err.expected
                )
            }
            _ => format!("{} has no value and no default", error.key),
        };
        if let Some(origin) = &error.origin {
            text += &format!(" (set by {})", origin.describe());
        }
        text
    };
    let all: Vec<_> = errors.0.iter().map(text).collect();
    Error::msg(all.join("\n"))
}

/// The message of `warning` without the value, which it quotes at the end.
fn without_value(warning: &usage_config::Warning) -> &str {
    let message = &warning.message;
    match warning.kind {
        WarningKind::WrongType | WarningKind::NotAllowed => message
            .split_once(" but has `")
            .map_or(message.as_str(), |(text, _)| text),
        _ => message,
    }
}

/// Whether jdix refuses a file with this.
fn is_error(kind: &WarningKind) -> bool {
    matches!(
        kind,
        WarningKind::UnknownSetting
            | WarningKind::WrongType
            | WarningKind::NotAllowed
            | WarningKind::OutOfScope
    )
}

fn check_warnings(resolved: &Resolved) -> Result<()> {
    for warning in &resolved.warnings {
        match warning.kind {
            kind if is_error(&kind) => {
                let msg = match &warning.origin {
                    Some(origin) => format!("{}: {}", origin.describe(), without_value(warning)),
                    None => without_value(warning).to_owned(),
                };
                return Err(Error::msg(jdix_flake::http::redact_text(&msg)));
            }
            _ => {
                let msg = match &warning.origin {
                    Some(origin) => format!("{} ({})", warning.message, origin.describe()),
                    None => warning.message.clone(),
                };
                super::warn(&msg);
            }
        }
    }
    Ok(())
}

type OperatorCaches = (Vec<String>, Option<String>, Vec<String>, Option<String>);

fn resolve_operator_caches(
    env_layer: &EnvLayer,
    xdg_files: &[(PathBuf, FileScope)],
    nix_layer: &NixConfLayer,
) -> Result<OperatorCaches> {
    let mut subs = vec![DEFAULT_SUBSTITUTER.to_owned()];
    let mut subs_origin: Option<String> = None;
    let mut keys = vec![DEFAULT_KEY.to_owned()];
    let mut keys_origin: Option<String> = None;

    let mut apply_one = |layer: &dyn Layer| -> Result<()> {
        let one = resolve(Settings::SETTINGS_REGISTRY, Layers::new().then(layer))
            .map_err(|err| Error::msg(without_source(&err.to_string())))?;
        apply_cache_pair(
            &one,
            "substituters",
            "extra-substituters",
            &mut subs,
            &mut subs_origin,
        );
        apply_cache_pair(
            &one,
            "trusted-public-keys",
            "extra-trusted-public-keys",
            &mut keys,
            &mut keys_origin,
        );
        Ok(())
    };

    apply_one(nix_layer)?;
    for (path, scope) in xdg_files {
        let file = FileLayer::at(path.clone(), *scope);
        apply_one(&file)?;
    }
    apply_one(env_layer)?;

    Ok((subs, subs_origin, keys, keys_origin))
}

fn apply_cache_pair(
    one: &Resolved,
    base_key: &str,
    extra_key: &str,
    target: &mut Vec<String>,
    note: &mut Option<String>,
) {
    let mut touched = Vec::new();
    if is_explicit(one, base_key)
        && let Some(items) = read_string_list(one, base_key)
    {
        *target = items;
        if let Some(origin) = one.origin_key(base_key) {
            touched.push(origin.describe().to_owned());
        }
    }
    if is_explicit(one, extra_key)
        && let Some(extras) = read_string_list(one, extra_key)
    {
        for item in extras {
            if !target.contains(&item) {
                target.push(item);
            }
        }
        if let Some(origin) = one.origin_key(extra_key) {
            touched.push(origin.describe().to_owned());
        }
    }
    if !touched.is_empty() {
        // When `base_key` replaced the list in this layer, drop lower notes;
        // when only `extra_key` appended, include the previous contributor.
        if is_explicit(one, base_key) {
            *note = Some(touched.join(" + "));
        } else {
            let joined = match note.take() {
                Some(prev) => format!("{prev} + {}", touched.join(" + ")),
                None => touched.join(" + "),
            };
            *note = Some(joined);
        }
    }
}

fn project_file_list(one: &Resolved, base_key: &str, extra_key: &str) -> Vec<String> {
    let mut out = Vec::new();
    if is_explicit(one, base_key)
        && let Some(items) = read_string_list(one, base_key)
    {
        out.extend(items);
    }
    if is_explicit(one, extra_key)
        && let Some(items) = read_string_list(one, extra_key)
    {
        for item in items {
            if !out.contains(&item) {
                out.push(item);
            }
        }
    }
    out
}

fn is_explicit(resolved: &Resolved, key: &str) -> bool {
    resolved
        .origin_key(key)
        .is_some_and(|origin| origin.kind != SourceKind::DEFAULTS)
}

fn read_string_list(resolved: &Resolved, key: &str) -> Option<Vec<String>> {
    let Value::List(items) = resolved.get_key(key)? else {
        return None;
    };
    Some(
        items
            .iter()
            .map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.display(),
            })
            .collect(),
    )
}

fn sync_cache_resolution(
    resolved: &mut Resolved,
    key: &str,
    effective: &[String],
    origin_note: Option<&str>,
) {
    let Some(found) = Settings::SETTINGS_REGISTRY.lookup(key) else {
        return;
    };
    let id: PropId = found.id;
    let effective_val = Value::List(effective.iter().cloned().map(Value::String).collect());
    let current_is_project = resolved
        .origin(id)
        .is_some_and(|o| o.trust == Trust::Project);
    if resolved.get(id) != Some(&effective_val) || current_is_project {
        let why = origin_note.unwrap_or("the default");
        resolved.coerced(id, effective_val, why);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::native::Native;
    use std::collections::HashMap;
    use usage_config::Ty;

    fn no_cli() -> CliLayer {
        CliLayer::new(std::iter::empty::<(String, String)>())
    }

    fn env_of(pairs: &[(&str, &str)]) -> EnvLayer {
        EnvLayer::new(
            pairs
                .iter()
                .filter(|(k, v)| !is_blank_optional_var(k, v))
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned())),
        )
    }

    #[test]
    fn cli_bindings_do_not_drift_from_settings_registry() {
        assert_eq!(
            Settings::SETTINGS_REGISTRY.drift(Native::SETTINGS_BINDINGS),
            Vec::<String>::new()
        );
    }

    #[test]
    fn emitted_kdl_spec_documents_sources_and_files_in_precedence_order() {
        let kdl = Native::to_kdl();
        assert!(kdl.contains("source \"nix-conf\""), "{kdl}");
        let files = [
            "file \"$XDG_CONFIG_DIRS/jdix/config.toml\" scope=\"system\" format=\"toml\"",
            "file \"$XDG_CONFIG_HOME/jdix/config.toml\" scope=\"global\" format=\"toml\"",
            "file \".config/jdix.toml\" findup=#true format=\"toml\"",
            "file \".config/jdix.local.toml\" findup=#true format=\"toml\"",
            "file \"jdix.toml\" findup=#true format=\"toml\"",
            "file \"jdix.local.toml\" findup=#true format=\"toml\"",
        ];
        let positions: Vec<usize> = files
            .iter()
            .map(|f| {
                kdl.find(f)
                    .unwrap_or_else(|| panic!("missing `{f}` in:\n{kdl}"))
            })
            .collect();
        assert!(
            positions.windows(2).all(|w| w[0] < w[1]),
            "files must appear from lowest to highest precedence:\n{kdl}"
        );
    }

    #[test]
    fn every_declared_env_var_moves_its_setting() {
        for meta in Settings::SETTINGS_PROPS {
            for var in meta.envs {
                let sentinels: &[&str] = match meta.ty.inner() {
                    Ty::Bool => &["false", "true"],
                    Ty::Uint | Ty::Int => &["42"],
                    Ty::Path => &["/tmp/jdix-sentinel"],
                    _ => &["sentinel-value"],
                };
                let moved = sentinels.iter().any(|val| {
                    let layer = env_of(&[(var, val)]);
                    let resolved =
                        resolve(Settings::SETTINGS_REGISTRY, Layers::new().then(&layer)).unwrap();
                    Settings::read(&resolved).unwrap() != Settings::default()
                });
                assert!(
                    moved,
                    "setting `{}` declares {var} but setting it did not change Settings::default()",
                    meta.key
                );
            }
        }
    }

    #[test]
    fn every_canonical_key_and_snake_case_alias_reads_from_toml() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        for meta in Settings::SETTINGS_PROPS {
            let literals: &[&str] = match meta.ty.inner() {
                Ty::Bool => &["false", "true"],
                Ty::Uint | Ty::Int => &["99"],
                Ty::List(_) => &["[\"https://mirror.example\"]"],
                Ty::Path => &["\"/tmp/jdix-sentinel\""],
                _ => &["\"aarch64-linux\""],
            };
            for key in std::iter::once(meta.key).chain(meta.aliases.iter().copied()) {
                let moved = literals.iter().any(|lit| {
                    std::fs::write(&file, format!("{key} = {lit}\n")).unwrap();
                    let layer = FileLayer::at(&file, FileScope::Global);
                    let resolved =
                        resolve(Settings::SETTINGS_REGISTRY, Layers::new().then(&layer)).unwrap();
                    assert!(
                        resolved.warnings.is_empty(),
                        "unexpected warnings for `{key}`: {:?}",
                        resolved.warnings
                    );
                    Settings::read(&resolved).unwrap() != Settings::default()
                });
                assert!(moved, "TOML key `{key}` did not change Settings::default()");
            }
        }
    }

    #[test]
    fn xdg_deduplicates_when_config_dirs_matches_config_home() {
        let vars = HashMap::from([
            ("XDG_CONFIG_HOME", "/tmp/cfg"),
            ("XDG_CONFIG_DIRS", "/tmp/cfg:/etc/xdg"),
            ("HOME", "/tmp/home"),
        ]);
        let files = xdg_config_files(|k| vars.get(k).map(|v| (*v).to_owned()));
        assert_eq!(
            files,
            vec![
                (
                    PathBuf::from("/etc/xdg/jdix/config.toml"),
                    FileScope::System
                ),
                (
                    PathBuf::from("/tmp/cfg/jdix/config.toml"),
                    FileScope::Global
                ),
            ]
        );
    }

    #[test]
    fn multi_file_precedence_and_explicit_default_override() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        let sub = root.join("sub");
        std::fs::create_dir_all(root.join(".config")).unwrap();
        std::fs::create_dir_all(&sub).unwrap();

        let global = dir.path().join("global-config.toml");
        std::fs::write(&global, "connect-timeout = 20\nwarn-dirty = false\n").unwrap();
        std::fs::write(
            root.join(".config/jdix.toml"),
            "connect-timeout = 30\nsystem = \"x86_64-linux\"\n",
        )
        .unwrap();
        std::fs::write(
            root.join(".config/jdix.local.toml"),
            "connect-timeout = 40\n",
        )
        .unwrap();
        std::fs::write(root.join("jdix.toml"), "connect-timeout = 50\n").unwrap();
        // Explicitly setting warn-dirty = true (equal to the schema default)
        // in jdix.local.toml must still override warn-dirty = false from global.
        std::fs::write(
            root.join("jdix.local.toml"),
            "connect-timeout = 60\nwarn-dirty = true\n",
        )
        .unwrap();

        let xdg = vec![(global, FileScope::Global)];
        let nix = config::NixCaches::default();
        let res = resolve_native(&root, &no_cli(), &env_of(&[]), &xdg, &nix).unwrap();
        assert_eq!(res.config.connect_timeout, 60);
        assert!(res.config.warn_dirty);
        assert_eq!(res.config.system.as_deref(), Some("x86_64-linux"));
        assert!(
            res.resolved
                .origin_key("warn-dirty")
                .unwrap()
                .describe()
                .contains("jdix.local.toml"),
        );

        // A file in a nearer subdirectory outranks parent jdix.local.toml.
        std::fs::write(
            sub.join(".config").with_file_name("jdix.toml"),
            "connect-timeout = 70\n",
        )
        .unwrap();
        let res_sub = resolve_native(&sub, &no_cli(), &env_of(&[]), &xdg, &nix).unwrap();
        assert_eq!(res_sub.config.connect_timeout, 70);
    }

    #[test]
    fn strict_trust_is_the_users_alone() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let (system, user) = (dir.path().join("system.toml"), dir.path().join("user.toml"));
        let files = vec![
            (system.clone(), FileScope::System),
            (user.clone(), FileScope::Global),
        ];
        let strict = |env: &[(&str, &str)]| {
            let nix = config::NixCaches::default();
            let found = resolve_native(&repo, &no_cli(), &env_of(env), &files, &nix)?;
            let shown = found.resolved.get_key("strict-trust") == Some(&Value::Bool(true));
            assert_eq!(shown, found.config.strict_trust);
            Ok::<_, Error>(shown)
        };
        let on: &[(&str, &str)] = &[("JDIX_STRICT_TRUST", "1")];
        let off: &[(&str, &str)] = &[("JDIX_STRICT_TRUST", "0")];
        assert!(!strict(&[]).unwrap() && !strict(off).unwrap() && strict(on).unwrap());

        std::fs::write(&user, "strict-trust = true\n").unwrap();
        assert!(strict(&[]).unwrap() && strict(off).unwrap());
        std::fs::write(&user, "strict_trust = false\n").unwrap();
        std::fs::write(&system, "strict-trust = true\n").unwrap();
        assert!(!strict(&[]).unwrap() && strict(on).unwrap());
        assert!(!strict_trust_in(&files).unwrap());
        std::fs::remove_file(&user).unwrap();
        assert!(strict(off).unwrap() && strict_trust_in(&files).unwrap());
        std::fs::remove_file(&system).unwrap();

        // A project can't say anything about it, not even "on".
        for value in ["false", "true"] {
            for file in PROJECT_FILENAMES {
                let file = repo.join(file);
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                std::fs::write(&file, format!("strict-trust = {value}\n")).unwrap();
                let err = strict(on).unwrap_err().to_string();
                assert!(err.contains("strict-trust"), "{err}");
                std::fs::remove_file(&file).unwrap();
            }
        }

        // Only a comment names it, or nobody can tell what it says (None).
        for (text, expected) in [
            ("warn-dirty = true # not strict-trust = true\n", Some(false)),
            ("strict-trust = false # strict-trust = true\n", Some(false)),
            (
                "strict-trust = true # not strict-trust = false\n",
                Some(true),
            ),
            ("[broken\n# strict-trust = true\n", Some(false)),
            ("[broken # strict-trust = true\n", Some(false)),
            ("offline = 3\n", Some(false)),
            ("strict-trust = \"yes\"\n", Some(true)),
            ("strict-trust = [3]\n", None),
            ("strict-trust = true\noffline = 3\n", None),
            ("strict-trust = false\n[broken\n", None),
            ("[broken\nstrict_trust = true # on\n", None),
            ("# a comment\rstrict-trust = true\r", None),
            ("[broken\n\"strict\\u002dtrust\" = true\n", None),
            ("\"strict\\u002dtrust\" = true\noffline = 3\n", None),
            ("[broken\n\"strict\\U0000002Dtrust\" = true\n", None),
            ("[broken\n\"\\x73trict-trust\" = true\n", None),
            ("\"strict\\u002dtrust\" = true\n", Some(true)),
            ("[broken\n\"\\u00\" = \"\\ü\"\n", Some(false)),
        ] {
            std::fs::write(&user, text).unwrap();
            assert_eq!(strict_trust_in(&files).ok(), expected, "{text}");
        }
        std::fs::remove_file(&user).unwrap();
        #[cfg(unix)]
        {
            // What is there but can't be read could say anything.
            std::fs::create_dir(&user).unwrap();
            assert!(strict_trust_in(&files).is_err());
            std::fs::remove_dir(&user).unwrap();
            std::os::unix::fs::symlink(dir.path().join("gone"), &user).unwrap();
            assert!(strict_trust_in(&files).is_err());
            let below = vec![(user.join("config.toml"), FileScope::Global)];
            assert!(strict_trust_in(&below).is_err());
            for files in [&files, &below] {
                let nix = config::NixCaches::default();
                match resolve_native(&repo, &no_cli(), &env_of(off), files, &nix) {
                    Ok(found) => assert!(found.config.strict_trust_unknown.is_some()),
                    Err(err) => assert!(err.to_string().contains("user.toml"), "{err}"),
                }
            }
        }
        for (value, expected) in [
            ("", false),
            ("0", false),
            ("False", false),
            ("1", true),
            ("x", true),
        ] {
            assert_eq!(strict_trust_by(value), expected, "{value}");
        }
    }

    #[test]
    fn global_only_settings_fail_closed_in_project_files() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("jdix.toml"), "root = \"/tmp/hijack\"\n").unwrap();

        let err = resolve_native(
            &repo,
            &no_cli(),
            &env_of(&[]),
            &[],
            &config::NixCaches::default(),
        )
        .err()
        .expect("project root setting must fail closed");
        assert!(err.to_string().contains("root"), "{err}");
    }

    #[test]
    fn operator_caches_compose_and_project_caches_stay_quarantined() {
        let dir = tempfile::tempdir().unwrap();
        let sys_cfg = dir.path().join("sys.toml");
        let user_cfg = dir.path().join("user.toml");
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();

        let nix = config::NixCaches {
            substituters: vec!["https://nix.example".into()],
            substituters_origin: Some("/etc/nix/nix.conf#substituters".into()),
            ..config::NixCaches::default()
        };
        std::fs::write(&sys_cfg, "extra-substituters = [\"https://sys.example\"]\n").unwrap();
        // User config replaces substituters (dropping nix + sys) and adds user-extra.
        std::fs::write(
            &user_cfg,
            "substituters = [\"https://user.example\"]\nextra_substituters = [\"https://user-extra.example\"]\n",
        )
        .unwrap();
        // Project file asks to replace substituters, which must stay quarantined in project_caches.
        std::fs::write(
            repo.join("jdix.toml"),
            "substituters = [\"https://untrusted-project.example\"]\n",
        )
        .unwrap();

        let xdg = vec![(sys_cfg, FileScope::System), (user_cfg, FileScope::Global)];
        let env = env_of(&[("JDIX_EXTRA_SUBSTITUTERS", "https://env-extra.example")]);
        let res = resolve_native(&repo, &no_cli(), &env, &xdg, &nix).unwrap();

        assert_eq!(
            res.config.substituters,
            vec![
                "https://user.example",
                "https://user-extra.example",
                "https://env-extra.example",
            ]
        );
        assert_eq!(res.project_caches.len(), 1);
        assert_eq!(
            res.project_caches[0].substituters,
            vec!["https://untrusted-project.example"]
        );
    }

    #[test]
    fn home_dotconfig_skipped_for_other_projects_but_loaded_for_dotconfig_itself() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let dotconfig = home.join(".config");
        let project = home.join("project");
        std::fs::create_dir_all(&dotconfig).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        let home_dotconfig_file = dotconfig.join("jdix.toml");
        std::fs::write(&home_dotconfig_file, "jobs = 7\n").unwrap();

        let from_project = discover_project_files(&project, Some(&home), &[], Some(&home));
        assert!(
            from_project.is_empty(),
            "unrelated project under $HOME must not load $HOME/.config/jdix.toml: {from_project:?}"
        );

        let from_dotconfig = discover_project_files(&dotconfig, Some(&home), &[], Some(&home));
        assert_eq!(from_dotconfig, vec![(dotconfig, home_dotconfig_file)]);
    }

    #[test]
    fn an_error_names_the_place_but_not_the_value() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("jdix.toml");
        for (line, place) in [
            ("substituters = https://user:SECRET@h/x", "line 2"),
            ("cores = \"SECRET\"", "cores"),
            ("cores = [\"https://user:SECRET@h/x\"]", "cores"),
        ] {
            std::fs::write(&file, format!("offline = true\n{line}\n")).unwrap();
            let err = read_project_caches(&file).unwrap_err().to_string();
            assert!(!err.contains("SECRET"), "{err}");
            assert!(err.contains("jdix.toml") && err.contains(place), "{err}");
        }
    }

    #[test]
    fn global_gc_env_overrides_survive_malformed_config_toml() {
        let dir = tempfile::tempdir().unwrap();
        let broken = dir.path().join("config.toml");
        std::fs::write(&broken, "this is not = [valid toml\n").unwrap();
        let env = EnvLayer::new([
            ("JDIX_AUTO_GC".to_owned(), "false".to_owned()),
            ("JDIX_GC_GRACE_DAYS".to_owned(), "3".to_owned()),
        ]);
        let overrides = load_global_gc_overrides_with(&env, &[(broken, FileScope::Global)]);
        assert_eq!(overrides.auto_gc, Some(false));
        assert_eq!(overrides.gc_grace_days, Some(3));
        assert_eq!(overrides.min_free, None);
    }
}
