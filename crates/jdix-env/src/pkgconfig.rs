//! A single pkg-config directory for one installed group.
//!
//! Installed `.pc` files name private library directories with `-L` but
//! carry no runtime search path. On Linux the dynamic loader then resolves
//! the library's soname from the host's directories, so a program linked
//! against a private library runs against the host copy, or fails to start.
//! The overlay adds `-Wl,-rpath,<dir>` for each `-L` directory of the
//! `Libs` field. Only links that ask pkg-config for that package get it. No
//! global linker or loader variable changes.

use jdix_core::PackageEnvironment;
use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// The directory beside the overlay that holds it until every file is copied.
pub const PARTIAL: &str = ".pkg-config-overlay.partial";
/// The largest `.pc` file the overlay copies.
const MAX_PC_FILE: u64 = 1 << 20;
/// The longest expanded variable or field. A longer one counts as undefined.
const MAX_VALUE: usize = 64 << 10;
/// The most expanded variable bytes kept for one file.
const MAX_VARS: usize = 1 << 20;

/// Write one pkg-config directory for an installed group at `dest`.
///
/// Every `.pc` file of `env.pkg_config_dirs` is copied once, the first of
/// each name in search order, as pkg-config itself would find them. `Libs`
/// gains `-Wl,-rpath,<dir>` for each absolute `-L` directory it names after
/// expanding the file's own variables. A `Libs` value with quotes or
/// backslashes, a directory that would need quoting, or a variable that is
/// undefined or too long adds no runtime path. `${pcfiledir}` becomes the
/// original directory, escaped as pkgconf does, so relative prefixes keep
/// resolving into the installed output. The copied files are otherwise
/// unchanged and remain readable by any pkg-config implementation. Builds
/// that read only `--libs-only-l` or `--libs-only-L` don't receive the
/// runtime path.
///
/// The runtime path is absolute, so the installed outputs must stay where
/// they are. Write the overlay after the outputs reach their final location.
///
/// `dest` must not be named `pkgconfig`. pkg-config and pkgconf with
/// `--define-prefix`, the default in some builds such as conda-forge's,
/// recompute `prefix` from the location of a file in a `pkgconfig`
/// directory and rewrite variables that started with the old value. In the
/// overlay that location is no installation prefix at all.
///
/// `dest` must not exist and its parent must. It is created only if every
/// `.pc` file found can be copied faithfully, so its presence means it
/// replaces the group's pkg-config directories. On success the directory
/// and its files are read-only, and the result has `dest` as its only
/// pkg-config directory. Otherwise `env` is returned unchanged and builds
/// see the original files without runtime paths: when there is no `.pc`
/// file, one is larger than 1 MiB, one is a symbolic link that resolves
/// outside `env.pkg_config_dirs` or not at all (a loop), or `${pcfiledir}` is used in a directory
/// whose path contains `$`, a backslash or a control character, which no
/// pkg-config implementation reads back the same. The overlay never copies
/// content from outside the group's pkg-config directories. Files are
/// written to [PARTIAL] beside `dest`, which must not exist either, and
/// moved to `dest` once all are copied, so `dest` only ever holds a
/// complete overlay. The partial directory is removed on error or fallback.
pub fn pkg_config_overlay(env: &PackageEnvironment, dest: &Path) -> io::Result<PackageEnvironment> {
    let dirs = crate::directories(std::slice::from_ref(env), |p| &p.pkg_config_dirs)?;
    if !dest.is_absolute() {
        return Err(invalid(dest, "expected an absolute overlay directory"));
    }
    let (Some(parent), Some(name)) = (dest.parent(), dest.file_name()) else {
        return Err(invalid(dest, "expected an overlay directory with a name"));
    };
    if name == "pkgconfig" {
        return Err(invalid(dest, "an overlay directory named pkgconfig"));
    }
    let allowed = dirs
        .iter()
        .map(|dir| dir.canonicalize())
        .collect::<io::Result<Vec<_>>>()?;
    // Files are written next to dest and moved into place only when all
    // are copied, so dest never holds a partial overlay.
    // One overlay per parent: group installs pass a fresh root per attempt
    // (see group::install). A concurrent builder sharing it fails on the
    // exclusive create below and never removes another's staging directory.
    let partial = parent.join(PARTIAL);
    if fs::symlink_metadata(dest).is_ok() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("overlay directory exists: {dest:?}"),
        ));
    }
    let mut created = false;
    let written =
        write_overlay(&dirs, &allowed, &partial, &mut created).and_then(
            |complete| match complete {
                true => publish(&partial, dest).map(|()| true),
                false => Ok(false),
            },
        );
    match written {
        Ok(true) => Ok(PackageEnvironment {
            pkg_config_dirs: vec![dest.to_owned()],
            ..env.clone()
        }),
        Ok(false) | Err(_) => {
            if created && fs::symlink_metadata(&partial).is_ok() {
                let _ = fs::remove_dir_all(&partial);
            }
            written.map(|_| env.clone())
        }
    }
}

