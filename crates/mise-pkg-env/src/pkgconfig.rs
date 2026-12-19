//! A single pkg-config directory for one installed group.
//!
//! Installed `.pc` files name private library directories with `-L` but
//! carry no runtime search path. On Linux the dynamic loader then resolves
//! the library's soname from the host's directories, so a program linked
//! against a private library runs against the host copy, or fails to start.
//! The overlay adds `-Wl,-rpath,<dir>` for each `-L` directory of the
//! `Libs` field. Only links that ask pkg-config for that package get it. No
//! global linker or loader variable changes.

use mise_pkg_core::PackageEnvironment;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

/// The largest `.pc` file the overlay copies.
const MAX_PC_FILE: u64 = 1 << 20;

/// Write one pkg-config directory for an installed group at `dest`.
///
/// Every `.pc` file of `env.pkg_config_dirs` is copied once, the first of
/// each name in search order, as pkg-config itself would find them. `Libs`
/// gains `-Wl,-rpath,<dir>` for each absolute `-L` directory it names, after
/// expanding the file's own variables. `${pcfiledir}` becomes the original
/// directory, so relative prefixes keep resolving into the installed output.
/// The copied files are otherwise unchanged and remain readable by any
/// pkg-config implementation. Builds that read only `--libs-only-l` or
/// `--libs-only-L` don't receive the runtime path.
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
/// `dest` must not exist and its parent must. On success the directory and
/// its files are read-only. Returns `env` with `dest` as its only pkg-config
/// directory, or with none if the group has no `.pc` files. Symbolic links
/// to `.pc` files must resolve inside the installed output that contains the
/// directory. Remove `dest` on error.
pub fn pkg_config_overlay(env: &PackageEnvironment, dest: &Path) -> io::Result<PackageEnvironment> {
    let dirs = crate::directories(std::slice::from_ref(env), |p| &p.pkg_config_dirs)?;
    if !dest.is_absolute() {
        return Err(invalid(dest, "expected an absolute overlay directory"));
    }
    if dest.file_name().is_some_and(|name| name == "pkgconfig") {
        return Err(invalid(dest, "an overlay directory named pkgconfig"));
    }
    fs::DirBuilder::new().mode(0o700).create(dest)?;
    let mut names = HashSet::new();
    for dir in dirs {
        let mut entries = fs::read_dir(dir)?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<io::Result<Vec<_>>>()?;
        entries.sort();
        for name in entries {
            let bytes = name.as_bytes();
            if bytes.len() <= 3 || !bytes.ends_with(b".pc") || names.contains(&name) {
                continue;
            }
            let Some(contents) = read_pc(dir, &dir.join(&name))? else {
                continue;
            };
            let rewritten = rewrite(&contents, dir)?;
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o444)
                .open(dest.join(&name))?;
            file.write_all(&rewritten)?;
            file.sync_all()?;
            names.insert(name);
        }
    }
    fs::set_permissions(dest, fs::Permissions::from_mode(0o555))?;
    Ok(PackageEnvironment {
        pkg_config_dirs: if names.is_empty() {
            Vec::new()
        } else {
            vec![dest.to_owned()]
        },
        ..env.clone()
    })
}

/// Read a `.pc` file, following a link only within the installed output.
/// Returns `None` for entries pkg-config could not read as a file.
fn read_pc(dir: &Path, path: &Path) -> io::Result<Option<Vec<u8>>> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.is_symlink() {
        let target = match path.canonicalize() {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            result => result?,
        };
        // A pkg-config directory sits in lib/ or share/ of its output.
        let output = dir
            .canonicalize()?
            .ancestors()
            .nth(2)
            .map(Path::to_owned)
            .ok_or_else(|| invalid(dir, "pkg-config directory outside an output"))?;
        if !target.starts_with(&output) {
            return Err(invalid(
                path,
                "pkg-config file link escapes installed output",
            ));
        }
        if !fs::metadata(&target)?.is_file() {
            return Ok(None);
        }
    } else if !metadata.is_file() {
        return Ok(None);
    }
    let file = fs::File::open(path)?;
    if file.metadata()?.len() > MAX_PC_FILE {
        return Err(invalid(path, "pkg-config file too large"));
    }
    let mut contents = Vec::new();
    io::Read::read_to_end(&mut io::Read::take(file, MAX_PC_FILE + 1), &mut contents)?;
    if contents.len() as u64 > MAX_PC_FILE {
        return Err(invalid(path, "pkg-config file too large"));
    }
    Ok(Some(contents))
}

