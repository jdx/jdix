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

/// What fills the lists that are bound, as the lines of the script in their order, without
/// comments, blank lines and indentation. `%` is a path. Each part has the forms of all
/// releases of nixpkgs since 22.11, and an empty one if some don't have it. Nothing else may
/// fill the lists, as the host's directories then hide it no more.
const LISTS: [&[&str]; 6] = [
    &[r#"for i in %/*; do
path="/${i##*/}"
if [[ $path == '/etc' ]]; then
:
elif [[ -L $i ]]; then
symlinks+=(--symlink "$(%/bin/readlink "$i")" "$path")
ignored+=("$path")
else
ro_mounts+=(--ro-bind "$i" "$path")
ignored+=("$path")
fi
done"#],
    &[
        r#"if [[ -d %/etc ]]; then
for i in %/etc/*; do
path="/${i##*/}"
if [[ $path == '/fonts' || $path == '/ssl' ]]; then
continue
fi
if [[ -L $i ]]; then
symlinks+=(--symlink "$i" "/etc$path")
else
ro_mounts+=(--ro-bind "$i" "/etc$path")
fi
etc_ignored+=("/etc$path")
done
fi"#,
        r#"if [[ -d %/etc ]]; then
for i in %/etc/*; do
path="/${i##*/}"
if [[ $path == '/fonts' || $path == '/ssl' ]]; then
continue
fi
ro_mounts+=(--ro-bind "$i" "/etc$path")
etc_ignored+=("/etc$path")
done
fi"#,
        r#"if [[ -d %/etc ]]; then
for i in %/etc/*; do
path="/${i##*/}"
if [[ $path == '/fonts' || $path == '/ssl' ]]; then
continue
fi
ro_mounts+=(--ro-bind "$i" "/etc$path")
done
fi"#,
    ],
    &[
        r#"if [[ -e /.host-etc ]]; then
ro_mounts+=(--ro-bind /.host-etc /.host-etc)
else
ro_mounts+=(--ro-bind /etc /.host-etc)
fi"#,
        "",
    ],
    // Its first line is [is_etc_loop].
    &[
        r#"if [[ "${etc_ignored[@]}" =~ "$i" ]]; then
continue
fi
if [[ -e $i ]]; then
symlinks+=(--symlink "/.host-etc/${i#/etc/}" "$i")
fi
done"#,
        r#"if [[ -n "${etc_ignored_set[$i]:-}" ]]; then
continue
fi
if [[ -e $i ]]; then
symlinks+=(--symlink "/.host-etc/${i#/etc/}" "$i")
fi
done"#,
        r#"if [[ "${etc_ignored[@]}" =~ "$i" ]]; then
continue
fi
if [[ -L $i ]]; then
symlinks+=(--symlink "$(%/bin/readlink "$i")" "$i")
else
ro_mounts+=(--ro-bind-try "$i" "$i")
fi
done"#,
        "",
    ],
    &[
        r#"declare -A ignored_set
for ign in "${ignored[@]}"; do
ignored_set[$ign]=1
done"#,
        "",
    ],
    &[
        r#"declare -a auto_mounts
for dir in /*; do
if [[ -d "$dir" ]] && [[ ! "${ignored[@]}" =~ "$dir" ]]; then
auto_mounts+=(--bind "$dir" "$dir")
fi
done"#,
        r#"declare -a auto_mounts
for dir in /*; do
if [[ -d "$dir" ]] && [[ -z "${ignored_set[$dir]:-}" ]]; then
auto_mounts+=(--bind "$dir" "$dir")
fi
done"#,
    ],
];

const ETC_SET: &str = r#"declare -A etc_ignored_set
for ign in "${etc_ignored[@]}"; do
etc_ignored_set[$ign]=1
done"#;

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
    if text.len() as u64 > MOST {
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
    let after = &text[end + host.len()..];
    let known = is_call(before) && fills(before) && is_known(between) && runs(after);
    // An empty directory there must not hide the host's, which used to come later.
    let hides = between
        .lines()
        .any(|line| option_of(line) == "--tmpfs /tmp");
    let left_out = "ignored=(/nix /dev /proc /etc /tmp)";
    if !known || hides && !before.lines().any(|line| line.trim() == left_out) {
        return None;
    }
    let new = format!("{before}{HOST} {option}-try /nix /nix\n{between}{after}");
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

/// Whether `before` fills the lists as [LISTS] says, and nothing else in it does.
fn fills(before: &str) -> bool {
    // Called so in nixpkgs 22.11.
    let before = match before.contains("blacklist=(") {
        true => before.replace("blacklist", "ignored"),
        false => before.to_owned(),
    };
    let lines: Vec<_> = (before.lines().map(str::trim))
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect();
    let start = lines.iter().position(|line| {
        let left_out = line.strip_prefix("ignored=(/nix /dev /proc /etc");
        left_out.is_some_and(|rest| [")", " )", " /tmp)"].contains(&rest))
    });
    let Some(start) = start else { return false };
    let mut rest = &lines[start + 1..];
    if !take(&mut rest, "ro_mounts=()\nsymlinks=()") {
        return false;
    }
    take(&mut rest, "etc_ignored=()");
    // `extraPreBwrapCmds`.
    let first = LISTS[0][0].lines().next().unwrap_or_default();
    let loops = rest.iter().position(|line| is_line(line, first));
    let Some(loops) = loops else { return false };
    let extra = &rest[..loops];
    rest = &rest[loops..];
    for (at, forms) in LISTS.iter().enumerate() {
        if at == 3 {
            take(&mut rest, ETC_SET);
            match rest.split_first() {
                Some((line, after)) if is_etc_loop(line) => rest = after,
                _ => continue,
            }
        }
        if !forms.iter().any(|form| take(&mut rest, form)) {
            return false;
        }
    }
    // Then come `x11_args` and the first lines of the command.
    let end = rest.iter().position(|line| *line == "cmd=(");
    let others = end.map(|end| lines[..start].iter().chain(extra).chain(&rest[..end]));
    others.is_some_and(|mut others| !others.any(|line| names_a_list(line)))
}

/// Whether `line` can change what [fills] and [is_call] looked at.
fn names_a_list(line: &str) -> bool {
    ["ro_mounts", "symlinks", "ignored", "auto_mounts"]
        .iter()
        .any(|name| line.contains(name))
        || names_the_command(line)
}

fn names_the_command(line: &str) -> bool {
    line.starts_with("cmd") || line.contains("${cmd") || line.contains(" cmd")
}

/// Whether what follows [HOST] leaves the lists alone and runs the command as it is.
fn runs(after: &str) -> bool {
    after
        .lines()
        .map(str::trim)
        .all(|line| line.starts_with('#') || line == r#"exec "${cmd[@]}""# || !names_a_list(line))
}

/// Remove the lines of `form` from the start of `lines`, if they are there.
fn take(lines: &mut &[&str], form: &str) -> bool {
    let count = form.lines().count();
    let same = lines.len() >= count
        && (lines.iter().zip(form.lines())).all(|(line, form)| is_line(line, form));
    if same {
        *lines = &lines[count..];
    }
    same
}

/// Whether `line` is `form`, where a `%` stands for the path of a package.
fn is_line(line: &str, form: &str) -> bool {
    match form.split_once('%') {
        Some((start, end)) => (line.strip_prefix(start))
            .and_then(|line| line.strip_suffix(end))
            .is_some_and(|path| path.starts_with('/') && is_path(path)),
        None => line == form,
    }
}

/// Whether `line` starts the loop through the files in `/etc` that come from the host.
fn is_etc_loop(line: &str) -> bool {
    let files = line.strip_prefix("for i in ");
    let files = files.and_then(|files| files.strip_suffix("; do"));
    files.is_some_and(|files| {
        files.split(' ').all(|file| {
            // Up to nixpkgs 24.05, all are quoted.
            let quoted = file.strip_prefix('\'');
            let file = quoted.map_or(Some(file), |file| file.strip_suffix('\''));
            file.is_some_and(|file| file.starts_with("/etc/") && is_path(file))
        })
    })
}

/// Whether `between` only has what the script puts into C libraries and `/etc`.
fn is_known(between: &str) -> bool {
    between.lines().all(|line| {
        let line = option_of(line);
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

/// A line of the command without its indentation and the end of a continued one.
fn option_of(line: &str) -> &str {
    let line = line.trim();
    line.strip_suffix(" \\").unwrap_or(line)
}

/// Whether `path` is a plain word without a way up.
fn is_path(path: &str) -> bool {
    let plain = |c: char| c.is_alphanumeric() || "/._-+=?".contains(c);
    path.chars().all(plain) && !path.split('/').any(|name| name == "..")
}
