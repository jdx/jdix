//! Say why a Git repository can't be read, without the text of its files.
use std::error::Error;
use std::io::Read;
use std::path::Path;

/// More than the references of any real repository.
const MAX_BYTES: u64 = 64 << 20;

/// The reason for `err`, which came up while reading the repository whose `.git`
/// directory is `git_dir`: the file and line if one is damaged, or else what the
/// operating system says. The message of `err` itself can quote a file, so it is not
/// used.
pub fn reason(git_dir: &Path, err: &(dyn Error + 'static)) -> String {
    // A linked worktree has its own HEAD and shares the rest.
    let shared = text(&git_dir.join("commondir"))
        .and_then(|text| Some(git_dir.join(std::str::from_utf8(&text).ok()?.trim_end())));
    let shared = shared.as_deref().unwrap_or(git_dir);
    let head = (git_dir.join("HEAD"), is_head as fn(&[u8]) -> bool);
    let packed = (shared.join("packed-refs"), is_packed as fn(&[u8]) -> bool);
    for (path, valid) in [head, packed] {
        let Some(text) = text(&path) else {
            continue;
        };
        // Git takes an empty packed-refs for one without references.
        if text.is_empty() && path.ends_with("packed-refs") {
            continue;
        }
        let text = text.strip_suffix(b"\n").unwrap_or(&text);
        if let Some(line) = text.split(|byte| *byte == b'\n').position(|l| !valid(l)) {
            return format!("line {} of {} is invalid", line + 1, path.display());
        }
    }
    let mut cause = Some(err);
    while let Some(err) = cause {
        let code = err
            .downcast_ref::<std::io::Error>()
            .and_then(|err| err.raw_os_error());
        if let Some(code) = code {
            return std::io::Error::from_raw_os_error(code).to_string();
        }
        cause = err.source();
    }
    format!("a file in {} is missing or damaged", git_dir.display())
}

/// As [reason], for the repository at `root` that can't be opened. It can be bare.
pub fn open_reason(root: &Path, err: &(dyn Error + 'static)) -> String {
    let git_dir = root.join(".git");
    // A linked worktree or a submodule has a file that names the directory. The files at
    // its `root` belong to the project, also one called HEAD.
    let linked = text(&git_dir).and_then(|text| {
        let path = std::str::from_utf8(&text).ok()?.strip_prefix("gitdir: ")?;
        Some(root.join(path.trim_end())).filter(|path| path.is_dir())
    });
    let bare = git_dir.symlink_metadata().is_err();
    reason(
        linked
            .as_deref()
            .unwrap_or(if bare { root } else { &git_dir }),
        err,
    )
}

/// None for anything but a readable regular file of a usual size.
fn text(path: &Path) -> Option<Vec<u8>> {
    if !path.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = Vec::new();
    let file = std::fs::File::open(path).ok()?;
    file.take(MAX_BYTES).read_to_end(&mut text).ok()?;
    ((text.len() as u64) < MAX_BYTES).then_some(text)
}

fn is_id(text: &[u8]) -> bool {
    matches!(text.len(), 40 | 64) && text.iter().all(u8::is_ascii_hexdigit)
}

fn is_head(line: &[u8]) -> bool {
    line.starts_with(b"ref: ") || is_id(line.trim_ascii_end())
}

fn is_packed(line: &[u8]) -> bool {
    let line = line.trim_ascii_end();
    let (id, name) = match line.iter().position(|byte| *byte == b' ') {
        Some(space) => (&line[..space], &line[space..]),
        None => (line, &line[..0]),
    };
    line.starts_with(b"#")
        || line.strip_prefix(b"^").is_some_and(is_id)
        || (is_id(id) && name.starts_with(b" refs/"))
}

#[cfg(test)]
mod tests {
    use super::{open_reason, reason};

    const ID: &str = "80fe82cb33e7b7fc157be25928a11e467fe395df";

    fn reason_with(files: &[(&str, &str)], err: std::io::Error) -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in files {
            std::fs::write(dir.path().join(name), text).unwrap();
        }
        let reason = reason(dir.path(), &err);
        (dir, reason)
    }

    #[test]
    fn a_damaged_file_is_named_with_its_line() {
        let packed = format!("# pack-refs with: peeled\n{ID} refs/heads/main\n^{ID}\nsecret\n");
        let quoting = || std::io::Error::other("invalid line: secret");
        let (dir, text) = reason_with(&[("HEAD", ID), ("packed-refs", &packed)], quoting());
        let path = dir.path().join("packed-refs");
        assert_eq!(text, format!("line 4 of {} is invalid", path.display()));
        let (dir, text) = reason_with(&[("HEAD", "secret\n")], quoting());
        let path = dir.path().join("HEAD");
        assert_eq!(text, format!("line 1 of {} is invalid", path.display()));
        // Another file is damaged, so there is no line to name.
        let (dir, text) = reason_with(&[("HEAD", "ref: refs/heads/main\n")], quoting());
        let path = dir.path().display();
        assert_eq!(text, format!("a file in {path} is missing or damaged"));
    }

    #[test]
    fn an_empty_packed_refs_is_valid() {
        let damaged = || std::io::Error::other("invalid index");
        let head = ("HEAD", "ref: refs/heads/main\n");
        let (dir, text) = reason_with(&[head, ("packed-refs", "")], damaged());
        let path = dir.path().display();
        assert_eq!(text, format!("a file in {path} is missing or damaged"));
        let (_dir, text) = reason_with(&[("HEAD", ""), ("packed-refs", "")], damaged());
        assert!(text.ends_with("HEAD is invalid"), "{text}");
    }

    #[test]
    fn a_linked_worktree_is_not_a_bare_repository() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let err = std::io::Error::other("secret");
        std::fs::write(root.join("HEAD"), "a file of the project\n").unwrap();
        let named = |path: &std::path::Path| format!("line 1 of {} is invalid", path.display());
        assert_eq!(open_reason(root, &err), named(&root.join("HEAD")));

        std::fs::write(root.join(".git"), "gitdir: other\n").unwrap();
        let git = root.join(".git");
        let unknown = format!("a file in {} is missing or damaged", git.display());
        assert_eq!(open_reason(root, &err), unknown);
        std::fs::create_dir(root.join("other")).unwrap();
        std::fs::write(root.join("other/HEAD"), "damaged\n").unwrap();
        assert_eq!(open_reason(root, &err), named(&root.join("other/HEAD")));
    }

    #[test]
    fn the_operating_system_may_say_why() {
        let denied = std::io::Error::from_raw_os_error(13);
        let expected = denied.to_string();
        assert_eq!(reason_with(&[], denied).1, expected);
    }
}
