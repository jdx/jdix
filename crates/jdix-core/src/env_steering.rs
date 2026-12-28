//! Environment variables that steer jdix, mise, Nix or Go themselves: what
//! they trust, which servers they fetch from or tell names to, and where they
//! keep their settings and records. A development shell that sets one makes
//! the next command in that shell follow the project instead of the user, so
//! a consumer that applies the shell of a project the user has not approved
//! leaves these out, as it does with [is_code_bearing] variables.
//!
//! The two lists are separate because the reasons are: a variable here does
//! not make an unrelated program run code. [EnvPolicy] knows only the
//! code-bearing ones, so its callers check [steers] as well.
//!
//! What only makes these programs stricter or quieter, or places their own
//! build files, is not listed. Neither are search paths and toolchain roots
//! (`NIX_PATH`, `GOROOT`, `GOPATH`, `GOTOOLCHAIN`, `CC`): like `PATH`, they
//! are what a development shell is for. The list is best-effort, like the
//! code-bearing one.
//!
//! Names compare without regard to ASCII case, as in [is_code_bearing].
//! The proxy variables are read in lowercase too.
//!
//! [EnvPolicy]: crate::EnvPolicy
//! [is_code_bearing]: crate::is_code_bearing

/// Exact names that steer jdix, mise, Nix or Go, with [AGENT_SIGNS].
pub const STEERING: &[&str] = &[
    // Whether anybody can be asked. mise also answers yes to its own
    // confirmations when it is set.
    "CI",
    // The same by the names of CI services: mise takes each of these for CI,
    // whatever `CI` says. Some only count in pairs, of which the user can have
    // the other one: `BUILD_ID` with `JENKINS_URL` or `JX_CHART_REPOSITORY`,
    // and `TASK_ID` with `RUN_ID`. See [steers] for `NODE` and `JOB_URL`, where
    // the value decides.
    "AC_APPCIRCLE",
    "AGOLA_REPOSITORY_URL",
    "APPCENTER_BUILD_ID",
    "APPVEYOR",
    "BAMBOO_PLANKEY",
    "BITBUCKET_COMMIT",
    "BITRISE_IO",
    "BUDDY_WORKSPACE_ID",
    "BUILDER_OUTPUT",
    "BUILDKITE",
    "BUILD_ID",
    "BUILD_NUMBER",
    "CF_BUILD_ID",
    "CIRCLECI",
    "CIRRUS_CI",
    "CI_NAME",
    "CI_XCODE_PROJECT",
    "CM_BUILD_ID",
    "CODEBUILD_BUILD_ARN",
    "CONTINUOUS_INTEGRATION",
    "DRONE",
    "DSARI",
    "EARTHLY_CI",
    "FLOWCI_JOB_BUILD_NUM",
    "GERRIT_PROJECT",
    "GITEA_ACTIONS",
    "GITHUB_ACTIONS",
    "GITLAB_CI",
    "GO_PIPELINE_LABEL",
    "HARNESS_BUILD_ID",
    "HUDSON_URL",
    "JENKINS_URL",
    "JOB_URL",
    "JX_CHART_REPOSITORY",
    "LAYERCI",
    "MAGNUM",
    "NETLIFY",
    "NEVERCODE",
    "NODE",
    "NOW_BUILDER",
    "PROW_JOB_ID",
    "RENDER",
    "RUN_ID",
    "SAILCI",
    "SCREWDRIVER",
    "SEMAPHORE",
    "STRIDER",
    "TASK_ID",
    "TEAMCITY_VERSION",
    "TF_BUILD",
    "TRAVIS",
    "VELA_BUILD_NUMBER",
    "VERCEL",
    "XCS",
    // Where jdix, mise, Nix and Go look for settings, trust records, caches
    // and installed plugins. `HOME` and `XDG_CONFIG_HOME` carry code.
    "XDG_CACHE_HOME",
    "XDG_CONFIG_DIRS",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    // The same places on Windows.
    "APPDATA",
    "LOCALAPPDATA",
    "PROGRAMDATA",
    "USERPROFILE",
    // Which server their downloads go through, and which certificate
    // authorities can vouch for it.
    "ALL_PROXY",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "NIX_SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "SSL_CERT_FILE",
    // The same for Git and curl, which mise, Go and their plugins fetch with.
    "CURL_CA_BUNDLE",
    "CURL_HOME",
    "GIT_SSL_CAINFO",
    "GIT_SSL_CAPATH",
    "GIT_SSL_NO_VERIFY",
    // Nix settings, such as caches and their keys, inline or by file. jdix
    // reads the first three too.
    "NIX_CONFIG",
    "NIX_CONF_DIR",
    "NIX_USER_CONF_FILES",
    "NIX_CONFIG_HOME",
    // Which store or daemon Nix uses, and where it keeps its records.
    "NIX_CACHE_HOME",
    "NIX_DAEMON_SOCKET_PATH",
    "NIX_REMOTE",
    "NIX_STATE_DIR",
    "NIX_STATE_HOME",
    // Nix uses it as `NIX_STORE_DIR`. See [steers] for the usual store.
    "NIX_STORE",
    "NIX_STORE_DIR",
    // A program and SSH options that Nix's own commands start with.
    "NIX_BUILD_SHELL",
    "NIX_SSHOPTS",
    // Servers that mise gets crates, rustup, Rust and Node from.
    "CARGO_REGISTRY_INDEX",
    "NODE_BUILD_MIRROR_URL",
    "RUSTUP_DIST_SERVER",
    "RUSTUP_UPDATE_ROOT",
    // npm packages that mise installs with every Node, and other version
    // managers' directories whose tools it takes over.
    "NODE_DEFAULT_PACKAGES_FILE",
    "NODENV_ROOT",
    "NVM_DIR",
    "PYENV_ROOT",
    // Go's settings file.
    "GOENV",
    // Which servers learn a module's name. jdix is to follow these too.
    "GONOPROXY",
    "GOPRIVATE",
    "GOPROXY",
    // Whether Go checks a module against the public checksum database, and
    // over which connections and tools it may fetch one.
    "GOINSECURE",
    "GONOSUMDB",
    "GOSUMDB",
    "GOVCS",
    "GIT_ALLOW_PROTOCOL",
    // Commands that Go runs for credentials, its cache and package lists.
    "GOAUTH",
    "GOCACHEPROG",
    "GOPACKAGESDRIVER",
    // Options for every Go command. They can name a program to run. See
    // [steers] for the ones that don't.
    "GOFLAGS",
];

