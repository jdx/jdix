//! Look at Git's configuration and attribute files before gix reads them.
//!
//! A checkout can belong to someone else, and its `.git/config` can include any path.
//! So nothing here may wait forever, read without end, or quote what a file says.
//! The files are data: no filter, hook or other command in them ever runs.
use super::Result;
use gix::bstr::ByteSlice;
use gix::config::{File, Source, file::Metadata, parse::Events};
use std::io::Read;
use std::path::{Path, PathBuf};

/// Files that the configuration may consist of, each counted as often as it is
/// included. A file that includes itself twice would be read 2^10 times.
const FILES: usize = 1000;
const BYTES: u64 = 16 << 20;
/// gix and Git follow includes this deep.
const DEPTH: usize = 10;
/// Git doesn't read a larger attribute file, either.
const ATTRIBUTE_BYTES: u64 = 100 << 20;

/// Follow all includes, also those whose condition is false, and refuse what can't be
/// read safely. Returns the error for the first file with invalid syntax. Whether
/// it counts is up to the caller, as a condition can be false. Files that can't be read
/// go to `skipped`, as gix goes on without them.
pub(super) fn check(
    git_dir: &Path,
    common_dir: &Path,
    skipped: &mut Vec<PathBuf>,
) -> Result<Option<String>> {
    let mut variable = |name: &str| match name {
        "HOME" | "XDG_CONFIG_HOME" => std::env::var_os(name),
        _ => None,
    };
    let shared = [Source::System, Source::Git, Source::User]
        .into_iter()
        .filter_map(|source| source.storage_location(&mut variable));
    let config = common_dir.join("config");
    let worktree = has_worktree_config(&config)?.then(|| git_dir.join("config.worktree"));
    walk(shared.chain([config]).chain(worktree).collect(), skipped)
}

/// Look at a repository's own configuration before gix opens it: refuse what can't be
/// read safely, and name the line of invalid syntax, which gix would quote.
pub fn check_own(root: &Path) -> Result<()> {
    let line = |path: &Path| -> Result<Option<String>> {
        let text = read(path, BYTES, &mut Vec::new())?.unwrap_or_default();
        Ok(text
            .lines()
            .next()
            .map(|line| line.to_str_lossy().into_owned()))
    };
    let mut git_dir = root.join(".git");
    // A linked worktree or a submodule has a file that names the directory.
    if !git_dir.is_dir()
        && let Some(line) = line(&git_dir)?
        && let Some(path) = line.strip_prefix("gitdir: ")
    {
        git_dir = root.join(path.trim_end());
    }
    if !git_dir.exists() {
        // A bare repository.
        git_dir = root.to_owned();
    }
    let common_dir = match line(&git_dir.join("commondir"))? {
        Some(path) => git_dir.join(path.trim_end()),
        None => git_dir.clone(),
    };
    let config = common_dir.join("config");
    let worktree = git_dir.join("config.worktree");
    let mut nothing = Vec::new();
    let text = read(&config, BYTES, &mut nothing)?.unwrap_or_default();
    let worktree_text = read(&worktree, BYTES, &mut nothing)?.unwrap_or_default();
    let mut invalid = syntax_error(&config, &text);
    if invalid.is_none() && has_worktree_config(&config)? {
        invalid = syntax_error(&worktree, &worktree_text);
    }
    invalid.map_or(Ok(()), Err)
}

/// Whether Git reads `config.worktree`, too.
fn has_worktree_config(config: &Path) -> Result<bool> {
    let text = read(config, BYTES, &mut Vec::new())?.unwrap_or_default();
    let options = gix::config::file::init::Options::default();
    let config = File::from_bytes_no_includes(&text, Metadata::from(Source::Local), options);
    let value = config
        .ok()
        .and_then(|config| config.boolean("extensions.worktreeConfig").ok()?);
    Ok(value.unwrap_or(false))
}

