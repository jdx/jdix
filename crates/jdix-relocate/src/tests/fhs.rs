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
    // 22.11 has no `/etc` of its own, and other names.
    let old = with(
        &read_only,
        "ignored=(/nix /dev /proc /etc )\n",
        "blacklist=(/nix /dev /proc /etc)\n",
    );
    let old = old.replace("ignored", "blacklist");
    let old = with(&old, "  --tmpfs /etc \\\n", "");
    let bound =
        "  --ro-bind-try $(/r/x-coreutils/bin/readlink -m /etc/hosts) /etc/hosts\n  \"${ro_";
    let old = with(&old, "  \"${ro_", bound);
    check(&old, "--ro-bind");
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
        // The host's `/tmp` would be hidden.
        ("/nix /nix\n  \n", "/nix /nix\n  --tmpfs /tmp\n".into()),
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
