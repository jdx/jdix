//! Environment variables that carry code. A development shell's captured
//! environment is data only while none of these is applied: setting one makes
//! a shell or an unrelated host program run code that the value chooses, as
//! soon as it starts, without the user starting any program from the shell.
//!
//! Search paths such as `PATH`, `PKG_CONFIG_PATH` or `NODE_PATH` stay data:
//! like the shell's own `PATH`, they choose what runs only when the user
//! starts that program or loads that module. The variables here differ in
//! that the value is a command, a startup file, a preloaded library, a plugin
//! the dynamic loader or a runtime loads into every process, options that
//! name such code, or a directory whose files a program reads at startup and
//! obeys as commands. `PYTHONPATH` is one of them: CPython imports
//! `sitecustomize` from it whenever any Python starts. So are the module
//! paths of Perl and Ruby: nearly every Perl program, host tools included,
//! loads `strict` and `warnings` from `PERL5LIB` first, and Ruby loads
//! `rubygems` from `RUBYLIB` at every start.
//!
//! The list is best-effort: programs keep adding variables like these, and
//! no list names all of them. Data-only consumers that must not miss one use
//! [EnvPolicy::Allowlist], which applies only reviewed names.
//!
//! Names compare without regard to ASCII case. Windows treats environment
//! names that way, and on Unix a lowercase spelling is never the loader's or
//! a shell's variable, so leaving it out costs nothing.
//!
//! Callers that apply a captured environment without an explicit, trusted
//! request (shell activation, `mise shell`, `mise env`, a config key) drop
//! these and report them. Only an explicit run of the shell's hook applies
//! them. [EnvPolicy::Allowlist] keeps only reviewed names instead.

