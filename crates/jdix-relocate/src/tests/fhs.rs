use super::*;
use crate::adapted_fhs_start;
use crate::fhs::SCRIPTS;

const START: &str = include_str!("../../../jdix/tests/fhs/start.sh");

/// The object that stands for all packages.
const LIBC: &str = "/home/a/.local/share/jdix/r/1234-glibc-2.42-1";

fn start() -> String {
    START.replace("@libc@", LIBC)
}

fn adapted(text: &str) -> Option<String> {
    adapted_fhs_start(text, &|path| path == LIBC)
}

/// `text` with a part replaced that it has once.
fn with(text: &str, from: &str, to: &str) -> String {
    assert_eq!(text.matches(from).count(), 1, "{from}");
    text.replace(from, to)
}

/// Only these two lines change, and the length doesn't.
fn check(text: &str, option: &str) {
    let new = adapted(text).unwrap_or_else(|| panic!("{text}"));
    assert_eq!(new.len(), text.len());
    let mut lines: Vec<_> = text.lines().map(str::to_owned).collect();
    let nix = lines
        .iter()
        .position(|line| *line == format!("  {option} /nix /nix"));
    let host = lines
        .iter()
        .position(|line| line == r#"  "${auto_mounts[@]}""#);
    lines[nix.unwrap()] = format!(r#""${{auto_mounts[@]}}" {option}-try /nix /nix"#);
    lines.remove(host.unwrap());
    assert_eq!(new.lines().collect::<Vec<_>>(), lines);
    assert_eq!(adapted(&new), None);
}

/// All scripts of nixpkgs with the C library at `libc`, as files and as hooks, with and
/// without each of the options.
fn scripts(libc: &str) -> Vec<String> {
    let mut all = Vec::new();
    for script in SCRIPTS {
        for options in 0..32 {
            let on = |option: u32| options & (1 << option) != 0;
            let conditions = [
                ("[script]", on(0)),
                ("[hook]", !on(0)),
                ("[privateTmp]", on(1)),
                ("[no privateTmp]", !on(1)),
                ("[32-bit]", on(2)),
            ];
            let mut text = script.to_owned();
            for (condition, holds) in conditions {
                let lines = text.split_inclusive('\n');
                let line = |line| match str::strip_prefix(line, condition) {
                    Some(line) if holds => line,
                    Some(_) => "",
                    None => line,
                };
                text = lines.map(line).collect();
            }
            let lines = text.split('\n').map(|line| {
                let option = line.strip_prefix("  [--");
                let option = option.and_then(|option| option.strip_suffix(']'));
                match option {
                    Some(option) if on(3) => format!("  --{option}"),
                    Some(_) => "  ".into(),
                    None => line.into(),
                }
            });
            let text = lines.collect::<Vec<_>>().join("\n");
            let (etc, args) = match on(4) {
                true => ("/etc/static /etc/ssl/certs", "  "),
                false => (
                    "'/etc/static' '/etc/ssl/certs'",
                    "  --setenv A b\n  --bind /srv /home/a/x",
                ),
            };
            let program = format!("{libc}/bin/demo-init");
            let text = text
                .replace("<extra>", if on(4) { "" } else { "unset QT_PLUGIN_PATH" })
                .replace("  <args>", args)
                .replace("<etc>", etc)
                .replace("<bind>", if on(4) { "--bind" } else { "--ro-bind" })
                .replace("<program>", &program);
            let packages = ["root", "coreutils", "bwrap", "glibc", "glibc32", "init"];
            let text =
                (packages.iter()).fold(text, |text, name| text.replace(&format!("<{name}>"), libc));
            all.push(text);
        }
    }
    all
}

#[test]
fn both_lines_change_in_the_scripts_of_all_releases() {
    check(&start(), "--bind");
    for script in scripts(LIBC) {
        let option = if script.contains("\n  --bind /nix /nix\n") {
            "--bind"
        } else {
            "--ro-bind"
        };
        check(&script, option);
    }
}

/// The shell takes these characters as part of a word or a name, wherever they are.
#[test]
fn a_script_with_one_more_character_or_line_stays() {
    // One of each release, as a file, with two lines of `extraBwrapArgs`.
    for script in scripts(LIBC).iter().skip(1).step_by(32) {
        check(script, "--ro-bind");
        let lines: Vec<_> = script.split('\n').collect();
        let changed = |at: usize, line: &[&str]| {
            let lines = [&lines[..at], line, &lines[at + 1..]].concat();
            adapted(&lines.join("\n"))
        };
        for (at, line) in lines.iter().enumerate() {
            for char in [
                "\r", "\t", "\u{b}", "\u{c}", "\0", "\u{85}", "\u{a0}", "\u{2028}",
            ] {
                for text in [format!("{line}{char}"), format!("{char}{line}")] {
                    assert_eq!(changed(at, &[&text]), None, "{line} with {char:?}");
                }
            }
            let is_arg = ["  --setenv A b", "  --bind /srv /home/a/x"].contains(line);
            assert_eq!(changed(at, &[]).is_some(), is_arg, "without {line}");
            assert_eq!(changed(at, &[line, line]).is_some(), is_arg, "twice {line}");
            assert_eq!(changed(at, &[line, "# x"]), None, "a comment after {line}");
        }
    }
}

/// Another name for a list, also if a comment has the one of nixpkgs 22.11.
#[test]
fn a_script_with_names_of_two_releases_stays() {
    for script in scripts(LIBC) {
        let (from, to) = match script.contains("blacklist") {
            true => ("blacklist", "ignored"),
            false => ("ignored", "blacklist"),
        };
        for (at, _) in script.match_indices(from) {
            let (start, end) = (&script[..at], &script[at + from.len()..]);
            let mixed = format!("{start}{to}{end}");
            assert_eq!(adapted(&mixed), None, "{mixed}");
            let comment = "\nro_mounts=()\n";
            let mixed = with(&mixed, comment, &format!("\n# {to}=({comment}"));
            assert_eq!(adapted(&mixed), None, "{mixed}");
        }
    }
}

/// Only an object that jdix relocated, and only if the shell takes its path as it is.
#[test]
fn a_script_with_another_path_stays() {
    let script = |libc: &str, object: &str| {
        let script = START.replace("@libc@", libc);
        adapted_fhs_start(&script, &|path| path == object)
    };
    assert!(script(LIBC, LIBC).is_some());
    for libc in [
        "/home/a/x-glibc-y",
        "/home/a/.local/share/jdix/r/x/1234-glibc-2.42-1",
        "/home/a/.local/share/jdix/r/../r/1234-glibc-2.42-1",
        "/home/a/.local/share/jdix/r//1234-glibc-2.42-1",
        "/home/a/.local/share/jdix/r/1234-glibc-2.42-1x",
        "/home/a/.local/share/jdix/r",
        "",
    ] {
        assert_eq!(script(libc, LIBC), None, "{libc}");
        // It is not enough if only the C library is another one.
        let mixed = start().replace(&format!("{LIBC}/etc \\"), &format!("{libc}/etc \\"));
        assert_eq!(adapted(&mixed), None, "{libc}");
    }
    for libc in [
        // Not the C library.
        "/r/1234-demo-1",
        "/r/1234-x-glibc-1",
        // Valid in a store path, but not for this.
        "/r/1234-glibc-1?",
        "/r/1234-glibc=1",
        "/r/1234-glibc-é",
        "/r /1234-glibc-1",
        "/r*/1234-glibc-1",
        "/r?/1234-glibc-1",
        "/$r/1234-glibc-1",
    ] {
        assert_eq!(script(libc, libc), None, "{libc}");
    }
    assert!(script("/home/é/1234-glibc-1", "/home/é/1234-glibc-1").is_some());
    let start = start();
    let other = "/home/a/.local/share/jdix/r/5678-other";
    let both = |text: &str| adapted_fhs_start(text, &|path| [LIBC, other].contains(&path));
    for (from, to) in [
        // Two packages where the script has one.
        (format!("{LIBC}/etc/*"), format!("{other}/etc/*")),
        (
            format!("{LIBC}/etc/ld.so.conf"),
            format!("{other}/etc/ld.so.conf"),
        ),
        // A way up, which would be another file.
        (format!("{LIBC}/bin/bwrap"), format!("{LIBC}/../bin/bwrap")),
        (
            format!("{LIBC}/container-init"),
            format!("{LIBC}/../../container-init"),
        ),
        (format!("{LIBC}/bin/sh"), format!("{LIBC}/../bin/sh")),
        // The shell looks for files with such a name.
        ("container-init".into(), "container-ini?".into()),
        ("container-init".into(), "container-ini*".into()),
        ("container-init".into(), "container-[i]nit".into()),
        ("container-init".into(), "container=init".into()),
    ] {
        assert_eq!(both(&with(&start, &from, &to)), None, "{to}");
    }
}

/// [adapted] for a file wants its first line, as relocation does.
#[test]
fn only_a_script_is_an_old_file() {
    let dir = private();
    let path = dir.path().join("demo-bwrap");
    let is_old = |text: &str| {
        fs::write(&path, text).unwrap();
        crate::is_old_fhs_start(&path, &|path| path == LIBC)
    };
    for script in scripts(LIBC) {
        assert_eq!(is_old(&script), script.starts_with("#!"));
        assert!(!is_old(&adapted(&script).unwrap()));
    }
    // Without a store path, there is nothing to relocate.
    assert!(!is_old(&START.replace("@libc@", "")));
    assert!(!is_old(&START.replace("@libc@", "/usr")));
}

/// No list of words finds all of these, so only known text may be there.
#[test]
fn text_of_a_package_that_the_shell_evaluates_stays() {
    let start = start();
    let mount = "--ro-bind /srv /home/a/x";
    let code = [
        &*format!("r=ro_; s=mounts; declare -n x=\"$r$s\"\nx+=({mount})"),
        &format!("eval \"$(echo cm_mounts | tr cm ro)+=({mount})\""),
        "source /home/a/mounts",
        ". /home/a/mounts",
        "r=ro_\nprintf -v \"${r}mounts[0]\" %s --clearenv",
        "r=ro_\nread -ra \"${r}mounts\" <<<\"--clearenv\"",
        "exec() { command exec /bin/other; }",
        "trap 'x' DEBUG",
        "shopt -s extdebug",
        "alias for=true",
        "set -e",
        "export A=1",
        "unset QT_PLUGIN_PATH; x=1",
        "unset QT_PLUGIN_PATH\nunset QT_PLUGIN_PATH",
        "cat <<EOF",
        "if true; then",
    ];
    for code in code {
        for (before, after) in [
            // Around the script, as in a hook.
            ("ignored=(/nix", "ignored=(/nix"),
            // `extraPreBwrapCmds`.
            ("etc_ignored=()\n", "\n# loop through all"),
            // Nothing of a package is here.
            ("declare -a auto_mounts\n", "declare -a auto_mounts\n"),
            ("cmd=(\n", "cmd=(\n"),
            ("exec \"${cmd[@]}\"\n", "exec \"${cmd[@]}\"\n"),
        ] {
            let text = match before == after {
                true => with(&start, before, &format!("{code}\n{before}")),
                false => with(&start, before, &format!("{before}{code}\n")),
            };
            assert_eq!(adapted(&text), None, "{code} at {before}");
        }
        let after = format!("{start}{code}\n");
        assert_eq!(adapted(&after), None, "{code} at the end");
    }
    // `extraBwrapArgs`.
    let args = "  \"${x11_args[@]}\"\n  \n";
    let new = |arg: &str| {
        adapted(&with(
            &start,
            args,
            &format!("  \"${{x11_args[@]}}\"\n  {arg}\n"),
        ))
    };
    for arg in [
        "--bind-try /etc/nixos/ /etc/nixos/",
        "--setenv QT_QPA_PLATFORM xcb\n  --tmpfs /opt/todesk",
    ] {
        assert!(new(arg).is_some(), "{arg}");
    }
    for arg in [
        ")\ncmd+=(--clearenv",
        ") cmd=(/bin/other",
        "$(echo --clearenv)",
        "`echo --clearenv`",
        "\"${cmd:=x}\"",
        "$((cmd=1))",
        "--bind $HOME/a /a",
        "--bind /a /a$",
        "--bind \"$HOME\"/a /a",
        "--bind ~/a /a",
        "--bind /a* /a",
        "--bind /a /a \\",
        "--bind /a /a # a",
        "--bind /nix /nix",
        "--ro-bind /nix /nix",
        "<(x)",
        "'",
    ] {
        assert_eq!(new(arg), None, "{arg}");
    }
    // `runScript`, and the first line.
    for (from, to) in [
        ("container-init \"$@\"", "container-init; x \"$@\""),
        ("container-init \"$@\"", "container-init \"$@\" $(x)"),
        ("/bin/sh\n", "/bin/sh -x\n"),
    ] {
        assert_eq!(adapted(&with(&start, from, to)), None, "{to}");
    }
}

#[test]
fn any_other_script_stays() {
    let start = start();
    let changed = [
        // Twice, or in another order.
        (
            "exec \"${cmd[@]}\"\n",
            "exec \"${cmd[@]}\"\n  --bind /nix /nix\n".to_owned(),
        ),
        (
            "  \"${symlinks[@]}\"\n",
            "  \"${symlinks[@]}\"\n  \"${auto_mounts[@]}\"\n".into(),
        ),
        (
            "  --proc /proc\n",
            "  --proc /proc\n  \"${auto_mounts[@]}\"\n".into(),
        ),
        ("  \"${auto_mounts[@]}\"\n", String::new()),
        (
            "  --bind /nix /nix\n",
            "  --bind /nix /nix --ro-bind /a /b\n".into(),
        ),
        ("  --bind /nix /nix\n", "    --bind /nix /nix\n".into()),
        // The host's directories used to hide these.
        (
            "  --tmpfs /etc \\\n",
            "  --tmpfs /etc \\\n  --bind /srv /home/a \\\n".into(),
        ),
        ("  --tmpfs /etc \\\n", "  --tmpfs /home/a/etc \\\n".into()),
        (
            "  --tmpfs /etc \\\n",
            format!("  --tmpfs {LIBC}/../../etc \\\n"),
        ),
        (
            "ro_mounts=()\n",
            "ro_mounts=(--ro-bind /srv /home/a/x)\n".into(),
        ),
        (
            "etc_ignored=()\n",
            "etc_ignored=()\nsymlinks+=(--symlink a /home/a/x)\n".into(),
        ),
        (
            "etc_ignored=()\n",
            "etc_ignored=()\nauto_mounts+=(--bind /srv /usr)\n".into(),
        ),
        // Also if they look like the script's own.
        (
            "etc_ignored=()\n",
            "etc_ignored=()\ni=/srv path=/home/a/x\nro_mounts+=(--ro-bind \"$i\" \"$path\")\n"
                .into(),
        ),
        (
            "cmd=(\n",
            "i=/srv path=/home/a/x\nro_mounts+=(--ro-bind \"$i\" \"$path\")\ncmd=(\n".into(),
        ),
        (
            "etc_ignored=()\n",
            "etc_ignored=()\nignored+=(/srv)\n".into(),
        ),
        // Other directories of the host.
        (r#"[[ ! "${ignored[@]}" =~ "$dir" ]]"#, "true".into()),
        (
            "in /etc/static /etc/nix /etc/shells ",
            "in /etc/static /srv/nix ".into(),
        ),
        (
            "in /etc/static /etc/nix /etc/shells ",
            "in /etc/static /etc/../srv/nix ".into(),
        ),
        (
            "in /etc/static /etc/nix /etc/shells ",
            "in /etc/static /etc/.. ".into(),
        ),
        (
            "in /etc/static /etc/nix /etc/shells ",
            "in /etc/static /etc/* ".into(),
        ),
        (
            "in /etc/static /etc/nix /etc/shells ",
            "in /etc/static '/srv/nix' ".into(),
        ),
        (
            "in /etc/static /etc/nix /etc/shells ",
            "in /etc/static '/etc/nix ".into(),
        ),
        // Another command than the one that was looked at.
        (
            "exec \"${cmd[@]}\"\n",
            "cmd+=(a)\nexec \"${cmd[@]}\"\n".into(),
        ),
        ("exec \"${cmd[@]}\"\n", "exec \"${cmd[@]:3}\"\n".into()),
        ("cmd=(\n", "cmd=(\n  --clearenv\n)\ncmd=(\n".into()),
        // The host's `/tmp` would be hidden.
        ("/nix /nix\n  \n", "/nix /nix\n  --tmpfs /tmp\n".into()),
        ("/nix /nix\n  \n", "/nix /nix\n    --tmpfs /tmp\n".into()),
        ("/nix /nix\n  \n", "/nix /nix\n  --tmpfs /tmp \\\n".into()),
        // Too long for [is_old] too.
        ("exec \"", format!("#{}\nexec \"", "x".repeat(1 << 20))),
        ("/etc )\n", "/etc /home)\n".into()),
        ("/etc )\n", ")\n".into()),
        ("for dir in /*; do\n", "for dir in /* /home/*; do\n".into()),
        ("  --proc /proc\n", "  --proc /proc\n  --share-net\n".into()),
        ("/bin/bwrap\n", "/bin/bwrap --cap-add ALL\n".into()),
    ];
    for (from, to) in changed {
        let text = with(&start, from, &to);
        assert_eq!(adapted(&text), None, "{to}");
    }
    assert_eq!(adapted(""), None);
}