fn walk(roots: Vec<PathBuf>, skipped: &mut Vec<PathBuf>) -> Result<Option<String>> {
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
        // gix skips an included file that isn't a regular one.
        if depth > 0 && std::fs::metadata(&path).is_ok_and(|meta| !meta.is_file()) {
            continue;
        }
        let Some(text) = read(&path, bytes, skipped)? else {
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

/// The text of an attribute file. Like Git and Nix, go on without one that can't be
/// read, but put it into `skipped`.
pub(super) fn read_attributes(path: &Path, skipped: &mut Vec<PathBuf>) -> Result<Option<Vec<u8>>> {
    read(path, ATTRIBUTE_BYTES, skipped)
}

/// None if there is nothing to read. A pipe or a device is refused, as it can block or
/// never end, and so can what looks like a file in /proc or /sys.
fn read(path: &Path, limit: u64, skipped: &mut Vec<PathBuf>) -> Result<Option<Vec<u8>>> {
    use std::io::ErrorKind::{IsADirectory, NotADirectory, NotFound};
    let mut skip = |err: std::io::Error| {
        if !matches!(err.kind(), NotFound | NotADirectory | IsADirectory) {
            skipped.push(path.to_owned());
        }
        Ok(None)
    };
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) => return skip(err),
    };
    let real = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    if meta.is_dir() || real == Path::new("/dev/null") {
        return Ok(None);
    }
    if !meta.is_file() || real.starts_with("/proc") || real.starts_with("/sys") {
        return Err(error(format!("{} isn't a regular file", path.display())));
    }
    let mut text = Vec::new();
    let read =
        std::fs::File::open(path).and_then(|file| file.take(limit + 1).read_to_end(&mut text));
    if let Err(err) = read {
        return skip(err);
    }
    if text.len() as u64 > limit {
        return Err(error(format!("it is too large with {}", path.display())));
    }
    Ok(Some(text))
}

fn syntax_error(path: &Path, text: &[u8]) -> Option<String> {
    let line = Events::from_bytes(text, None).err()?.line_number();
    Some(error(format!(
        "line {line} of {} is invalid",
        path.display()
    )))
}

pub(super) fn error(reason: impl std::fmt::Display) -> String {
    format!("reading the Git configuration: {reason}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn walked(files: &[(&str, &str)]) -> (tempfile::TempDir, Result<Option<String>>) {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in files {
            std::fs::write(dir.path().join(name), text).unwrap();
        }
        let result = walk(vec![dir.path().join("config")], &mut Vec::new());
        (dir, result)
    }

    #[test]
    fn an_error_names_the_line_of_an_included_file_but_not_its_text() {
        let (dir, result) = walked(&[
            ("config", "[include]\n\tpath = other\n"),
            ("other", "[x]\n\ty = 1\npassword: secret\n"),
        ]);
        let err = result.unwrap().unwrap();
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
        let err = walked(&[("config", twice)]).1.unwrap_err();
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
        let err = walk(vec![path.clone()], &mut Vec::new())
            .unwrap_err()
            .to_string();
        assert!(err.contains("too large"), "{err}");
        file.set_len(ATTRIBUTE_BYTES + 1).unwrap();
        assert!(read_attributes(&path, &mut Vec::new()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn devices_are_not_read() {
        let mut skipped = Vec::new();
        for path in ["/dev/null", "/nonexistent", "/dev/null/x", "/dev"] {
            let text = read_attributes(Path::new(path), &mut skipped).unwrap();
            assert!(text.is_none());
            assert!(walk(vec![path.into()], &mut skipped).unwrap().is_none());
        }
        read_attributes(Path::new("/dev/zero"), &mut skipped).unwrap_err();
        walk(vec!["/dev/zero".into()], &mut skipped).unwrap_err();
        assert!(skipped.is_empty());
        let (_dir, result) = walked(&[("config", "[include]\n\tpath = /dev/zero\n")]);
        assert!(result.unwrap().is_none());
    }
}