/// Exact names that carry code.
pub const CODE_BEARING: &[&str] = &[
    // Shells: startup files, the directories they are found in, prompt
    // commands and function search paths.
    "BASH_ENV",
    "ENV",
    "HOME",
    "ZDOTDIR",
    "FPATH",
    "XDG_CONFIG_HOME",
    "PROMPT_COMMAND",
    "PS0",
    "PS1",
    "PS2",
    "PS3",
    "PS4",
    "PROMPT",
    "PROMPT2",
    "PROMPT3",
    "PROMPT4",
    "RPROMPT",
    "RPROMPT2",
    "RPS1",
    "RPS2",
    // zsh's spelling correction and its mark for an incomplete line, prompts
    // too.
    "SPROMPT",
    "PROMPT_EOL_MARK",
    // Commands that zsh, or bash-preexec and mise in Bash, run around every
    // prompt and at other events.
    "CHPWD_FUNCTIONS",
    "PERIODIC_FUNCTIONS",
    "PRECMD_FUNCTIONS",
    "PREEXEC_FUNCTIONS",
    "ZSHADDHISTORY_FUNCTIONS",
    "ZSHEXIT_FUNCTIONS",
    // The command behind fish's own `ls`.
    "__FISH_LS_COMMAND",
    // Options for the fzf that zoxide starts. They can name commands.
    "_ZO_FZF_OPTS",
    // Key bindings that Bash and other readline programs load at startup. A
    // binding can type a command and run it.
    "INPUTRC",
    // Files that bash-completion sources.
    "BASH_COMPLETION_COMPAT_DIR",
    "BASH_COMPLETION_USER_DIR",
    "BASH_COMPLETION_USER_FILE",
    // Code that the prompt scripts of terminals and editors evaluate. VS Code's
    // state has a prefix.
    "ITERM_ORIG_PS1",
    "KITTY_CLONE_SOURCE_CODE",
    "KITTY_IS_CLONE_LAUNCH",
    "VSCODE_PYTHON_BASH_ACTIVATE",
    "VSCODE_PYTHON_FISH_ACTIVATE",
    "VSCODE_PYTHON_ZSH_ACTIVATE",
    // Where the user's shell history is and how much of it stays. No build
    // needs these. Bash or zsh reads the sizes as numbers, but even a plain one
    // can shorten the history.
    "HISTFILE",
    "HISTFILESIZE",
    "HISTSIZE",
    "SAVEHIST",
    // Directories fish loads a function or completion from when it is used.
    "FISH_COMPLETE_PATH",
    "FISH_FUNCTION_PATH",
    // Bash's own tables of aliases and of where commands are.
    "BASH_ALIASES",
    "BASH_CMDS",
    // The message for each mailbox, which Bash and zsh expand like a prompt.
    "MAILPATH",
    // Commands other programs run on the user's behalf.
    "EDITOR",
    "VISUAL",
    "FCEDIT",
    "SUDO_EDITOR",
    "PAGER",
    "MANPAGER",
    // What zsh runs for a redirection without a command.
    "NULLCMD",
    "READNULLCMD",
    "BROWSER",
    "LESSOPEN",
    "LESSCLOSE",
    "SUDO_ASKPASS",
    "SSH_ASKPASS",
    "RSYNC_RSH",
    "CVS_RSH",
    "SVN_SSH",
    // ripgrep reads arguments, such as `--pre COMMAND`, from this file.
    "RIPGREP_CONFIG_PATH",
    // Editors run these as commands at startup.
    "VIMINIT",
    "GVIMINIT",
    "EXINIT",
    // Vim sources the plugins in its runtime directory at startup.
    "VIMRUNTIME",
    // Git runs these, or loads code or config from them. `GIT_DIR` and
    // `GIT_COMMON_DIR` choose a repository whose config can run commands.
    "GIT_ASKPASS",
    "GIT_COMMON_DIR",
    "GIT_CONFIG",
    "GIT_DIR",
    "GIT_EDITOR",
    "GIT_EXEC_PATH",
    "GIT_EXTERNAL_DIFF",
    "GIT_PAGER",
    "GIT_PROXY_COMMAND",
    "GIT_SEQUENCE_EDITOR",
    "GIT_SSH",
    "GIT_SSH_COMMAND",
    "GIT_TEMPLATE_DIR",
    // Mercurial config can enable extensions and hooks.
    "HGRCPATH",
    // The GitHub CLI's config names the editor, pager and browser it runs.
    "GH_CONFIG_DIR",
    // zsh loads its modules from here. It ignores an inherited value, but not
    // one that a running shell sets.
    "MODULE_PATH",
    // Interpreter and runtime startup code, options or config that can name
    // code to run first.
    "PYTHONPATH",
    "PYTHONHOME",
    "PYTHONUSERBASE",
    "PYTHONSTARTUP",
    // pyenv's `python` and other shims run the Bash files there.
    "PYENV_HOOK_PATH",
    "PERL5LIB",
    "PERLLIB",
    "RUBYLIB",
    "GEM_HOME",
    "GEM_PATH",
    "PERL5OPT",
    "PERL5DB",
    "RUBYOPT",
    "NODE_OPTIONS",
    "NODE_REPL_EXTERNAL_MODULE",
    "JAVA_TOOL_OPTIONS",
    "_JAVA_OPTIONS",
    "JDK_JAVA_OPTIONS",
    "DOTNET_STARTUP_HOOKS",
    // Turns on loading the profiler that an inherited `CORECLR_PROFILER_PATH`
    // or `DOTNET_PROFILER_PATH` names.
    "DOTNET_ENABLE_PROFILING",
    "DOTNET_ROOT",
    // `DOTNET_ROOT(x86)`, the 32-bit runtime root on 64-bit Windows.
    "DOTNET_ROOT(X86)",
    "LUA_INIT",
    "R_ENVIRON",
    "R_ENVIRON_USER",
    "R_PROFILE",
    "R_PROFILE_USER",
    // R attaches its default packages from these libraries at startup.
    "R_DEFAULT_PACKAGES",
    "R_LIBS",
    "R_LIBS_SITE",
    "R_LIBS_USER",
    // Emacs loads `site-start` from its load path before the user's init.
    "EMACSLOADPATH",
    "MONO_ENV_OPTIONS",
    "PHPRC",
    "PHP_INI_SCAN_DIR",
    "ERL_FLAGS",
    "ERL_AFLAGS",
    "ERL_ZFLAGS",
    // Libraries that load modules named by these into unrelated programs.
    "GCONV_PATH",
    "GTK_MODULES",
    "GTK3_MODULES",
    "GTK_PATH",
    "OPENSSL_CONF",
    "OPENSSL_CONF_INCLUDE",
    "OPENSSL_ENGINES",
    "OPENSSL_MODULES",
    "GIO_EXTRA_MODULES",
    "GDK_PIXBUF_MODULE_FILE",
    "GDK_PIXBUF_MODULEDIR",
    "GTK_IM_MODULE",
    "GTK_IM_MODULE_FILE",
    "GTK_EXE_PREFIX",
    "GIO_MODULE_DIR",
    "QT_PLUGIN_PATH",
    "QT_QPA_PLATFORM_PLUGIN_PATH",
    "LIBGL_DRIVERS_PATH",
    "GBM_BACKENDS_PATH",
    "__EGL_VENDOR_LIBRARY_DIRS",
    "__EGL_VENDOR_LIBRARY_FILENAMES",
    // nix-ld picks the dynamic linker of foreign programs from this.
    "NIX_LD",
];

