use crate::adapted_fhs_start as adapted;

const START: &str = include_str!("../../../jdix/tests/fhs/start.sh");

fn start() -> String {
    START.replace("@libc@", "/home/a/.local/share/jdix/r/1234-glibc-2.42-1")
}

/// `text` with a part replaced that it has once.
fn with(text: &str, from: &str, to: &str) -> String {
    assert_eq!(text.matches(from).count(), 1, "{from}");
    text.replace(from, to)
}

/// `text` without what is from `from` up to `to`.
fn without(text: &str, from: &str, to: &str) -> String {
    let (start, rest) = text.split_once(from).unwrap();
    let (_, end) = rest.split_once(to).unwrap();
    format!("{start}{to}{end}")
}

/// How releases since 24.05 bind what is in the package's `/etc`.
const LINKS: &str = r#"    if [[ -L $i ]]; then
      symlinks+=(--symlink "$i" "/etc$path")
    else
      ro_mounts+=(--ro-bind "$i" "/etc$path")
    fi
"#;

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

#[test]
fn both_lines_change_in_the_scripts_of_all_releases() {
    let start = start();
    check(&start, "--bind");
    // A hook.
    let hook = start.split_once('\n').unwrap().1;
    check(
        &with(hook, "container-init \"$@\"", "container-init "),
        "--bind",
    );
    // Up to 25.05.
    let read_only = with(&start, "  --bind /nix /nix\n", "  --ro-bind /nix /nix\n");
    check(&read_only, "--ro-bind");
    // `privateTmp`, and options of a package.
    let private = with(&start, "/etc )\n", "/etc /tmp)\n");
    let private = with(&private, "/nix /nix\n  \n", "/nix /nix\n  --tmpfs /tmp\n");
    let private = with(
        &private,
        "[@]}\"\n  \n",
        "[@]}\"\n  --bind /srv /home/a/x\n",
    );
    check(&private, "--bind");
    let quoted = with(
        &read_only,
        "/etc/static /etc/nix;",
        "'/etc/static' '/etc/nix';",
    );
    check(&quoted, "--ro-bind");
    // 23.05 and 23.11.
    let links = r#"  if [[ -e $i ]]; then
    symlinks+=(--symlink "/.host-etc/${i#/etc/}" "$i")
  fi
"#;
    let linked = r#"  if [[ -L $i ]]; then
    symlinks+=(--symlink "$(/r/x-coreutils/bin/readlink "$i")" "$i")
  else
    ro_mounts+=(--ro-bind-try "$i" "$i")
  fi
"#;
    let older = with(&quoted, links, linked);
    let older = with(
        &older,
        LINKS,
        "    ro_mounts+=(--ro-bind \"$i\" \"/etc$path\")\n",
    );
    let older = without(&older, "# propagate", "# link selected");
    check(&older, "--ro-bind");
    // After 25.11.
    let sets = with(
        &start,
        "# link selected",
        "declare -A etc_ignored_set\nfor ign in \"${etc_ignored[@]}\"; do\n  \
         etc_ignored_set[$ign]=1\ndone\n\n# link selected",
    );
    let sets = with(
        &sets,
        r#"[[ "${etc_ignored[@]}" =~ "$i" ]]"#,
        r#"[[ -n "${etc_ignored_set[$i]:-}" ]]"#,
    );
    let sets = with(
        &sets,
        "declare -a auto_mounts",
        "declare -A ignored_set\nfor ign in \"${ignored[@]}\"; do\n  \
         ignored_set[$ign]=1\ndone\n\ndeclare -a auto_mounts",
    );
    let sets = with(
        &sets,
        r#"[[ ! "${ignored[@]}" =~ "$dir" ]]"#,
        r#"[[ -z "${ignored_set[$dir]:-}" ]]"#,
    );
    check(&sets, "--bind");
    // The `extraPreBwrapCmds` of zoom-us.
    let more = with(
        &start,
        "etc_ignored=()\n",
        "etc_ignored=()\n\nunset QT_PLUGIN_PATH\n",
    );
    check(&more, "--bind");
    // 22.11 has no `/etc` of its own, and other names.
    let old = with(
        &read_only,
        "ignored=(/nix /dev /proc /etc )\n",
        "blacklist=(/nix /dev /proc /etc)\n",
    );
    let old = old.replace("ignored", "blacklist");
    let old = without(&old, "# propagate", "declare -a auto_mounts");
    let old = with(&old, "etc_blacklist=()\n", "");
    let old = with(&old, "    etc_blacklist+=(\"/etc$path\")\n", "");
    let old = with(
        &old,
        LINKS,
        "    ro_mounts+=(--ro-bind \"$i\" \"/etc$path\")\n",
    );
    let old = with(&old, "  --tmpfs /etc \\\n", "");
    let bound =
        "  --ro-bind-try $(/r/x-coreutils/bin/readlink -m /etc/hosts) /etc/hosts\n  \"${ro_";
    let old = with(&old, "  \"${ro_", bound);
    check(&old, "--ro-bind");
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
        "--bind \"$HOME\"/a /a",
        "--bind ~/a /a",
        "--bind /a* /a",
        "--bind /a /a \\",
        "--bind /a /a # a",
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
    let libc = "/home/a/.local/share/jdix/r/1234-glibc-2.42-1";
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
            format!("  --tmpfs {libc}/../../etc \\\n"),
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
            "in /etc/static /etc/nix;",
            "in /etc/static /srv/nix;".into(),
        ),
        ("in /etc/static /etc/nix;", "in /etc/static /etc/*;".into()),
        (
            "in /etc/static /etc/nix;",
            "in /etc/static '/srv/nix';".into(),
        ),
        (
            "in /etc/static /etc/nix;",
            "in /etc/static '/etc/nix;".into(),
        ),
        // Another command than the one that was looked at.
        (
            "exec \"${cmd[@]}\"\n",
            "cmd+=(a)\nexec \"${cmd[@]}\"\n".into(),
        ),
        ("exec \"${cmd[@]}\"\n", "exec \"${cmd[@]:3}\"\n".into()),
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
