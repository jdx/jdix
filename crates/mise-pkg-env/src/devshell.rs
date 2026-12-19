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
    /// [Self::variables], including the [PREPENDED] ones.
    pub hook_variables: Option<&'a BTreeMap<String, String>>,
    /// Entries a recorded shell hook prepended to `PATH`.
    pub hook_path_prepend: Option<&'a str>,
    /// Entries a recorded shell hook removed from `PATH`. They are removed
    /// from the shell's own entries only, such as stdenv's `/path-not-set`
    /// that numtide's devshell removes. Removing an inherited entry is not
    /// replayed, and `PATH` is then reported in [DevShellOverrides::dropped].
    pub hook_path_remove: Option<&'a str>,
    /// Variables a recorded shell hook unset. The layer leaves out the
    /// shell's value for them. It cannot unset a value inherited from
    /// below, so such a name is reported in [DevShellOverrides::dropped].
    pub hook_removed: &'a [String],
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
/// [PREPENDED] variables put the shell's entries, less those the hook
/// removed, then the hook's `PATH` entries ahead of them, before the inherited entries, keeping the first
/// occurrence. Empty entries are dropped: they would mean the working
/// directory. Every other variable replaces the inherited value.
pub fn dev_shell_layer<'a>(
    layer: DevShellLayer<'a>,
    inherited: &BTreeMap<OsString, OsString>,
) -> io::Result<DevShellOverrides> {
    let allowed = |name: &str| layer.policy.is_none_or(|policy| policy.allows(name));
    let invalid = |what: &str| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid development shell {what}"),
        )
    };
    // Every input is checked before any of it is merged or removed.
    let valid_name = |name: &str| !(name.is_empty() || name.contains('=') || name.contains('\0'));
    let hook_variables = layer.hook_variables.into_iter().flatten();
    for (name, value) in layer.variables.iter().chain(hook_variables) {
        if !valid_name(name) || value.contains('\0') {
            return Err(invalid(&format!("variable {name:?}")));
        }
    }
    if let Some(name) = layer.hook_removed.iter().find(|name| !valid_name(name)) {
        return Err(invalid(&format!("variable {name:?} unset by its hook")));
    }
    // On Windows names are one variable whatever their case: `Path` is
    // `PATH`, and a hook's `MODE` replaces or unsets setup's `Mode`. The
    // first spelling seen is kept.
    let canonical = |values: &BTreeMap<&'a str, &'a str>, name: &'a str| -> &'a str {
        if let Some(prepended) = PREPENDED
            .into_iter()
            .find(|prepended| same_name(OsStr::new(name), prepended))
        {
            return prepended;
        }
        values
            .keys()
            .copied()
            .find(|key| same_name(OsStr::new(key), name))
            .unwrap_or(name)
    };
    let mut values: BTreeMap<&str, &str> = BTreeMap::new();
    let hook_variables = layer.hook_variables.into_iter().flatten();
    for (name, value) in layer.variables.iter().chain(hook_variables) {
        let name = canonical(&values, name);
        values.insert(name, value);
    }
    for value in [layer.hook_path_prepend, layer.hook_path_remove]
        .into_iter()
        .flatten()
    {
        if value.contains('\0') {
            return Err(invalid("PATH from its hook"));
        }
    }
    let mut overrides = BTreeMap::new();
    let mut dropped = Vec::new();
    let report = |name: &str, dropped: &mut Vec<String>| {
        if !dropped.iter().any(|seen| seen == name) {
            dropped.push(name.to_owned());
        }
    };
    for name in layer.hook_removed {
        let name = canonical(&values, name);
        values.remove(name);
        if inherited.keys().any(|key| same_name(key, name)) {
            report(name, &mut dropped);
        }
    }
    for (&name, &value) in &values {
        if !allowed(name) {
            report(name, &mut dropped);
            continue;
        }
        if PREPENDED.contains(&name) {
            continue;
        }
        // On Windows the inherited spelling is the key that replaces the
        // inherited value, as for `Path` below.
        let key = inherited
            .keys()
            .find(|key| same_name(key, name))
            .cloned()
            .unwrap_or_else(|| OsString::from(name));
        overrides.insert(key, OsString::from(value));
    }
    let split = |value: Option<&str>| -> Vec<PathBuf> {
        value
            .map(|value| env::split_paths(OsStr::new(value)).collect())
            .unwrap_or_default()
    };
    for name in PREPENDED {
        let is_path = name == "PATH";
        let hook = split(is_path.then_some(layer.hook_path_prepend).flatten());
        let removed = split(is_path.then_some(layer.hook_path_remove).flatten());
        // A recorded hook's value of the variable itself replaces setup's.
        let shell = values.get(name).copied();
        // The inherited spelling, which Windows may write as `Path`.
        let inherited_entry = inherited.iter().find(|(key, _)| same_name(key, name));
        let theirs: Vec<PathBuf> = inherited_entry
            .map(|(_, value)| env::split_paths(value).collect())
            .unwrap_or_default();
        // Removing an inherited entry is not replayed.
        if removed.iter().any(|entry| theirs.contains(entry)) {
            report(name, &mut dropped);
        }
        if hook.is_empty() && shell.is_none() {
            continue;
        }
        if !allowed(name) {
            report(name, &mut dropped);
            continue;
        }
        let ours = hook.into_iter().chain(
            split(shell)
                .into_iter()
                .filter(|entry| !removed.contains(entry)),
        );
        let mut seen = HashSet::new();
        let paths: Vec<PathBuf> = ours
            .chain(theirs)
            .filter(|path| !path.as_os_str().is_empty() && seen.insert(path.clone()))
            .collect();
        // An empty value would mean the working directory.
        if paths.is_empty() {
            continue;
        }
        let value = env::join_paths(paths)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, format!("{name}: {err}")))?;
        let key = inherited_entry.map_or_else(|| OsString::from(name), |(key, _)| key.clone());
        overrides.insert(key, value);
    }
    Ok(DevShellOverrides {
        variables: overrides,
        dropped,
    })
}