/// Copy the first `.pc` file of each name in search order into `dest`,
/// creating it on the first file. Returns whether every file was copied.
fn write_overlay(
    dirs: &[&Path],
    allowed: &[PathBuf],
    dest: &Path,
    created: &mut bool,
) -> io::Result<bool> {
    for dir in dirs {
        let mut entries = fs::read_dir(dir)?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<io::Result<Vec<_>>>()?;
        entries.sort();
        for name in entries {
            let bytes = name.as_bytes();
            if bytes.len() <= 3 || !bytes.ends_with(b".pc") {
                continue;
            }
            // An existing name is an earlier file of the same name, or one
            // that differs only by case or normalization on this volume.
            // pkg-config would find the earlier one here, so a shadowed file
            // is never read.
            let target = dest.join(&name);
            if *created && fs::symlink_metadata(&target).is_ok() {
                continue;
            }
            let contents = match read_pc(allowed, &dir.join(&name))? {
                Contents::File(contents) => contents,
                Contents::NotAFile => continue,
                Contents::TooLarge | Contents::Outside => return Ok(false),
            };
            let Some(contents) = rewrite(&contents, dir) else {
                return Ok(false);
            };
            if !*created {
                fs::DirBuilder::new().mode(0o700).create(dest)?;
                *created = true;
            }
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o444)
                .open(&target)?;
            file.write_all(&contents)?;
            file.sync_all()?;
        }
    }
    Ok(*created)
}

/// Move the complete overlay to `dest`, then make it read-only. macOS 15
/// can't rename a directory that is read-only already.
fn publish(partial: &Path, dest: &Path) -> io::Result<()> {
    fs::rename(partial, dest)?;
    fs::set_permissions(dest, fs::Permissions::from_mode(0o555)).inspect_err(|_| {
        let _ = fs::remove_dir_all(dest);
    })
}

enum Contents {
    File(Vec<u8>),
    NotAFile,
    TooLarge,
    /// A link that resolves outside the group's pkg-config directories, or
    /// can't be resolved.
    Outside,
}

/// Read a `.pc` file, following a link only into the group's pkg-config
/// directories.
fn read_pc(allowed: &[PathBuf], path: &Path) -> io::Result<Contents> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.is_symlink() {
        let target = match path.canonicalize() {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Contents::NotAFile),
            // A loop, or anything else that stops resolution: leave the
            // original directories as they are rather than fail the group.
            Err(_) => return Ok(Contents::Outside),
            Ok(target) => target,
        };
        if !allowed.iter().any(|dir| target.starts_with(dir)) {
            return Ok(Contents::Outside);
        }
        if !fs::metadata(&target)?.is_file() {
            return Ok(Contents::NotAFile);
        }
    } else if !metadata.is_file() {
        return Ok(Contents::NotAFile);
    }
    let file = fs::File::open(path)?;
    if file.metadata()?.len() > MAX_PC_FILE {
        return Ok(Contents::TooLarge);
    }
    let mut contents = Vec::new();
    io::Read::read_to_end(&mut io::Read::take(file, MAX_PC_FILE + 1), &mut contents)?;
    if contents.len() as u64 > MAX_PC_FILE {
        return Ok(Contents::TooLarge);
    }
    Ok(Contents::File(contents))
}

