//! The start script of nixpkgs' `buildFHSEnv`.
//!
//! It runs Bubblewrap with a new root directory, and two lines of it only work if the
//! store is in `/nix`: one binds `/nix`, which a host without Nix doesn't have, and a later
//! one binds the host's top directories over what was put into the C library of the store.
//! The store of jdix is below one of those directories. [adapt] binds them first and
//! makes `/nix` optional, in place and without a change of length.

use std::path::Path;

/// Much more than any of these scripts.
const MOST: u64 = 1 << 20;

/// The host's directories, bound by the script's loop. `/nix` is never one of them.
const HOST: &str = "\"${auto_mounts[@]}\"";

/// Lines that fill what is bound between the two that change. Nothing else may, as the
/// host's directories then hide it no more.
const FILLS: [&str; 9] = [
    r#"ro_mounts=()"#,
    r#"symlinks=()"#,
    r#"ro_mounts+=(--ro-bind "$i" "$path")"#,
    r#"ro_mounts+=(--ro-bind "$i" "/etc$path")"#,
    r#"ro_mounts+=(--ro-bind-try "$i" "$i")"#,
    r#"ro_mounts+=(--ro-bind /.host-etc /.host-etc)"#,
    r#"ro_mounts+=(--ro-bind /etc /.host-etc)"#,
    r#"symlinks+=(--symlink "$i" "/etc$path")"#,
    r#"symlinks+=(--symlink "/.host-etc/${i#/etc/}" "$i")"#,
];

/// Change the two lines if `text` has exactly the script's call of Bubblewrap, and return
/// whether it does. Anything else stays as it is.
pub(crate) fn adapt(text: &mut [u8]) -> bool {
    let Some(new) = std::str::from_utf8(text).ok().and_then(adapted) else {
        return false;
    };
    text.copy_from_slice(new.as_bytes());
    true
}

/// Whether the file at `path` is a relocated start script that [adapt] would change, as
/// jdix 1.8.1 and earlier wrote them. This version writes other bytes for it with the same
/// [crate::TRANSFORM_VERSION], so whoever reuses files without comparing them has to ask.
pub fn is_old(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|meta| meta.is_file() && meta.len() <= MOST)
        && std::fs::read_to_string(path)
            .is_ok_and(|text| text.starts_with("#!") && adapted(&text).is_some())
}

/// [adapt] of a text that is not in a file, such as the hook of a development shell. None
/// if there is nothing to change.
pub fn adapted(text: &str) -> Option<String> {
    // Tests make what an earlier version leaves behind.
    #[cfg(debug_assertions)]
    if std::env::var_os("JDIX_TEST_OLD_FHS_START").is_some() {
        return None;
    }
    let host = format!("  {HOST}\n");
    let (at, option) = ["--bind", "--ro-bind"]
        .into_iter()
        .filter_map(|option| {
            Some((
                once(text, &format!("\n  {option} /nix /nix\n"))? + 1,
                option,
            ))
        })
        .next()?;
    let end = once(text, &format!("\n{host}"))? + 1;
    let nix = format!("  {option} /nix /nix\n");
    let between = text.get(at + nix.len()..end)?;
    let before = &text[..at];
    let known = is_call(before) && binds_the_host(before) && fills(text) && is_known(between);
    // An empty directory there must not hide the host's, which used to come later.
    let hides = between.lines().any(|line| line == "  --tmpfs /tmp");
    let left_out = "ignored=(/nix /dev /proc /etc /tmp)";
    if !known || hides && !before.lines().any(|line| line.trim() == left_out) {
        return None;
    }
    let new = format!(
        "{before}{HOST} {option}-try /nix /nix\n{between}{}",
        &text[end + host.len()..]
    );
    (new.len() == text.len()).then_some(new)
}

/// Where `part` is in `text`, if it is there once.
fn once(text: &str, part: &str) -> Option<usize> {
    let at = text.find(part)?;
    (text.rfind(part) == Some(at)).then_some(at)
}