/// Names that Bash or zsh reads as a number. The shell evaluates the value,
/// when it is set or whenever the shell needs it, and that can run a command.
/// They carry code too, except with a plain number: see [carries_code].
pub const NUMERIC: &[&str] = &[
    "BAUD",
    "COLUMNS",
    "DIRSTACKSIZE",
    "EGID",
    "ERRNO",
    "EUID",
    "FUNCNEST",
    "GID",
    "HISTCMD",
    "KEYTIMEOUT",
    "LINENO",
    "LINES",
    "LISTMAX",
    "LOGCHECK",
    "MAILCHECK",
    "MENUSCROLL",
    "OPTIND",
    "PERIOD",
    "RANDOM",
    "REPORTMEMORY",
    "REPORTTIME",
    "SECONDS",
    "SHLVL",
    "SRANDOM",
    "TMOUT",
    "TRY_BLOCK_ERROR",
    "TRY_BLOCK_INTERRUPT",
    "UID",
    "ZFTP_TMOUT",
    "ZLE_RPROMPT_INDENT",
];

/// Name prefixes that carry code.
pub const CODE_BEARING_PREFIXES: &[&str] = &[
    // The dynamic loaders: preloads, audit modules and library search
    // paths that reach every dynamically linked host program, and nix-ld's
    // per-platform loaders and library paths.
    "LD_",
    "DYLD_",
    "NIX_LD_",
    // Exported Bash functions.
    "BASH_FUNC_",
    // direnv's shell hook runs before every prompt. It sets the variables
    // that `DIRENV_DIFF` holds, and sources `direnvrc` from `DIRENV_CONFIG`.
    "DIRENV_",
    // atuin's shell hook runs around every command. These move its config,
    // which names the server that gets the shell history, or override it.
    "ATUIN_",
    "__ATUIN_",
    // bash-preexec's state, which it reads as numbers and commands around
    // every prompt.
    "__BP_",
    // starship's prompt runs `starship_precmd_user_func`, evaluates its
    // state as numbers, and reads commands from `STARSHIP_CONFIG`.
    "STARSHIP_",
    "__STARSHIP_",
    // The state of VS Code's shell integration, some of which it evaluates at
    // every prompt.
    "__VSC_",
    // oh-my-posh's prompt runs the program its state names, and reads
    // commands from the theme that `POSH_CONFIG` names.
    "POSH_",
    "_OMP_",
    // Powerlevel10k expands its settings and its state in the prompt.
    "POWERLEVEL9K_",
    "_P9K_",
    "__P9K_",
    // fzf runs the commands and options its key bindings are given.
    "FZF_",
    "__FZF_",
    // `GIT_CONFIG_COUNT`, `GIT_CONFIG_KEY_<n>`, `GIT_CONFIG_PARAMETERS`,
    // `GIT_CONFIG_GLOBAL` and `GIT_CONFIG_SYSTEM` set any Git config,
    // including commands Git runs. `GIT_CONFIG_NOSYSTEM` drops the system
    // config with its administrator's controls.
    "GIT_CONFIG_",
    // .NET profilers loaded into every runtime.
    "CORECLR_",
    "DOTNET_PROFILER",
    // `DOTNET_ROOT_X64` and the other per-architecture runtime roots.
    "DOTNET_ROOT_",
    // .NET Framework profilers: `COR_ENABLE_PROFILING`, `COR_PROFILER`,
    // `COR_PROFILER_PATH` and its per-architecture forms.
    "COR_",
    // Vulkan layers and drivers, loaded into every Vulkan program.
    "VK_",
    // GStreamer plugin directories.
    "GST_PLUGIN_",
    // `LUA_INIT_5_4` and the other versioned startup code.
    "LUA_INIT_",
];