/// Pin `${pcfiledir}` and add runtime paths to `Libs`. Lines that change
/// are written back as one physical line; others are copied byte for byte.
/// Returns `None` if `${pcfiledir}` is used but can't be written.
pub(crate) fn rewrite(contents: &[u8], pcfiledir: &Path) -> Option<Vec<u8>> {
    let mut dir = None;
    let mut vars: HashMap<Vec<u8>, Vec<u8>> = HashMap::new();
    let mut kept = 0;
    let mut out = Vec::with_capacity(contents.len() + 64);
    for line in logical_lines(contents) {
        let (text, pinned) = pin_pcfiledir(&line.text, || {
            if dir.is_none() {
                dir = Some(pcfiledir_value(pcfiledir)?);
            }
            dir.clone()
        })?;
        let mut dirs = Vec::new();
        match field(&text) {
            Some((name, b'=', value)) => {
                // Implementations disagree on redefinitions: pkg-config
                // rejects them and pkgconf expands a self-reference to
                // nothing. Dropping the old value first makes a
                // self-reference undefined, so no runtime path is guessed.
                kept -= vars.remove(name).map_or(0, |v| v.len());
                match expand(value, &vars) {
                    Some(value) if kept + value.len() <= MAX_VARS => {
                        kept += value.len();
                        vars.insert(name.to_vec(), value);
                    }
                    // pkg-config rejects an undefined name, and an
                    // oversized value is treated the same way here.
                    _ => {}
                }
            }
            // A trailing backslash would escape the separator we add.
            Some((name, b':', value))
                if name.eq_ignore_ascii_case(b"Libs") && !text.ends_with(b"\\") =>
            {
                dirs = runtime_dirs(value, &vars);
            }
            _ => {}
        }
        if !pinned && dirs.is_empty() {
            out.extend_from_slice(&contents[line.span]);
            continue;
        }
        for &byte in text.iter() {
            if byte == b'#' {
                out.push(b'\\');
            }
            out.push(byte);
        }
        for dir in dirs {
            out.extend_from_slice(b" -Wl,-rpath,");
            out.extend_from_slice(&dir);
        }
        out.push(b'\n');
    }
    Some(out)
}

/// The text that stands for `${pcfiledir}` in a parsed line. pkgconf
/// escapes spaces in its own value, and a written `#` is escaped later.
/// No spelling of `$` reads back the same in pkg-config and pkgconf, and a
/// backslash before `#` can't be written at all, so those are refused, as
/// are control characters.
fn pcfiledir_value(dir: &Path) -> Option<Vec<u8>> {
    let mut value = Vec::new();
    for &byte in dir.as_os_str().as_bytes() {
        match byte {
            b' ' | b'\t' => value.extend_from_slice(&[b'\\', byte]),
            b'$' | b'\\' => return None,
            _ if byte.is_ascii_control() => return None,
            _ => value.push(byte),
        }
    }
    Some(value)
}

/// Replace `${pcfiledir}` in a parsed line, keeping `$$` escapes. The
/// directory's text is computed only when a line refers to it.
fn pin_pcfiledir(
    text: &[u8],
    mut value: impl FnMut() -> Option<Vec<u8>>,
) -> Option<(Vec<u8>, bool)> {
    const NAME: &[u8] = b"${pcfiledir}";
    let mut out = Vec::with_capacity(text.len());
    let mut pinned = false;
    let mut i = 0;
    while i < text.len() {
        if text[i..].starts_with(b"$$") {
            out.extend_from_slice(b"$$");
            i += 2;
        } else if text[i..].starts_with(NAME) {
            out.extend_from_slice(&value()?);
            pinned = true;
            i += NAME.len();
        } else {
            out.push(text[i]);
            i += 1;
        }
    }
    Some((out, pinned))
}

/// Whether bytes can appear unquoted in a field and as one linker argument.
fn literal(bytes: &[u8]) -> bool {
    bytes.first() == Some(&b'/')
        && !bytes.iter().any(|&b| {
            b.is_ascii_whitespace()
                || b.is_ascii_control()
                || matches!(b, b',' | b':' | b'$' | b'#' | b'\\' | b'"' | b'\'' | b'`')
        })
}

struct Line {
    /// The physical bytes, including continuations and the newline.
    span: std::ops::Range<usize>,
    /// The text pkg-config parses: continuations joined, comments removed
    /// and `\#` unescaped.
    text: Vec<u8>,
}