/// Whether an environment key names `name`: exactly, or on Windows in any
/// case, as Windows itself compares them.
fn same_name(key: &OsStr, name: &str) -> bool {
    if cfg!(windows) {
        key.to_str()
            .is_some_and(|key| key.eq_ignore_ascii_case(name))
    } else {
        key == name
    }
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
            hook_path_remove: None,
            hook_removed: &[],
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
    fn variables_the_hook_unset_are_left_out() {
        let variables = map(&[("GONE", "setup"), ("ALSO", "setup"), ("KEPT", "1")]);
        let removed = ["GONE".to_owned(), "ALSO".to_owned()];
        let layer = DevShellLayer {
            variables: &variables,
            hook_variables: None,
            hook_path_prepend: None,
            hook_path_remove: None,
            hook_removed: &removed,
            policy: None,
        };
        let overrides = dev_shell_layer(layer, &os(&[("ALSO", "inherited")])).unwrap();
        assert_eq!(overrides.variables, os(&[("KEPT", "1")]));
        // The inherited value stays, and that is reported.
        assert_eq!(overrides.dropped, ["ALSO"]);
    }

    #[test]
    fn invalid_input_is_refused_even_when_the_hook_unset_it() {
        // Setup's variables, and the names the hook unset.
        type Case<'a> = (&'a [(&'a str, &'a str)], &'a [&'a str]);
        let cases: [Case; 4] = [
            (&[("A=B", "1")], &["A=B"]),
            (&[("NUL", "a\0b")], &["NUL"]),
            (&[], &[""]),
            (&[], &["X\0Y"]),
        ];
        for (variables, removed) in cases {
            let variables = map(variables);
            let removed: Vec<String> = removed.iter().map(|name| name.to_string()).collect();
            let layer = DevShellLayer {
                variables: &variables,
                hook_variables: None,
                hook_path_prepend: None,
                hook_path_remove: None,
                hook_removed: &removed,
                policy: None,
            };
            assert!(
                dev_shell_layer(layer, &BTreeMap::new()).is_err(),
                "{removed:?}"
            );
        }
    }

    #[test]
    fn hook_exports_override_and_prepend_ahead_of_the_shell() {
        let variables = map(&[("PATH", "/s/bin"), ("MODE", "setup")]);
        let hook = map(&[("MODE", "hook"), ("FROM_HOOK", "1")]);
        let layer = DevShellLayer {
            variables: &variables,
            hook_variables: Some(&hook),
            hook_path_prepend: Some("/proj/bin"),
            hook_path_remove: None,
            hook_removed: &[],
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
            hook_path_remove: None,
            hook_removed: &[],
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
            hook_path_remove: None,
            hook_removed: &[],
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
    fn a_recorded_hook_removes_only_the_shells_own_path_entries() {
        let variables = map(&[("PATH", "/path-not-set:/s/bash/bin")]);
        let layer = |remove| DevShellLayer {
            variables: &variables,
            hook_variables: None,
            hook_path_prepend: Some("/ds/bin"),
            hook_path_remove: Some(remove),
            hook_removed: &[],
            policy: None,
        };
        let inherited = os(&[("PATH", "/usr/bin:/bin")]);
        let devshell = dev_shell_layer(layer("/path-not-set:/s/bash/bin"), &inherited).unwrap();
        assert_eq!(
            devshell.variables[OsStr::new("PATH")],
            "/ds/bin:/usr/bin:/bin"
        );
        assert!(devshell.dropped.is_empty());
        let inherited_removal =
            dev_shell_layer(layer("/path-not-set:/usr/bin"), &inherited).unwrap();
        assert_eq!(
            inherited_removal.variables[OsStr::new("PATH")],
            "/ds/bin:/s/bash/bin:/usr/bin:/bin"
        );
        assert_eq!(inherited_removal.dropped, ["PATH"]);
    }

    #[test]
    fn a_hooks_own_search_path_value_replaces_setups() {
        let variables = map(&[("XDG_DATA_DIRS", "/setup/share")]);
        let hook = map(&[("XDG_DATA_DIRS", "/hook/share")]);
        let layer = DevShellLayer {
            variables: &variables,
            hook_variables: Some(&hook),
            hook_path_prepend: None,
            hook_path_remove: None,
            hook_removed: &[],
            policy: None,
        };
        let overrides = dev_shell_layer(layer, &os(&[("XDG_DATA_DIRS", "/usr/share")])).unwrap();
        assert_eq!(
            overrides.variables[OsStr::new("XDG_DATA_DIRS")],
            "/hook/share:/usr/share"
        );
    }

    #[test]
    fn a_layer_that_leaves_no_entries_sets_no_search_path() {
        let variables = map(&[("PATH", "/path-not-set")]);
        let layer = DevShellLayer {
            variables: &variables,
            hook_variables: None,
            hook_path_prepend: None,
            hook_path_remove: Some("/path-not-set"),
            hook_removed: &[],
            policy: None,
        };
        let overrides = dev_shell_layer(layer, &BTreeMap::new()).unwrap();
        assert!(overrides.variables.is_empty(), "{overrides:?}");
    }

    #[test]
    fn hook_path_changes_are_checked_and_reported() {
        let empty = BTreeMap::new();
        let layer = |prepend, remove, policy| DevShellLayer {
            variables: &empty,
            hook_variables: None,
            hook_path_prepend: prepend,
            hook_path_remove: remove,
            hook_removed: &[],
            policy,
        };
        let inherited = os(&[("PATH", "/shared:/bin")]);
        // NUL never reaches the result.
        assert!(dev_shell_layer(layer(Some("/hook\0/bin"), None, None), &inherited).is_err());
        assert!(dev_shell_layer(layer(None, Some("/a\0"), None), &inherited).is_err());
        // A policy that refuses PATH reports a hook-only prepend.
        let refused = dev_shell_layer(
            layer(
                Some("/hook/bin"),
                None,
                Some(mise_pkg_core::EnvPolicy::Allowlist(&[])),
            ),
            &inherited,
        )
        .unwrap();
        assert!(refused.variables.is_empty());
        assert_eq!(refused.dropped, ["PATH"]);
        // Removing an inherited entry is reported even with nothing to
        // prepend; removing an entry nobody has is not.
        let removal = dev_shell_layer(layer(None, Some("/bin"), None), &inherited).unwrap();
        assert!(removal.variables.is_empty());
        assert_eq!(removal.dropped, ["PATH"]);
        let absent = dev_shell_layer(layer(Some("/h"), Some("/absent"), None), &inherited).unwrap();
        assert!(absent.dropped.is_empty());
        // An entry both the shell and the inherited PATH have stays inherited.
        let variables = map(&[("PATH", "/shared:/s/bin")]);
        let shared = DevShellLayer {
            variables: &variables,
            ..layer(None, Some("/shared"), None)
        };
        let shared = dev_shell_layer(shared, &inherited).unwrap();
        assert_eq!(shared.variables[OsStr::new("PATH")], "/s/bin:/shared:/bin");
        assert_eq!(shared.dropped, ["PATH"]);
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
            hook_path_remove: None,
            hook_removed: &[],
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
                hook_path_remove: None,
                hook_removed: &[],
                policy: None,
            };
            assert!(
                dev_shell_layer(layer, &BTreeMap::new()).is_err(),
                "{name:?}"
            );
        }
    }
}

