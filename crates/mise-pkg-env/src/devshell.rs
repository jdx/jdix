//! A development shell's captured environment as one layer over an
//! inherited environment, with the same rules everywhere it is applied:
//! commands, tasks, activation and interactive sessions.

use std::collections::{BTreeMap, HashSet};
use std::env;
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::PathBuf;

/// Search paths a development shell extends instead of replacing, like
/// `nix develop` without `--ignore-environment`.
pub const PREPENDED: [&str; 2] = ["PATH", "XDG_DATA_DIRS"];

/// A development shell's variables and, optionally, what its hook exported.
#[derive(Clone, Copy, Debug)]
pub struct DevShellLayer<'a> {
    /// Variables stdenv setup left, already filtered of sandbox-only ones.
    pub variables: &'a BTreeMap<String, String>,
    /// Variables a recorded shell hook added or changed. They override
    /// [Self::variables].
    pub hook_variables: Option<&'a BTreeMap<String, String>>,
    /// Entries a recorded shell hook prepended to `PATH`.
    pub hook_path_prepend: Option<&'a str>,
    /// For a consumer that applies the shell as data only (activation,
    /// `mise shell`, `mise env`, a command without the hook): which
    /// variables it may apply. Code-bearing ones are always left out (see
    /// [mise_pkg_core::is_code_bearing]). `None` applies every variable;
    /// use it only for an explicit, trusted run of the shell's hook.
    pub policy: Option<mise_pkg_core::EnvPolicy<'a>>,
}

/// What [dev_shell_layer] sets, and what it left out.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DevShellOverrides {
    /// Values to set over the inherited environment.
    pub variables: BTreeMap<OsString, OsString>,
    /// Names the layer's policy left out, for the caller to report.
    pub dropped: Vec<String>,
}

/// Compute overrides to apply on top of `inherited`, as [crate::activation]
/// does for packages. Apply [crate::activation] afterwards with the result
/// merged into the inherited map, so package directories come first.
///
/// [PREPENDED] variables put the shell's entries, then the hook's `PATH`
/// entries ahead of them, before the inherited entries, keeping the first
/// occurrence. Empty entries are dropped: they would mean the working
/// directory. Every other variable replaces the inherited value.
pub fn dev_shell_layer(
    layer: DevShellLayer<'_>,
    inherited: &BTreeMap<OsString, OsString>,
) -> io::Result<DevShellOverrides> {
    let allowed = |name: &str| layer.policy.is_none_or(|policy| policy.allows(name));
    let mut values: BTreeMap<&str, &str> = layer
        .variables
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    if let Some(hook) = layer.hook_variables {
        values.extend(hook.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    }
    let mut overrides = BTreeMap::new();
    let mut dropped = Vec::new();
    for (name, value) in values {
        if name.is_empty() || name.contains('=') || name.contains('\0') || value.contains('\0') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid development shell variable {name:?}"),
            ));
        }
        if !allowed(name) {
            dropped.push(name.to_owned());
            continue;
        }
        if PREPENDED.contains(&name) {
            continue;
        }
        overrides.insert(OsString::from(name), OsString::from(value));
    }
    for name in PREPENDED {
        let hook = (name == "PATH")
            .then_some(layer.hook_path_prepend)
            .flatten();
        let shell = layer.variables.get(name).map(String::as_str);
        if (hook.is_none() && shell.is_none()) || !allowed(name) {
            continue;
        }
        let ours = [hook, shell]
            .into_iter()
            .flatten()
            .flat_map(|value| env::split_paths(OsStr::new(value)).collect::<Vec<_>>());
        let theirs = inherited
            .get(OsStr::new(name))
            .into_iter()
            .flat_map(|value| env::split_paths(value).collect::<Vec<_>>());
        let mut seen = HashSet::new();
        let paths: Vec<PathBuf> = ours
            .chain(theirs)
            .filter(|path| !path.as_os_str().is_empty() && seen.insert(path.clone()))
            .collect();
        let value = env::join_paths(paths)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, format!("{name}: {err}")))?;
        overrides.insert(OsString::from(name), value);
    }
    Ok(DevShellOverrides {
        variables: overrides,
        dropped,
    })
}