/// Signs of an AI coding agent, which jdix and mise read to tell it from a
/// person. An agent gets no question, and what it runs is no yes, so a project
/// must not hide it. These steer as [STEERING] does. A test in `jdix-ui`, which
/// looks for the agent, fails if one is missing. It also reads `PAGER`, `PS1`
/// and `PROMPT_COMMAND`, which carry code.
pub const AGENT_SIGNS: &[&str] = &[
    "AGENT_CONTEXT_OUT",
    "AGENT_DISPLAY_OUT",
    "AI_AGENT",
    "AMP_CURRENT_THREAD_ID",
    "ANTIGRAVITY_AGENT",
    "AUGMENT_AGENT",
    "AWS_EXECUTION_ENV",
    "CLAUDECODE",
    "CLAUDE_CODE",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_CODE_IS_COWORK",
    "CLAUDE_CODE_SESSION_ID",
    "CLINE_ACTIVE",
    "CLINE_TASK_ID",
    "CODEBUDDY",
    "CODEBUDDY_PROJECT_DIR",
    "CODEBUDDY_SESSION_ID",
    "CODEX_CI",
    "CODEX_SANDBOX",
    "CODEX_SANDBOX_NETWORK_DISABLED",
    "CODEX_THREAD_ID",
    "COPILOT_AGENT",
    "COPILOT_AGENT_JOB_ID",
    "COPILOT_AGENT_SESSION_ID",
    "COPILOT_CLI",
    "CRUSH",
    "CURSOR_AGENT",
    "CURSOR_EXTENSION_HOST_ROLE",
    "CURSOR_SANDBOX",
    "CURSOR_TRACE_ID",
    "FIREBENDER_TERMINAL",
    "GEMINI_CLI",
    "GOOSE_TERMINAL",
    "GROK_AGENT",
    "IFLOW_CLI",
    "KIRO_AGENT_PATH",
    "OPENCODE",
    "OPENCODE_APP_INFO",
    "OPENCODE_BIN_PATH",
    "OPENCODE_CLIENT",
    "OPENCODE_MODES",
    "OPENCODE_PID",
    "OPENCODE_SERVER",
    "OZ_RUN_ID",
    "PI_CODING_AGENT",
    "QWEN_CODE",
    "REPLIT_MODE",
    "REPL_ID",
    "ROO_CODE_TASK_ID",
    "TRAE_AI_SHELL_ID",
    "VECLI_DIR",
    "VECLI_SANDBOX",
];