// Windows spells `PATH` in any case.
#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    #[test]
    fn path_spellings_are_one_variable() {
        let variables: BTreeMap<String, String> =
            [("Path".to_owned(), r"C:\shell".to_owned())].into();
        let hook: BTreeMap<String, String> = [("PATH".to_owned(), r"C:\hook".to_owned())].into();
        let inherited: BTreeMap<OsString, OsString> =
            [("Path".into(), r"C:\Windows".into())].into();
        let layer = DevShellLayer {
            variables: &variables,
            hook_variables: Some(&hook),
            hook_path_prepend: None,
            hook_path_remove: None,
            hook_removed: &[],
            policy: None,
        };
        let overrides = dev_shell_layer(layer, &inherited).unwrap();
        assert_eq!(overrides.variables.len(), 1, "{overrides:?}");
        assert_eq!(
            overrides.variables[OsStr::new("Path")],
            r"C:\hook;C:\Windows"
        );
    }

    #[test]
    fn every_name_is_one_variable_whatever_its_case() {
        let variables: BTreeMap<String, String> = [
            ("GoRoot".to_owned(), "setup".to_owned()),
            ("Mode".to_owned(), "setup".to_owned()),
        ]
        .into();
        let hook: BTreeMap<String, String> = [("MODE".to_owned(), "hook".to_owned())].into();
        let removed = ["GOROOT".to_owned()];
        let layer = DevShellLayer {
            variables: &variables,
            hook_variables: Some(&hook),
            hook_path_prepend: None,
            hook_path_remove: None,
            hook_removed: &removed,
            policy: None,
        };
        let inherited: BTreeMap<OsString, OsString> = [("MODE".into(), "old".into())].into();
        let overrides = dev_shell_layer(layer, &inherited).unwrap();
        assert_eq!(overrides.variables.len(), 1, "{overrides:?}");
        // The inherited spelling, so that the override replaces it.
        assert_eq!(overrides.variables[OsStr::new("MODE")], "hook");
    }
}