/// Pin `${pcfiledir}` and add runtime paths to `Libs`.
pub(crate) fn rewrite(contents: &[u8], pcfiledir: &Path) -> io::Result<Vec<u8>> {
    let contents = pin_pcfiledir(contents, pcfiledir)?;
    let mut vars: HashMap<Vec<u8>, Vec<u8>> = HashMap::new();
    let mut out = Vec::with_capacity(contents.len() + 64);
    for line in logical_lines(&contents) {
        let raw = &contents[line.span.clone()];
        match field(&line.text) {
            Some((name, b'=', value)) => {
                if let Some(value) = expand(value, &vars) {
                    vars.insert(name.to_vec(), value);
                } else {
                    // pkg-config rejects the file. Nothing later can use it.
                    vars.remove(name);
                }
                out.extend_from_slice(raw);
            }
            Some((name, b':', value)) if name.eq_ignore_ascii_case(b"Libs") => {
                let dirs = runtime_dirs(value, &vars);
                // A trailing backslash would escape the separator we add.
                if dirs.is_empty() || line.text.ends_with(b"\\") {
                    out.extend_from_slice(raw);
                    continue;
                }
                for &byte in &line.text {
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
            _ => out.extend_from_slice(raw),
        }
    }
    Ok(out)
}

/// Replace `${pcfiledir}` with the original directory, keeping `$$` escapes.
fn pin_pcfiledir(contents: &[u8], dir: &Path) -> io::Result<Vec<u8>> {
    const NAME: &[u8] = b"${pcfiledir}";
    let mut out = Vec::with_capacity(contents.len());
    let mut i = 0;
    while i < contents.len() {
        if contents[i..].starts_with(b"$$") {
            out.extend_from_slice(b"$$");
            i += 2;
        } else if contents[i..].starts_with(NAME) {
            let bytes = dir.as_os_str().as_bytes();
            if !literal(bytes) {
                return Err(invalid(dir, "pkg-config directory needs quoting"));
            }
            out.extend_from_slice(bytes);
            i += NAME.len();
        } else {
            out.push(contents[i]);
            i += 1;
        }
    }
    Ok(out)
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

/// Expand `${name}` from earlier variables and `$$`, or `None` if a name is undefined.
fn expand(value: &[u8], vars: &HashMap<Vec<u8>, Vec<u8>>) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(value.len());
    let mut i = 0;
    while i < value.len() {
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
    Some(out)
}

/// Absolute `-L` directories of a `Libs` value, in order and without
/// duplicates. Skips anything whose expansion would need quoting.
fn runtime_dirs(value: &[u8], vars: &HashMap<Vec<u8>, Vec<u8>>) -> Vec<Vec<u8>> {
    let mut dirs = Vec::new();
    let mut tokens = value
        .split(u8::is_ascii_whitespace)
        .filter(|t| !t.is_empty());
    while let Some(token) = tokens.next() {
        let Some(dir) = token.strip_prefix(b"-L") else {
            continue;
        };
        let dir = if dir.is_empty() {
            match tokens.next() {
                Some(next) => next,
                None => break,
            }
        } else {
            dir
        };
        if let Some(dir) = expand(dir, vars)
            && literal(&dir)
            && !dirs.contains(&dir)
        {
            dirs.push(dir);
        }
    }
    dirs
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
            "prefix=/p/out\nlibdir=${prefix}/lib\nName: z\nLibs: -L${libdir} -lz -Wl,-rpath,/p/out/lib\n",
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
            "prefix=/p/out/lib/pkgconfig/../..\nlibs=$${pcfiledir}\nLibs: -L${prefix}/lib -lx -Wl,-rpath,/p/out/lib/pkgconfig/../../lib\n",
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
            "libdir=/a\r\nLibs: -L${libdir}  -la -Wl,-rpath,/a\nCflags: -I/i\r\n",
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
            "Libs: -L$ORIGIN/lib\n",
            "Libs: -L/a \\",
            "# Libs: -L/a\n",
            "",
        ] {
            check(input, input);
        }
    }

    #[test]
    fn refuses_a_file_directory_that_needs_quoting() {
        assert!(rewrite(b"prefix=${pcfiledir}\n", Path::new("/a b")).is_err());
        assert!(rewrite(b"Name: x\n", Path::new("/a b")).is_ok());
    }
}