/// Split as pkg-config reads lines: CR, LF, CRLF and LFCR each end a line,
/// a backslash before one continues it, `#` starts a comment and `\#` is a
/// literal `#`. Any other backslash is kept along with the next byte.
fn logical_lines(contents: &[u8]) -> Vec<Line> {
    // Consume the second byte of a CRLF or LFCR pair at `i`.
    let pair = |i: usize, end: u8| match contents.get(i) {
        Some(b'\n') if end == b'\r' => i + 1,
        Some(b'\r') if end == b'\n' => i + 1,
        _ => i,
    };
    let mut lines = Vec::new();
    let mut i = 0;
    while i < contents.len() {
        let start = i;
        let mut text = Vec::new();
        let (mut quoted, mut comment) = (false, false);
        while i < contents.len() {
            let byte = contents[i];
            i += 1;
            if quoted {
                quoted = false;
                match byte {
                    b'#' => text.push(b'#'),
                    b'\r' | b'\n' => i = pair(i, byte),
                    _ => text.extend_from_slice(&[b'\\', byte]),
                }
                continue;
            }
            match byte {
                b'#' => comment = true,
                b'\\' if !comment => quoted = true,
                b'\r' | b'\n' => {
                    i = pair(i, byte);
                    break;
                }
                _ if !comment => text.push(byte),
                _ => {}
            }
        }
        if quoted {
            text.push(b'\\');
        }
        lines.push(Line {
            span: start..i,
            text,
        });
    }
    lines
}

/// Split `name=value` or `Keyword: value` as pkg-config does.
fn field(text: &[u8]) -> Option<(&[u8], u8, &[u8])> {
    let text = text.trim_ascii_start();
    let end = text
        .iter()
        .position(|&b| !(b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.')))
        .unwrap_or(text.len());
    if end == 0 {
        return None;
    }
    let (name, rest) = text.split_at(end);
    let rest = rest.trim_ascii_start();
    match rest.first() {
        Some(&sep @ (b'=' | b':')) => Some((name, sep, rest[1..].trim_ascii())),
        _ => None,
    }
}

/// Expand `${name}` from earlier variables and `$$`, or `None` if a name is
/// undefined or the result exceeds [MAX_VALUE].
fn expand(value: &[u8], vars: &HashMap<Vec<u8>, Vec<u8>>) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(value.len().min(MAX_VALUE));
    let mut i = 0;
    while i < value.len() {
        if out.len() > MAX_VALUE {
            return None;
        }
        if value[i..].starts_with(b"$$") {
            out.push(b'$');
            i += 2;
        } else if value[i..].starts_with(b"${") {
            let len = value[i + 2..].iter().position(|&b| b == b'}')?;
            out.extend_from_slice(vars.get(&value[i + 2..i + 2 + len])?);
            i += len + 3;
        } else {
            out.push(value[i]);
            i += 1;
        }
    }
    (out.len() <= MAX_VALUE).then_some(out)
}

/// Runtime path arguments for the absolute `-L` directories of a `Libs`
/// value, in order and without duplicate text. An argument written in the
/// value keeps its unexpanded text, e.g. `${libdir}`, so a variable
/// override at build time moves the runtime path with the `-L` argument.
/// One that comes from a flag-valued variable is written expanded.
/// pkg-config splits the expanded value like a shell, so with quotes or
/// backslashes this can't tell arguments apart and returns none. Skips
/// directories that would need quoting.
fn runtime_dirs(value: &[u8], vars: &HashMap<Vec<u8>, Vec<u8>>) -> Vec<Vec<u8>> {
    let Some(expanded) = expand(value, vars) else {
        return Vec::new();
    };
    if expanded.iter().any(|b| matches!(b, b'\'' | b'"' | b'\\')) {
        return Vec::new();
    }
    let mut dirs: Vec<Vec<u8>> = Vec::new();
    let mut add = |dir: &[u8], text: &[u8]| {
        if literal(dir) && !dirs.iter().any(|d| d == text) {
            dirs.push(text.to_vec());
        }
    };
    // Whether the last argument was a bare `-L`, so the next is its directory.
    let mut pending = false;
    for token in words(value) {
        let Some(expanded) = expand(token, vars) else {
            pending = false;
            continue;
        };
        let args: Vec<&[u8]> = words(&expanded).collect();
        // An empty expansion adds no argument, so a pending -L still waits.
        if args.is_empty() {
            continue;
        }
        if let [arg] = args[..] {
            if pending {
                pending = false;
                add(arg, token);
            } else if arg == b"-L" {
                pending = true;
            } else if let Some(dir) = arg.strip_prefix(b"-L") {
                add(dir, token.strip_prefix(b"-L").unwrap_or(dir));
            }
            continue;
        }
        // A directory written in the value must stay one argument: if it
        // splits, the file's author meant a path this can't name.
        if pending || token.starts_with(b"-L") {
            pending = false;
            continue;
        }
        for arg in args {
            if pending {
                pending = false;
                add(arg, arg);
            } else if arg == b"-L" {
                pending = true;
            } else if let Some(dir) = arg.strip_prefix(b"-L") {
                add(dir, dir);
            }
        }
    }
    dirs
}

fn words(value: &[u8]) -> impl Iterator<Item = &[u8]> {
    value
        .split(u8::is_ascii_whitespace)
        .filter(|word| !word.is_empty())
}

fn invalid(path: &Path, reason: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, format!("{reason}: {path:?}"))
}