/// Names a prefix in [CODE_BEARING_PREFIXES] matches that are data:
/// `LD_DYLD_PATH` is a setting of Nix's macOS linker wrapper, read only by
/// the linker, like `NIX_LDFLAGS`. Neither dynamic loader reads it.
/// `GIT_CONFIG_NOSYSTEM` is not one: it turns off the system Git config and
/// the controls an administrator keeps there.
pub const DATA_EXCEPTIONS: &[&str] = &["LD_DYLD_PATH"];

/// Whether setting `name` makes a shell or an unrelated program run code
/// the value chooses. See the module documentation.
pub fn is_code_bearing(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    let name = name.as_str();
    if DATA_EXCEPTIONS.contains(&name) {
        return false;
    }
    CODE_BEARING.contains(&name)
        || NUMERIC.contains(&name)
        || CODE_BEARING_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
        // A Bash function exported under any name.
        || name.contains("%%")
}

/// Whether setting `name` to `value` carries code: [is_code_bearing], except
/// for one of the [NUMERIC] names with a plain decimal number.
pub fn carries_code(name: &str, value: &str) -> bool {
    let digits = value.strip_prefix('-').unwrap_or(value);
    let number = !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit());
    is_code_bearing(name) && !(number && NUMERIC.iter().any(|n| n.eq_ignore_ascii_case(name)))
}

/// What a [is_code_bearing] variable brings in, so that a trust flow can
/// tell what to offer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CodeClass {
    /// A list of directories a runtime or the dynamic loader searches for
    /// libraries, modules or plugins ([RUNTIME_PATHS]), plus `NODE_OPTIONS`.
    /// Development shells set these routinely and developers usually want
    /// them, so a trust flow may offer to accept them for a project.
    RuntimePath,
    /// Every other code-bearing variable: a command, a startup file, a
    /// preloaded library, an exported function, or options naming code. A
    /// trust flow never offers these; only an explicit grant accepts one.
    Injection,
}

/// The [CodeClass::RuntimePath] names.
pub const RUNTIME_PATHS: &[&str] = &[
    "PYTHONPATH",
    "RUBYLIB",
    "PERL5LIB",
    "PERLLIB",
    "GEM_PATH",
    "R_LIBS",
    "R_LIBS_USER",
    "R_LIBS_SITE",
    "LD_LIBRARY_PATH",
    "DYLD_LIBRARY_PATH",
    "DYLD_FALLBACK_LIBRARY_PATH",
    "QT_PLUGIN_PATH",
    "GIO_EXTRA_MODULES",
    "NODE_OPTIONS",
];

/// Prefixes of further [CodeClass::RuntimePath] names, such as GStreamer's
/// versioned `GST_PLUGIN_PATH_1_0`.
pub const RUNTIME_PATH_PREFIXES: &[&str] = &["GST_PLUGIN_PATH", "GST_PLUGIN_SYSTEM_PATH"];

/// The class of a code-bearing variable, or `None` when `name` is data.
pub fn code_class(name: &str) -> Option<CodeClass> {
    if !is_code_bearing(name) {
        return None;
    }
    let name = name.to_ascii_uppercase();
    let runtime_path = RUNTIME_PATHS.contains(&name.as_str())
        || RUNTIME_PATH_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix));
    Some(if runtime_path {
        CodeClass::RuntimePath
    } else {
        CodeClass::Injection
    })
}

