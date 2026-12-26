//! Look at Git's configuration and attribute files before gix reads them.
//!
//! A checkout can belong to someone else, and its `.git/config` can include any path.
//! So nothing here may wait forever, read without end, or quote what a file says.
//! The files are data: no filter, hook or other command in them ever runs.
use crate::{Error, Result};
use gix::config::{File, Source, file::Metadata, parse::Events};
use std::io::Read;
use std::path::{Path, PathBuf};

/// Files that the configuration may consist of, each counted as often as it is
/// included. A file that includes itself twice would be read 2^10 times.
const FILES: usize = 1000;
const BYTES: u64 = 16 << 20;
/// gix and Git follow includes this deep.
const DEPTH: usize = 10;
/// Git ignores a larger attribute file.
const ATTRIBUTE_BYTES: u64 = 100 << 20;

/// Follow all includes, also those whose condition is false, and refuse what can't be
/// read safely. Returns the error for the first file with invalid syntax. Whether
/// it counts is up to the caller, as a condition can be false.
pub(crate) fn check(git_dir: &Path, common_dir: &Path) -> Result<Option<Error>> {
    let mut variable = |name: &str| match name {
        "HOME" | "XDG_CONFIG_HOME" => std::env::var_os(name),
        _ => None,
    };
    let shared = [Source::System, Source::Git, Source::User]
        .into_iter()
        .filter_map(|source| source.storage_location(&mut variable));
    let own = [common_dir.join("config"), git_dir.join("config.worktree")];
    walk(shared.chain(own).collect())
}

/// The error for a repository's own configuration, if its syntax is invalid.
pub(crate) fn invalid(git_dir: &Path) -> Option<Error> {
    let text = read(&git_dir.join("config"), false, BYTES).ok()??;
    syntax_error(&git_dir.join("config"), &text)
}

fn walk(roots: Vec<PathBuf>) -> Result<Option<Error>> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let program = std::env::current_exe().ok();
    let context = gix::config::path::interpolate::Context {
        git_install_dir: program.as_deref().and_then(Path::parent),
        home_dir: home.as_deref(),
        ..Default::default()
    };
    let mut invalid = None;
    let mut files = 0;
    let mut bytes = BYTES;
    let mut pending: Vec<_> = roots.into_iter().rev().map(|path| (path, 0)).collect();
    while let Some((path, depth)) = pending.pop() {
        files += 1;
        if files > FILES {
            return Err(error(
                "it includes too many files, or one of them again and again",
            ));
        }
        let Some(text) = read(&path, depth > 0, bytes)? else {
            continue;
        };
        bytes -= text.len() as u64;
        let options = gix::config::file::init::Options::default();
        let Ok(config) =
            File::from_bytes_no_includes(&text, Metadata::from(Source::Local), options)
        else {
            invalid = invalid.or_else(|| syntax_error(&path, &text));
            continue;
        };
        if depth == DEPTH {
            continue;
        }
        for section in config.sections() {
            let name = section.header().name().to_ascii_lowercase();
            if name != b"include" && name != b"includeif" {
                continue;
            }
            for value in section.body().values("path") {
                // gix skips a path that it can't resolve, too.
                if let Ok(include) = gix::config::Path::from(value).interpolate(context) {
                    let include = path.parent().unwrap_or(Path::new("/")).join(include);
                    pending.push((include, depth + 1));
                }
            }
        }
    }
    Ok(invalid)
}

/// Refuse an attribute file that can't be read safely.
pub(crate) fn check_attributes(path: &Path) -> Result<()> {
    match regular(path)? {
        Some(size) if size > ATTRIBUTE_BYTES => {
            Err(error(format!("{} is too large", path.display())))
        }
        _ => Ok(()),
    }
}

/// None for a file that isn't there and, like in gix, for an included one that isn't
/// a regular file.
fn read(path: &Path, included: bool, limit: u64) -> Result<Option<Vec<u8>>> {
    if included && !path.is_file() {
        return Ok(None);
    }
    if regular(path)?.is_none() {
        return Ok(None);
    }
    let Ok(file) = std::fs::File::open(path) else {
        return Ok(None);
    };
    let mut text = Vec::new();
    if file.take(limit + 1).read_to_end(&mut text).is_err() {
        return Ok(None);
    }
    if text.len() as u64 > limit {
        return Err(error(format!("it is too large with {}", path.display())));
    }
    Ok(Some(text))
}

/// The size of a file. None if there is nothing to read. A pipe or a device can block
/// or never end, and so can what looks like a file in /proc or /sys.
fn regular(path: &Path) -> Result<Option<u64>> {
    let Ok(meta) = std::fs::metadata(path) else {
        return Ok(None);
    };
    let real = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    if meta.is_dir() || real == Path::new("/dev/null") {
        return Ok(None);
    }
    if !meta.is_file() || real.starts_with("/proc") || real.starts_with("/sys") {
        return Err(error(format!("{} isn't a regular file", path.display())));
    }
    Ok(Some(meta.len()))
}

fn syntax_error(path: &Path, text: &[u8]) -> Option<Error> {
    let line = Events::from_bytes(text, None).err()?.line_number();
    Some(error(format!(
        "line {line} of {} is invalid",
        path.display()
    )))
}

pub(crate) fn error(reason: impl std::fmt::Display) -> Error {
    Error::msg(format!("reading the Git configuration: {reason}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn walked(files: &[(&str, &str)]) -> (tempfile::TempDir, Result<Option<Error>>) {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in files {
            std::fs::write(dir.path().join(name), text).unwrap();
        }
        let result = walk(vec![dir.path().join("config")]);
        (dir, result)
    }

    #[test]
    fn an_error_names_the_line_of_an_included_file_but_not_its_text() {
        let (dir, result) = walked(&[
            ("config", "[include]\n\tpath = other\n"),
            ("other", "[x]\n\ty = 1\npassword: secret\n"),
        ]);
        let err = result.unwrap().unwrap().to_string();
        let place = format!(
            "line 3 of {} is invalid",
            dir.path().join("other").display()
        );
        assert!(err.ends_with(&place), "{err}");
        assert!(!err.contains("secret"), "{err}");
    }

    #[test]
    fn includes_that_multiply_are_refused() {
        let twice = "[include]\n\tpath = config\n\tpath = config\n";
        let err = walked(&[("config", twice)]).1.unwrap_err().to_string();
        assert!(err.contains("too many files"), "{err}");
        // gix refuses this one by its depth.
        let once = "[includeIf \"onbranch:none\"]\n\tpath = config\n";
        assert!(walked(&[("config", once)]).1.unwrap().is_none());
    }

    #[test]
    fn a_large_configuration_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(BYTES + 1).unwrap();
        let err = walk(vec![path.clone()]).unwrap_err().to_string();
        assert!(err.contains("too large"), "{err}");
        file.set_len(ATTRIBUTE_BYTES + 1).unwrap();
        assert!(check_attributes(&path).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn devices_are_not_read() {
        for path in ["/dev/null", "/nonexistent"] {
            check_attributes(Path::new(path)).unwrap();
            assert!(walk(vec![path.into()]).unwrap().is_none());
        }
        check_attributes(Path::new("/dev/zero")).unwrap_err();
        walk(vec!["/dev/zero".into()]).unwrap_err();
        let (_dir, result) = walked(&[("config", "[include]\n\tpath = /dev/zero\n")]);
        assert!(result.unwrap().is_none());
    }
}
