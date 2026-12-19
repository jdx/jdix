//! Environment variables that carry code. A development shell's captured
//! environment is data only while none of these is applied: setting one makes
//! a shell or an unrelated host program run code that the value chooses, as
//! soon as it starts, without the user starting any program from the shell.
//!
//! Search paths such as `PATH`, `PKG_CONFIG_PATH` or `PYTHONPATH` stay data:
//! like the shell's own `PATH`, they choose what runs only when the user
//! starts that program or loads that module. The variables here differ in
//! that the value is a command, a startup file, a preloaded library, a plugin
//! the dynamic loader or a runtime loads into every process, or options that
//! name such code.
//!
//! Callers that apply a captured environment without an explicit, trusted
//! request (shell activation, `mise shell`, `mise env`, a config key) drop
//! these and report them. Only an explicit run of the shell's hook applies
//! them. [EnvPolicy::Allowlist] keeps only reviewed names instead.

/// Exact names that carry code.
pub const CODE_BEARING: &[&str] = &[
    // Shells: startup files, prompt commands and function search paths.
    "BASH_ENV",
    "ENV",
    "ZDOTDIR",
    "FPATH",
    "PROMPT_COMMAND",
    "PS0",
    "PS1",
    "PS2",
    "PS3",
    "PS4",
    "PROMPT",
    "RPROMPT",
    "XDG_CONFIG_HOME",
    // Commands other programs run on the user's behalf.
    "EDITOR",
    "VISUAL",
    "PAGER",
    "MANPAGER",
    "BROWSER",
    "LESSOPEN",
    "LESSCLOSE",
    "SUDO_ASKPASS",
    "SSH_ASKPASS",
    // Git runs these, or loads code or config from them.
    "GIT_ASKPASS",
    "GIT_CONFIG",
    "GIT_EDITOR",
    "GIT_EXEC_PATH",
    "GIT_EXTERNAL_DIFF",
    "GIT_PAGER",
    "GIT_PROXY_COMMAND",
    "GIT_SSH",
    "GIT_SSH_COMMAND",
    "GIT_TEMPLATE_DIR",
    // Interpreter and runtime startup code or options.
    "PYTHONSTARTUP",
    "PERL5OPT",
    "PERL5DB",
    "RUBYOPT",
    "NODE_OPTIONS",
    "JAVA_TOOL_OPTIONS",
    "_JAVA_OPTIONS",
    "JDK_JAVA_OPTIONS",
    "DOTNET_STARTUP_HOOKS",
    // glibc loads character set conversion modules from here.
    "GCONV_PATH",
];

/// Name prefixes that carry code.
pub const CODE_BEARING_PREFIXES: &[&str] = &[
    // The dynamic loaders: preloads, audit modules and library search
    // paths that reach every dynamically linked host program.
    "LD_",
    "DYLD_",
    // Exported Bash functions.
    "BASH_FUNC_",
    // `GIT_CONFIG_COUNT`, `GIT_CONFIG_KEY_<n>`, `GIT_CONFIG_PARAMETERS`,
    // `GIT_CONFIG_GLOBAL` and `GIT_CONFIG_SYSTEM` set any Git config,
    // including commands Git runs.
    "GIT_CONFIG_",
    // .NET profilers loaded into every runtime.
    "CORECLR_",
];

/// Whether setting `name` makes a shell or an unrelated program run code
/// the value chooses. See the module documentation.
pub fn is_code_bearing(name: &str) -> bool {
    CODE_BEARING.contains(&name)
        || CODE_BEARING_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
        // A Bash function exported under any name.
        || name.contains("%%")
}

/// Which captured variables a data-only consumer applies.
#[derive(Clone, Copy, Debug, Default)]
pub enum EnvPolicy<'a> {
    /// Every variable except the [is_code_bearing] ones.
    #[default]
    Denylist,
    /// Only these names, and never a [is_code_bearing] one.
    Allowlist(&'a [&'a str]),
}

impl EnvPolicy<'_> {
    /// Whether a data-only consumer may apply `name`.
    pub fn allows(&self, name: &str) -> bool {
        !is_code_bearing(name)
            && match self {
                Self::Denylist => true,
                Self::Allowlist(names) => names.contains(&name),
            }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_code_loaders_and_commands_are_code() {
        for name in [
            "BASH_ENV",
            "ENV",
            "ZDOTDIR",
            "PROMPT_COMMAND",
            "PS1",
            "LD_PRELOAD",
            "LD_AUDIT",
            "LD_LIBRARY_PATH",
            "DYLD_INSERT_LIBRARIES",
            "DYLD_FALLBACK_LIBRARY_PATH",
            "GIT_SSH_COMMAND",
            "GIT_CONFIG_COUNT",
            "GIT_CONFIG_KEY_0",
            "GIT_CONFIG_PARAMETERS",
            "PYTHONSTARTUP",
            "PERL5OPT",
            "RUBYOPT",
            "NODE_OPTIONS",
            "JAVA_TOOL_OPTIONS",
            "EDITOR",
            "PAGER",
            "BASH_FUNC_genericBuild%%",
            "anything%%",
        ] {
            assert!(is_code_bearing(name), "{name}");
            assert!(!EnvPolicy::Denylist.allows(name), "{name}");
        }
    }

    #[test]
    fn search_paths_and_settings_are_data() {
        for name in [
            "PATH",
            "XDG_DATA_DIRS",
            "PKG_CONFIG_PATH",
            "PYTHONPATH",
            "GOROOT",
            "CC",
            "NIX_CFLAGS_COMPILE",
            "SOURCE_DATE_EPOCH",
            "LDFLAGS",
            "GIT_AUTHOR_NAME",
        ] {
            assert!(!is_code_bearing(name), "{name}");
            assert!(EnvPolicy::Denylist.allows(name), "{name}");
        }
    }

    #[test]
    fn an_allowlist_keeps_only_its_names_and_never_code() {
        let policy = EnvPolicy::Allowlist(&["GOROOT", "LD_PRELOAD"]);
        assert!(policy.allows("GOROOT"));
        assert!(!policy.allows("PKG_CONFIG_PATH"));
        assert!(!policy.allows("LD_PRELOAD"));
    }
}