/// Name prefixes that steer jdix or mise: every setting of theirs has a
/// variable, among them the trust store, caches, keys and trusted paths.
pub const STEERING_PREFIXES: &[&str] = &["JDIX_", "MISE_", "__MISE_"];

/// Whether `name` steers jdix, mise, Nix or Go. See the module
/// documentation. With the value at hand, use [steers].
pub fn is_steering(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    STEERING.contains(&name.as_str())
        || AGENT_SIGNS.contains(&name.as_str())
        || STEERING_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

/// Whether `name` set to `value` steers jdix, mise, Nix or Go:
/// [is_steering], except for values known to do nothing:
///
/// - `GOFLAGS` with only ordinary build options. nixpkgs sets
///   `-mod=vendor -trimpath` for every Go package, so the shell of nearly
///   every such package has one.
/// - `NODE` and `JOB_URL` that don't name the CI service they are a sign of.
///   Projects set `NODE` to the path of their Node.
/// - `NIX_STORE` with `/nix/store`, as every build and shell of Nix has it.
///
/// `value` has to be the final one: a path put into it later can change the
/// answer.
pub fn steers(name: &str, value: &str) -> bool {
    // In lower case as `ci_info` compares it, where a Kelvin sign is a `k`.
    let contains = |part: &str| value.to_lowercase().contains(part);
    is_steering(name)
        && match name.to_ascii_uppercase().as_str() {
            "GOFLAGS" => !plain_go_flags(value),
            "NODE" => contains("heroku"),
            "JOB_URL" => contains("builds.sr.ht"),
            "NIX_STORE" => value != "/nix/store",
            _ => true,
        }
}

/// Whether every option in a `GOFLAGS` value is known to name no program,
/// file or server. A quoted option is never one of them.
fn plain_go_flags(value: &str) -> bool {
    value.split_ascii_whitespace().all(|flag| {
        let (name, _) = flag.split_once('=').unwrap_or((flag, ""));
        matches!(
            name,
            "-buildvcs"
                | "-count"
                | "-mod"
                | "-modcacherw"
                | "-p"
                | "-race"
                | "-tags"
                | "-timeout"
                | "-trimpath"
                | "-v"
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::is_code_bearing;

    /// Written out again, so that a name cannot leave the list unnoticed.
    const NAMES: &[&str] = &[
        "CI",
        "AC_APPCIRCLE",
        "AGOLA_REPOSITORY_URL",
        "APPCENTER_BUILD_ID",
        "APPVEYOR",
        "BAMBOO_PLANKEY",
        "BITBUCKET_COMMIT",
        "BITRISE_IO",
        "BUDDY_WORKSPACE_ID",
        "BUILDER_OUTPUT",
        "BUILDKITE",
        "BUILD_ID",
        "BUILD_NUMBER",
        "CF_BUILD_ID",
        "CIRCLECI",
        "CIRRUS_CI",
        "CI_NAME",
        "CI_XCODE_PROJECT",
        "CM_BUILD_ID",
        "CODEBUILD_BUILD_ARN",
        "CONTINUOUS_INTEGRATION",
        "DRONE",
        "DSARI",
        "EARTHLY_CI",
        "FLOWCI_JOB_BUILD_NUM",
        "GERRIT_PROJECT",
        "GITEA_ACTIONS",
        "GITHUB_ACTIONS",
        "GITLAB_CI",
        "GO_PIPELINE_LABEL",
        "HARNESS_BUILD_ID",
        "HUDSON_URL",
        "JENKINS_URL",
        "JOB_URL",
        "JX_CHART_REPOSITORY",
        "LAYERCI",
        "MAGNUM",
        "NETLIFY",
        "NEVERCODE",
        "NODE",
        "NOW_BUILDER",
        "PROW_JOB_ID",
        "RENDER",
        "RUN_ID",
        "SAILCI",
        "SCREWDRIVER",
        "SEMAPHORE",
        "STRIDER",
        "TASK_ID",
        "TEAMCITY_VERSION",
        "TF_BUILD",
        "TRAVIS",
        "VELA_BUILD_NUMBER",
        "VERCEL",
        "XCS",
        "XDG_CACHE_HOME",
        "XDG_CONFIG_DIRS",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
        "APPDATA",
        "LOCALAPPDATA",
        "PROGRAMDATA",
        "USERPROFILE",
        "ALL_PROXY",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "NO_PROXY",
        "NIX_SSL_CERT_FILE",
        "SSL_CERT_DIR",
        "SSL_CERT_FILE",
        "CURL_CA_BUNDLE",
        "CURL_HOME",
        "GIT_SSL_CAINFO",
        "GIT_SSL_CAPATH",
        "GIT_SSL_NO_VERIFY",
        "NIX_CONFIG",
        "NIX_CONF_DIR",
        "NIX_USER_CONF_FILES",
        "NIX_CONFIG_HOME",
        "NIX_CACHE_HOME",
        "NIX_DAEMON_SOCKET_PATH",
        "NIX_REMOTE",
        "NIX_STATE_DIR",
        "NIX_STATE_HOME",
        "NIX_STORE",
        "NIX_STORE_DIR",
        "NIX_BUILD_SHELL",
        "NIX_SSHOPTS",
        "CARGO_REGISTRY_INDEX",
        "NODE_BUILD_MIRROR_URL",
        "RUSTUP_DIST_SERVER",
        "RUSTUP_UPDATE_ROOT",
        "NODE_DEFAULT_PACKAGES_FILE",
        "NODENV_ROOT",
        "NVM_DIR",
        "PYENV_ROOT",
        "GOENV",
        "GONOPROXY",
        "GOPRIVATE",
        "GOPROXY",
        "GOINSECURE",
        "GONOSUMDB",
        "GOSUMDB",
        "GOVCS",
        "GIT_ALLOW_PROTOCOL",
        "GOAUTH",
        "GOCACHEPROG",
        "GOPACKAGESDRIVER",
        "GOFLAGS",
    ];

    #[test]
    fn every_name_steers_in_any_case() {
        assert_eq!(STEERING, NAMES);
        for name in NAMES {
            assert_eq!(*name, name.to_ascii_uppercase());
            assert!(is_steering(name), "{name}");
            assert!(is_steering(&name.to_ascii_lowercase()), "{name}");
            assert!(steers(name, "heroku builds.sr.ht"), "{name}");
        }
    }

    /// Whatever the value is: an empty one hides the agent.
    #[test]
    fn every_sign_of_an_agent_steers() {
        for name in AGENT_SIGNS {
            assert_eq!(*name, name.to_ascii_uppercase());
            assert!(!STEERING.contains(name), "{name}");
            for value in ["", "0", "x"] {
                assert!(steers(name, value), "{name}={value}");
                assert!(steers(&name.to_ascii_lowercase(), value), "{name}={value}");
            }
        }
    }

    #[test]
    fn prefixes_cover_every_setting() {
        for name in [
            "JDIX_TRUST_DIR",
            "JDIX_EXTRA_SUBSTITUTERS",
            "JDIX_ROOT",
            "Jdix_Later",
            "MISE_TRUSTED_CONFIG_PATHS",
            "MISE_YES",
            "__MISE_DIFF",
        ] {
            assert!(is_steering(name), "{name}");
        }
    }

    #[test]
    fn similar_names_and_ordinary_settings_do_not_steer() {
        for name in [
            "BUILD_NUMBERS",
            "MY_BUILD_ID",
            "CIRCLE",
            "CI_PROJECT_DIR",
            "GITHUB_TOKEN",
            "NODE_ENV",
            "RENDERER",
            "TASK_IDS",
            "MY_CI",
            "JDIX",
            "MISE",
            "MISERY",
            "_MISE_X",
            "MY_MISE_ENV",
            "XJDIX_ROOT",
            "GOPROXY_URL",
            "MY_GOPROXY",
            "NIX_CONFIGURE",
            "HTTPS_PROXY_PORT",
            // What every captured shell or many projects have.
            "GO111MODULE",
            "GOARCH",
            "GOCACHE",
            "GOMODCACHE",
            "GOOS",
            "GOPATH",
            "GOROOT",
            "GOTOOLCHAIN",
            "IN_NIX_SHELL",
            "NIX_BUILD_CORES",
            "NIX_CFLAGS_COMPILE",
            "NIX_PATH",
            "PATH",
            "XDG_DATA_DIRS",
        ] {
            assert!(!is_steering(name), "{name}");
            assert!(!steers(name, "x"), "{name}");
        }
    }

    #[test]
    fn only_another_nix_store_steers() {
        assert!(!steers("NIX_STORE", "/nix/store"));
        for value in ["", "/nix/store/", "/nix/store/../x", "/x"] {
            assert!(steers("NIX_STORE", value), "{value}");
        }
        assert!(steers("NIX_STORE_DIR", "/nix/store"));
    }

    #[test]
    fn some_ci_names_depend_on_the_value() {
        for (name, value) in [
            ("NODE", "/app/.heroku/node/bin/node"),
            ("node", "/app/.Heroku/node/bin/node"),
            ("NODE", "hero\u{212a}u"),
            ("JOB_URL", "https://builds.sr.ht/~x/job/1"),
        ] {
            assert!(steers(name, value), "{name}={value}");
        }
        for (name, value) in [
            ("NODE", "/s/bin/node"),
            ("NODE", ""),
            ("NODE", "builds.sr.ht"),
            ("JOB_URL", "https://example.com/job/1"),
            ("JOB_URL", "heroku"),
        ] {
            assert!(!steers(name, value), "{name}={value}");
        }
    }

    #[test]
    fn only_ordinary_go_flags_pass() {
        for value in [
            "",
            "-mod=vendor -trimpath",
            " -tags=a,b\n-v -buildvcs=false",
        ] {
            assert!(!steers("GOFLAGS", value), "{value}");
            assert!(!steers("goflags", value), "{value}");
        }
        for value in [
            "-toolexec=x",
            "-mod=vendor -toolexec=x",
            "-mod=vendor\t--toolexec=x",
            "'-mod=vendor'",
            "-ldflags=-extld=x",
            "-overlay=x.json",
            "-modfile=x.mod",
            "-insecure",
            "-exec=x",
            "-mod=vendor -exec=x",
            "-C=x",
            "-vettool=x",
            "-pkgdir=x",
            "-gccgoflags=x",
            "x",
        ] {
            assert!(steers("GOFLAGS", value), "{value}");
        }
        assert!(steers("GOPROXY", "-mod=vendor"));
    }

    #[test]
    fn the_lists_do_not_overlap() {
        for name in STEERING.iter().chain(AGENT_SIGNS).chain(STEERING_PREFIXES) {
            assert!(!is_code_bearing(name), "{name}");
        }
    }
}