/// Whether `before` ends in the script's first options for Bubblewrap.
fn is_call(before: &str) -> bool {
    let Some(at) = before.rfind("\ncmd=(\n") else {
        return false;
    };
    let mut lines = before[at + "\ncmd=(\n".len()..].lines();
    let program = lines.next().is_some_and(|line| {
        let path = line.strip_prefix("  /").unwrap_or_default();
        path.ends_with("/bin/bwrap") && is_path(path)
    });
    program
        && lines.next() == Some("  --dev-bind /dev /dev")
        && lines.next() == Some("  --proc /proc")
        && lines.all(|line| {
            let line = line.trim();
            line.is_empty()
                || line == r#"--chdir "$(pwd)""#
                || line == "--die-with-parent"
                || line.strip_prefix("--unshare-").is_some_and(|what| {
                    ["user", "ipc", "pid", "net", "uts", "cgroup"].contains(&what)
                })
        })
}

/// Whether the loop of the script fills [HOST], and nothing else does.
fn binds_the_host(before: &str) -> bool {
    let lines = || before.lines().map(str::trim);
    // Called `blacklist` in nixpkgs 22.11.
    let ignored = lines()
        .filter_map(|line| line.split_once("=(/nix /dev /proc /etc"))
        .collect::<Vec<_>>();
    let ignored = matches!(
        ignored[..],
        [("ignored" | "blacklist", ")" | " )" | " /tmp)")]
    );
    let named: Vec<_> = lines()
        .filter(|line| line.contains("auto_mounts"))
        .collect();
    ignored
        && named
            == [
                "declare -a auto_mounts",
                r#"auto_mounts+=(--bind "$dir" "$dir")"#,
            ]
        && lines().filter(|line| *line == "for dir in /*; do").count() == 1
}

/// Whether only the script itself fills the other lists.
fn fills(text: &str) -> bool {
    text.lines().map(str::trim).all(|line| {
        let named = ["ro_mounts", "symlinks"]
            .iter()
            .any(|name| line.contains(name));
        !named
            || FILLS.contains(&line)
            || [r#""${ro_mounts[@]}""#, r#""${symlinks[@]}""#].contains(&line)
            || line
                .strip_prefix(r#"symlinks+=(--symlink "$(/"#)
                .and_then(|rest| {
                    rest.strip_suffix(r#"/bin/readlink "$i")" "$path")"#)
                        .or_else(|| rest.strip_suffix(r#"/bin/readlink "$i")" "$i")"#))
                })
                .is_some_and(is_path)
    })
}

/// Whether `between` only has what the script puts into C libraries and `/etc`.
fn is_known(between: &str) -> bool {
    between.lines().all(|line| {
        let line = line.trim();
        let line = line.strip_suffix(" \\").unwrap_or(line);
        let words: Vec<_> = line.split(' ').collect();
        // Only in a package of the C library, never in a directory of the host.
        let libc = |path: &str, name: &str| {
            let package = path.strip_suffix(&format!("/etc{name}"));
            let name = package.and_then(|package| package.rsplit_once('/'));
            name.is_some_and(|(_, name)| name.contains("-glibc-"))
                && path.starts_with('/')
                && is_path(path)
        };
        match words[..] {
            [""] | [r#""${ro_mounts[@]}""#] | [r#""${symlinks[@]}""#] => true,
            ["--tmpfs", "/tmp" | "/etc"] => true,
            ["--tmpfs" | "--remount-ro", path] => libc(path, ""),
            ["--symlink", target, "/init"] => target.starts_with('/') && is_path(target),
            ["--symlink", "/etc/ld.so.conf", path] => libc(path, "/ld.so.conf"),
            ["--symlink", "/etc/ld.so.cache", path] => libc(path, "/ld.so.cache"),
            ["--ro-bind", from, path] => from == path && libc(path, "/rpc"),
            // nixpkgs 22.11: --ro-bind-try $(…/bin/readlink -m /etc/x) /etc/x
            ["--ro-bind-try", program, "-m", from, path] => {
                program.starts_with("$(/")
                    && program.ends_with("/bin/readlink")
                    && is_path(&program[2..])
                    && path.starts_with("/etc/")
                    && is_path(path)
                    && from.strip_suffix(')') == Some(path)
            }
            _ => line.starts_with('#'),
        }
    })
}

/// Whether `path` is a plain word without a way up.
fn is_path(path: &str) -> bool {
    let plain = |c: char| c.is_alphanumeric() || "/._-+=?".contains(c);
    path.chars().all(plain) && !path.split('/').any(|name| name == "..")
}