#[cfg(test)]
mod tests {
    use super::rewrite;
    use std::path::Path;

    fn check(input: &str, expected: &str) {
        let output = rewrite(input.as_bytes(), Path::new("/p/out/lib/pkgconfig")).unwrap();
        assert_eq!(String::from_utf8(output).unwrap(), expected);
    }

    #[test]
    fn adds_runtime_paths_for_expanded_library_directories() {
        check(
            "prefix=/p/out\nlibdir=${prefix}/lib\nName: z\nLibs: -L${libdir} -lz\n",
            "prefix=/p/out\nlibdir=${prefix}/lib\nName: z\nLibs: -L${libdir} -lz -Wl,-rpath,${libdir}\n",
        );
        check(
            "Libs: -L /a -L/b -la -L/a\nCflags: -I/a\n",
            "Libs: -L /a -L/b -la -L/a -Wl,-rpath,/a -Wl,-rpath,/b\nCflags: -I/a\n",
        );
    }

    #[test]
    fn pins_the_original_file_directory() {
        check(
            "prefix=${pcfiledir}/../..\nlibs=$${pcfiledir}\nLibs: -L${prefix}/lib -lx",
            "prefix=/p/out/lib/pkgconfig/../..\nlibs=$${pcfiledir}\nLibs: -L${prefix}/lib -lx -Wl,-rpath,${prefix}/lib\n",
        );
    }

    #[test]
    fn rebuilds_continued_and_commented_libs_lines() {
        check(
            "Libs: -L/a \\\n  -la # comment \\# here\nLibs.private: -L/s -ls\n",
            "Libs: -L/a   -la  -Wl,-rpath,/a\nLibs.private: -L/s -ls\n",
        );
        check("Libs: -L/a -l\\#x\n", "Libs: -L/a -l\\#x -Wl,-rpath,/a\n");
    }

    #[test]
    fn reads_crlf_cr_and_lfcr_line_ends() {
        check(
            "libdir=/a\r\nLibs: -L${libdir} \\\r\n -la\r\nCflags: -I/i\r\n",
            "libdir=/a\r\nLibs: -L${libdir}  -la -Wl,-rpath,${libdir}\nCflags: -I/i\r\n",
        );
        check(
            "Libs: -L/a\rCflags: -I/i\r",
            "Libs: -L/a -Wl,-rpath,/a\nCflags: -I/i\r",
        );
        check(
            "Libs: -L/a \\\n\r-la\n\rName: x\n",
            "Libs: -L/a -la -Wl,-rpath,/a\nName: x\n",
        );
    }

    #[test]
    fn leaves_files_without_usable_directories_unchanged() {
        for input in [
            "Name: x\nLibs: -lx\n",
            "Libs: -L${undefined} -lx\n",
            "Libs: -Lrelative -lx\n",
            "dir=/a,b\nLibs: -L${dir}\n",
            "dir=/a b\nLibs: -L${dir}\n",
            "d=/l -lx\nLibs: -L ${d}\n",
            "Libs: -L$ORIGIN/lib\n",
            "Libs: -L/a \\",
            "# Libs: -L/a\n",
            "# prefix=${pcfiledir}\n",
            "libdir=/a\nlibdir=${libdir}/b\nLibs: -L${libdir}\n",
            "",
        ] {
            check(input, input);
        }
    }