/// Which captured variables a data-only consumer applies. This is only about
/// [is_code_bearing] variables: for a project the user has not approved, also
/// leave out those that [steer](crate::steers) jdix, mise, Nix or Go.
#[derive(Clone, Copy, Debug, Default)]
pub enum EnvPolicy<'a> {
    /// Every variable except the [is_code_bearing] ones.
    #[default]
    Denylist,
    /// Every variable except the [is_code_bearing] ones not named here.
    /// The names are the user's grants for one project, such as a Python
    /// developer accepting `PYTHONPATH`, read from the user's trust store
    /// and never from a project's config: a project must not grant itself
    /// code on the host.
    DenylistExcept(&'a [&'a str]),
    /// Only these names, and never a [is_code_bearing] one.
    Allowlist(&'a [&'a str]),
}

impl EnvPolicy<'_> {
    /// Whether a data-only consumer may apply `name`.
    pub fn allows(&self, name: &str) -> bool {
        let named = |names: &[&str]| names.iter().any(|n| n.eq_ignore_ascii_case(name));
        match self {
            Self::Denylist => !is_code_bearing(name),
            Self::DenylistExcept(names) => !is_code_bearing(name) || named(names),
            Self::Allowlist(names) => !is_code_bearing(name) && named(names),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lists_are_uppercase() {
        for name in CODE_BEARING
            .iter()
            .chain(CODE_BEARING_PREFIXES)
            .chain(NUMERIC)
            .chain(DATA_EXCEPTIONS)
            .chain(RUNTIME_PATHS)
            .chain(RUNTIME_PATH_PREFIXES)
        {
            assert_eq!(*name, name.to_ascii_uppercase());
        }
    }

    #[test]
    fn runtime_paths_are_offered_and_injection_is_not() {
        for name in RUNTIME_PATHS {
            assert_eq!(code_class(name), Some(CodeClass::RuntimePath), "{name}");
        }
        for name in [
            "gst_plugin_path_1_0",
            "GST_PLUGIN_SYSTEM_PATH_1_0",
            "pythonpath",
        ] {
            assert_eq!(code_class(name), Some(CodeClass::RuntimePath), "{name}");
        }
        for name in [
            "BASH_ENV",
            "PROMPT_COMMAND",
            "LD_PRELOAD",
            "DYLD_INSERT_LIBRARIES",
            "BASH_FUNC_x%%",
            "GIT_SSH_COMMAND",
            "PYTHONSTARTUP",
            "GST_PLUGIN_SCANNER",
            "GBM_BACKENDS_PATH",
        ] {
            assert_eq!(code_class(name), Some(CodeClass::Injection), "{name}");
        }
        for name in ["PATH", "PKG_CONFIG_PATH", "LD_DYLD_PATH"] {
            assert_eq!(code_class(name), None, "{name}");
        }
    }

    #[test]
    fn startup_code_loaders_and_commands_are_code() {
        for name in [
            "BASH_ENV",
            "ENV",
            "HOME",
            "ZDOTDIR",
            "PROMPT_COMMAND",
            "PS1",
            "RPS1",
            "PROMPT2",
            "STARSHIP_CONFIG",
            "LD_PRELOAD",
            "LD_AUDIT",
            "LD_LIBRARY_PATH",
            "DYLD_INSERT_LIBRARIES",
            "DYLD_FALLBACK_LIBRARY_PATH",
            "NIX_LD",
            "NIX_LD_LIBRARY_PATH",
            "NIX_LD_x86_64_linux",
            "PYTHONHOME",
            "PYTHONUSERBASE",
            "RUBYLIB",
            "GEM_PATH",
            "PERL5LIB",
            "SVN_SSH",
            "VIMRUNTIME",
            "QT_PLUGIN_PATH",
            "DOTNET_ROOT",
            "DOTNET_ROOT_X64",
            "DOTNET_ROOT(x86)",
            "GIO_EXTRA_MODULES",
            "GBM_BACKENDS_PATH",
            "HGRCPATH",
            "HISTFILE",
            "HISTFILESIZE",
            "HISTSIZE",
            "SAVEHIST",
            "ITERM_ORIG_PS1",
            "KITTY_CLONE_SOURCE_CODE",
            "KITTY_IS_CLONE_LAUNCH",
            "VSCODE_PYTHON_BASH_ACTIVATE",
            "VSCODE_PYTHON_FISH_ACTIVATE",
            "VSCODE_PYTHON_ZSH_ACTIVATE",
            "__VSC_X",
            "__vsc_original_prompt_command",
            "RIPGREP_CONFIG_PATH",
            "VK_LAYER_PATH",
            "VK_ADD_LAYER_PATH",
            "VK_INSTANCE_LAYERS",
            "GST_PLUGIN_PATH_1_0",
            "GDK_PIXBUF_MODULE_FILE",
            "GTK_IM_MODULE_FILE",
            "EMACSLOADPATH",
            "R_LIBS_USER",
            "R_DEFAULT_PACKAGES",
            "MONO_ENV_OPTIONS",
            "COR_PROFILER_PATH",
            "COR_ENABLE_PROFILING",
            "GIT_SSH_COMMAND",
            "GIT_SEQUENCE_EDITOR",
            "GIT_DIR",
            "GIT_COMMON_DIR",
            "GIT_CONFIG_COUNT",
            "GIT_CONFIG_KEY_0",
            "GIT_CONFIG_PARAMETERS",
            "GIT_CONFIG_NOSYSTEM",
            "GH_CONFIG_DIR",
            "MODULE_PATH",
            "DIRENV_CONFIG",
            "DIRENV_DIFF",
            "direnv_dir",
            "ATUIN_CONFIG_DIR",
            "ATUIN_HOME",
            "BASH_ALIASES",
            "BASH_CMDS",
            "BASH_COMPLETION_COMPAT_DIR",
            "BASH_COMPLETION_USER_DIR",
            "BASH_COMPLETION_USER_FILE",
            "FCEDIT",
            "INPUTRC",
            "MAILPATH",
            "NULLCMD",
            "PYENV_HOOK_PATH",
            "READNULLCMD",
            "SPROMPT",
            "fish_complete_path",
            "fish_function_path",
            "FZF_DEFAULT_OPTS",
            "FZF_CTRL_T_COMMAND",
            "POSH_CONFIG",
            "POWERLEVEL9K_CUSTOM_X",
            "PROMPT_EOL_MARK",
            "STARSHIP_START_TIME",
            "_ZO_FZF_OPTS",
            "__atuin_prompt_command",
            "__bp_inside_precmd",
            "__fish_ls_command",
            "__fzf_awk",
            "__p9k_x",
            "__starship_preserved_zle_keymap_select",
            "_omp_executable",
            "_p9k__x",
            "chpwd_functions",
            "periodic_functions",
            "starship_precmd_user_func",
            "zshaddhistory_functions",
            "zshexit_functions",
            "precmd_functions",
            "preexec_functions",
            "PYTHONPATH",
            "PYTHONSTARTUP",
            "PERL5OPT",
            "RUBYOPT",
            "NODE_OPTIONS",
            "NODE_REPL_EXTERNAL_MODULE",
            "JAVA_TOOL_OPTIONS",
            "DOTNET_PROFILER_PATH",
            "DOTNET_PROFILER_PATH_64",
            "DOTNET_ENABLE_PROFILING",
            "CORECLR_PROFILER",
            "LUA_INIT",
            "LUA_INIT_5_4",
            "R_PROFILE",
            "R_PROFILE_USER",
            "R_ENVIRON",
            "R_ENVIRON_USER",
            "PHPRC",
            "PHP_INI_SCAN_DIR",
            "ERL_FLAGS",
            "ERL_AFLAGS",
            "ERL_ZFLAGS",
            "VIMINIT",
            "EXINIT",
            "EDITOR",
            "SUDO_EDITOR",
            "PAGER",
            "RSYNC_RSH",
            "GTK_MODULES",
            "GTK3_MODULES",
            "OPENSSL_CONF",
            "OPENSSL_MODULES",
            "BASH_FUNC_genericBuild%%",
            "anything%%",
        ] {
            assert!(is_code_bearing(name), "{name}");
            assert!(!EnvPolicy::Denylist.allows(name), "{name}");
        }
    }

    #[test]
    fn a_numeric_name_carries_code_unless_it_is_a_number() {
        // Written out again, so that a name cannot leave the list unnoticed.
        let names = "BAUD COLUMNS DIRSTACKSIZE EGID ERRNO EUID FUNCNEST GID HISTCMD \
                     KEYTIMEOUT LINENO LINES LISTMAX LOGCHECK MAILCHECK MENUSCROLL OPTIND \
                     PERIOD RANDOM REPORTMEMORY REPORTTIME SECONDS SHLVL \
                     SRANDOM TMOUT TRY_BLOCK_ERROR TRY_BLOCK_INTERRUPT UID ZFTP_TMOUT ZLE_RPROMPT_INDENT";
        assert_eq!(NUMERIC, names.split_whitespace().collect::<Vec<_>>());
        for name in NUMERIC {
            assert!(is_code_bearing(name), "{name}");
            for value in [
                "", "-", "x", "path[1]", "1+1", " 1", "1\n", "--1", "0x1", "1.5",
            ] {
                assert!(carries_code(name, value), "{name}={value}");
            }
            for value in ["0", "-1", "5000"] {
                assert!(!carries_code(name, value), "{name}={value}");
                assert!(!carries_code(&name.to_ascii_lowercase(), value), "{name}");
            }
        }
        for name in ["PS1", "HISTFILESIZE", "HISTSIZE", "SAVEHIST"] {
            assert!(carries_code(name, "1"), "{name}");
        }
        assert!(!carries_code("PATH", "x"));
    }

    #[test]
    fn search_paths_and_settings_are_data() {
        for name in [
            "PATH",
            "XDG_DATA_DIRS",
            "PKG_CONFIG_PATH",
            "NODE_PATH",
            "GOROOT",
            "CC",
            "NIX_CFLAGS_COMPILE",
            "NIX_LDFLAGS",
            "SOURCE_DATE_EPOCH",
            "LDFLAGS",
            "GIT_AUTHOR_NAME",
            "LD_DYLD_PATH",
            "DIRENV",
            "MODULEPATH",
            "ATUIN",
            "FZF",
            "MY_FZF_OPTS",
            "STARSHIP",
            "_ZO_ECHO",
            "MAIL",
            "VSCODE_PYTHON",
            "_VSC_X",
            "HISTORY",
            "KITTY_WINDOW_ID",
            "ITERM_SESSION_ID",
            "fish_user_paths",
        ] {
            assert!(!is_code_bearing(name), "{name}");
            assert!(EnvPolicy::Denylist.allows(name), "{name}");
        }
    }

    #[test]
    fn names_compare_without_case() {
        for name in ["bash_env", "Ld_Preload", "dyld_insert_libraries", "home"] {
            assert!(is_code_bearing(name), "{name}");
        }
        assert!(!is_code_bearing("ld_dyld_path"));
        assert!(EnvPolicy::Allowlist(&["GOROOT"]).allows("goroot"));
    }

    #[test]
    fn an_allowlist_keeps_only_its_names_and_never_code() {
        let policy = EnvPolicy::Allowlist(&["GOROOT", "LD_PRELOAD"]);
        assert!(policy.allows("GOROOT"));
        assert!(!policy.allows("PKG_CONFIG_PATH"));
        assert!(!policy.allows("LD_PRELOAD"));
    }

    #[test]
    fn a_user_can_accept_named_code_bearing_variables() {
        let policy = EnvPolicy::DenylistExcept(&["PYTHONPATH"]);
        assert!(policy.allows("PYTHONPATH"));
        assert!(policy.allows("GOROOT"));
        assert!(!policy.allows("LD_PRELOAD"));
    }
}