// The expected values use Unix list separators.
#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn os(pairs: &[(&str, &str)]) -> BTreeMap<OsString, OsString> {
        pairs.iter().map(|(k, v)| (k.into(), v.into())).collect()
    }

    #[test]
    fn search_paths_prepend_and_everything_else_replaces() {
        let variables = map(&[
            ("PATH", "/s/go/bin:/s/coreutils/bin::/usr/bin"),
            ("XDG_DATA_DIRS", "/s/share"),
            ("GOROOT", "/s/go/share/go"),
            ("NIX_CFLAGS_COMPILE", "-isystem /s/zlib/include"),
        ]);
        let inherited = os(&[
            ("PATH", "/usr/bin:/bin"),
            ("GOROOT", "/home/u/go"),
            ("EDITOR", "vi"),
        ]);
        let layer = DevShellLayer {
            variables: &variables,
            hook_variables: None,
            hook_path_prepend: None,
            policy: None,
        };
        let overrides = dev_shell_layer(layer, &inherited).unwrap().variables;
        assert_eq!(
            overrides,
            os(&[
                ("PATH", "/s/go/bin:/s/coreutils/bin:/usr/bin:/bin"),
                ("XDG_DATA_DIRS", "/s/share"),
                ("GOROOT", "/s/go/share/go"),
                ("NIX_CFLAGS_COMPILE", "-isystem /s/zlib/include"),
            ])
        );
    }

    #[test]
    fn hook_exports_override_and_prepend_ahead_of_the_shell() {
        let variables = map(&[("PATH", "/s/bin"), ("MODE", "setup")]);
        let hook = map(&[("MODE", "hook"), ("FROM_HOOK", "1")]);
        let layer = DevShellLayer {
            variables: &variables,
            hook_variables: Some(&hook),
            hook_path_prepend: Some("/proj/bin"),
            policy: None,
        };
        let overrides = dev_shell_layer(layer, &os(&[("PATH", "/bin")]))
            .unwrap()
            .variables;
        assert_eq!(overrides[OsStr::new("PATH")], "/proj/bin:/s/bin:/bin");
        assert_eq!(overrides[OsStr::new("MODE")], "hook");
        assert_eq!(overrides[OsStr::new("FROM_HOOK")], "1");
        // A hook that only prepends to PATH still sets it.
        let empty = BTreeMap::new();
        let layer = DevShellLayer {
            variables: &empty,
            hook_variables: None,
            hook_path_prepend: Some("/proj/bin"),
            policy: None,
        };
        let overrides = dev_shell_layer(layer, &os(&[("PATH", "/bin")]))
            .unwrap()
            .variables;
        assert_eq!(overrides, os(&[("PATH", "/proj/bin:/bin")]));
    }

    #[test]
    fn composes_under_package_activation() {
        let variables = map(&[("PKG_CONFIG_PATH", "/s/zlib/lib/pkgconfig")]);
        let layer = DevShellLayer {
            variables: &variables,
            hook_variables: None,
            hook_path_prepend: None,
            policy: None,
        };
        let mut env = os(&[("PATH", "/bin")]);
        env.extend(dev_shell_layer(layer, &env).unwrap().variables);
        let packages = [mise_pkg_core::PackageEnvironment {
            pkg_config_dirs: vec!["/p/openssl/lib/pkgconfig".into()],
            ..Default::default()
        }];
        let overrides = crate::activation(&packages, &env).unwrap();
        assert_eq!(
            overrides[OsStr::new("PKG_CONFIG_PATH")],
            "/p/openssl/lib/pkgconfig:/s/zlib/lib/pkgconfig"
        );
    }

    #[test]
    fn data_only_consumers_leave_out_code_bearing_variables() {
        let variables = map(&[
            ("PATH", "/s/bin"),
            ("GOROOT", "/s/go"),
            ("BASH_ENV", "/s/rc"),
            ("LD_PRELOAD", "/s/lib.so"),
        ]);
        let hook = map(&[("PROMPT_COMMAND", "touch x"), ("FROM_HOOK", "1")]);
        let layer = |policy| DevShellLayer {
            variables: &variables,
            hook_variables: Some(&hook),
            hook_path_prepend: None,
            policy,
        };
        let inherited = os(&[("PATH", "/bin")]);
        let data =
            dev_shell_layer(layer(Some(mise_pkg_core::EnvPolicy::Denylist)), &inherited).unwrap();
        assert_eq!(
            data.variables,
            os(&[
                ("FROM_HOOK", "1"),
                ("GOROOT", "/s/go"),
                ("PATH", "/s/bin:/bin")
            ])
        );
        assert_eq!(data.dropped, ["BASH_ENV", "LD_PRELOAD", "PROMPT_COMMAND"]);
        // An allowlist keeps only its names, never code.
        let names = ["PATH", "LD_PRELOAD"];
        let allow = dev_shell_layer(
            layer(Some(mise_pkg_core::EnvPolicy::Allowlist(&names))),
            &inherited,
        )
        .unwrap();
        assert_eq!(allow.variables, os(&[("PATH", "/s/bin:/bin")]));
        // An explicit, trusted run of the hook applies everything.
        let trusted = dev_shell_layer(layer(None), &inherited).unwrap();
        assert_eq!(trusted.variables[OsStr::new("BASH_ENV")], "/s/rc");
        assert!(trusted.dropped.is_empty());
    }

    #[test]
    fn rejects_names_and_values_the_environment_cannot_hold() {
        for (name, value) in [("", "x"), ("A=B", "x"), ("NUL", "a\0b")] {
            let variables = map(&[(name, value)]);
            let layer = DevShellLayer {
                variables: &variables,
                hook_variables: None,
                hook_path_prepend: None,
                policy: None,
            };
            assert!(
                dev_shell_layer(layer, &BTreeMap::new()).is_err(),
                "{name:?}"
            );
        }
    }
}