    #[test]
    fn expands_flag_valued_variables_before_selecting_directories() {
        check(
            "flags=-L/opt/lib -lx\nLibs: ${flags}\n",
            "flags=-L/opt/lib -lx\nLibs: ${flags} -Wl,-rpath,/opt/lib\n",
        );
        // A directory written in the value keeps its reference.
        check(
            "libdir=/l\nLibs: -L${libdir} -lx\n",
            "libdir=/l\nLibs: -L${libdir} -lx -Wl,-rpath,${libdir}\n",
        );
        // Same value, different text: an override moves only one of them.
        check(
            "libdir=/a\nLibs: -L/a -L${libdir}\n",
            "libdir=/a\nLibs: -L/a -L${libdir} -Wl,-rpath,/a -Wl,-rpath,${libdir}\n",
        );
        // A bare -L takes the next argument across variable boundaries.
        check(
            "flag=-L\nLibs: ${flag} /opt/lib -lx\n",
            "flag=-L\nLibs: ${flag} /opt/lib -lx -Wl,-rpath,/opt/lib\n",
        );
        check(
            "empty=\nLibs: -L ${empty} /a\n",
            "empty=\nLibs: -L ${empty} /a -Wl,-rpath,/a\n",
        );
        check(
            "flag=-L\nempty=\nLibs: ${flag} ${empty} /opt/lib -lx\n",
            "flag=-L\nempty=\nLibs: ${flag} ${empty} /opt/lib -lx -Wl,-rpath,/opt/lib\n",
        );
        check(
            "f=-lx -L\nlibdir=/l\nLibs: ${f} ${libdir}\n",
            "f=-lx -L\nlibdir=/l\nLibs: ${f} ${libdir} -Wl,-rpath,${libdir}\n",
        );
    }

    #[test]
    fn quoted_libs_values_get_no_runtime_path() {
        for input in [
            "Libs: -Wl,-soname,'x -L/evil' -L/a\n",
            "Libs: \"-L/a b\" -lx\n",
            "Libs: -L/a\\ b -lx\n",
            "q=\"\nLibs: -L/a ${q}\n",
        ] {
            check(input, input);
        }
    }

    #[test]
    fn oversized_expansions_count_as_undefined() {
        let mut input = String::from("v0=/aaaaaaaa\n");
        for i in 1..32 {
            input.push_str(&format!("v{i}=${{v{}}}${{v{}}}\n", i - 1, i - 1));
        }
        input.push_str("Libs: -L${v31} -L/ok\n");
        let output = String::from_utf8(
            rewrite(input.as_bytes(), Path::new("/p/out/lib/pkgconfig")).unwrap(),
        )
        .unwrap();
        // The undefined, oversized reference leaves the file unchanged.
        assert_eq!(output, input);
        // Without the oversized reference the rest of the file still works.
        check(
            "a=/x\nb=${a}\nLibs: -L${b}\n",
            "a=/x\nb=${a}\nLibs: -L${b} -Wl,-rpath,${b}\n",
        );
    }

    #[test]
    fn pins_continued_references_and_escapes_the_directory() {
        check(
            "prefix=${pcfile\\\ndir}/x\nName: x\n",
            "prefix=/p/out/lib/pkgconfig/x\nName: x\n",
        );
        let pin = |dir: &str| {
            String::from_utf8(rewrite(b"prefix=${pcfiledir} # c\n", Path::new(dir)).unwrap())
                .unwrap()
        };
        assert_eq!(pin("/a b#c"), "prefix=/a\\ b\\#c \n");
        // No spelling of these reads back the same everywhere.
        for dir in ["/a$b", "/a\\#b", "/a\nb"] {
            assert!(
                rewrite(b"prefix=${pcfiledir}\n", Path::new(dir)).is_none(),
                "{dir}"
            );
            // A file that never refers to the directory is still copied.
            assert_eq!(rewrite(b"Name: x\n", Path::new(dir)).unwrap(), b"Name: x\n");
        }
    }
}
