//! Looking up a path in the source, whose links decide how much work that is.
//!
//! The system resolves a path of a few bytes through up to 40 links of 4 KiB
//! each, so [Walk] goes one name at a time and counts each before it is looked
//! up. What it finds is an open directory and a name in it that is not a link.
//! So nothing outside of the source is ever read, also if something changes it
//! meanwhile.

use super::Stop;
use super::budget::{Budget, ITEM, MAX_KEPT, MAX_PATH};
use super::tree::{Entries, Kind, count_entry};
use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags};
use rustix::io::Errno;
use std::ffi::OsStr;
use std::fs::File;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// The links that the system follows for a path.
const MAX_LINKS: usize = if cfg!(target_os = "linux") { 40 } else { 32 };
/// The length of a path without links from which the system refuses it.
const TOO_LONG: usize = if cfg!(target_os = "linux") {
    MAX_PATH
} else {
    1024
};
/// Does not follow a link that took the place of a directory. On Linux, only its
/// parents need to be searchable, as if the system resolved the path.
const DIRECTORY: OFlags = {
    let flags = OFlags::DIRECTORY
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC);
    #[cfg(target_os = "linux")]
    let flags = flags.union(OFlags::PATH);
    flags
};
/// Does not wait for a FIFO that took the place of a file.
const FILE: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::NOCTTY)
    .union(OFlags::CLOEXEC);

/// What a path in the source leads to.
pub(super) enum Place {
    /// With its path from the source, which has no links.
    Directory(OwnedFd, Vec<u8>),
    /// The directory it is in, its name there and its kind.
    Entry(OwnedFd, Vec<u8>, Kind),
}

impl Place {
    pub(super) fn is_file(&self) -> bool {
        matches!(self, Self::Entry(_, _, Kind::File))
    }

    /// The kind of the entry `name` of a directory, without following a link.
    pub(super) fn kind(&self, name: &str) -> Result<Option<Kind>, Stop> {
        match self {
            Self::Directory(dir, _) => kind(dir, name.as_bytes()),
            Self::Entry(..) => Ok(None),
        }
    }

    /// The entries of a directory, or `None` if it is something else. `path` is
    /// what it was looked up by. Its names take at most as much memory as those
    /// that are kept, but not from what is left for them: a listing is short-lived.
    pub(super) fn list(&self, path: &str, budget: &Budget) -> Result<Option<Entries>, Stop> {
        self.list_within(path, budget, MAX_KEPT)
    }

    fn list_within(
        &self,
        path: &str,
        budget: &Budget,
        mut left: usize,
    ) -> Result<Option<Entries>, Stop> {
        let Self::Directory(dir, _) = self else {
            return Ok(None);
        };
        let mut entries = Entries::new();
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let list = rustix::fs::openat(dir, ".", flags, Mode::empty())?;
        for entry in Dir::new(list)? {
            let entry = entry?;
            let name = entry.file_name().to_bytes();
            if matches!(name, b"." | b"..") {
                continue;
            }
            left = left.checked_sub(ITEM + name.len()).ok_or_else(|| {
                Stop::Limit(format!(
                    "{path}: the names of its files take too much memory"
                ))
            })?;
            let kind = match entry.file_type() {
                FileType::Unknown => kind(dir, name)?.ok_or(Errno::NOENT)?,
                kind => kind.into(),
            };
            let name = OsStr::from_bytes(name).to_owned().into_string();
            let name = name.map_err(|name| {
                Stop::from(format!("{path}: the file name {name:?} is not UTF-8"))
            })?;
            count_entry(budget, path, &name)?;
            entries.insert(name, kind);
        }
        Ok(Some(entries))
    }

    /// The contents of a regular file, or `None` if it is something else.
    pub(super) fn open(&self) -> Result<Option<File>, Stop> {
        let Self::Entry(dir, name, Kind::File) = self else {
            return Ok(None);
        };
        let file = rustix::fs::openat(dir, name.as_slice(), FILE, Mode::empty());
        let file = File::from(file?);
        Ok(file.metadata()?.is_file().then_some(file))
    }
}

impl From<Errno> for Stop {
    fn from(err: Errno) -> Self {
        std::io::Error::from(err).into()
    }
}

/// The kind of the entry `name` of `dir`, without following a link.
fn kind(dir: &OwnedFd, name: &[u8]) -> Result<Option<Kind>, Stop> {
    kind_of(rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW))
}

fn kind_of(stat: rustix::io::Result<rustix::fs::Stat>) -> Result<Option<Kind>, Stop> {
    Ok(found(stat)?.map(|stat| FileType::from_raw_mode(stat.st_mode).into()))
}

/// `None` if there is nothing, or no longer.
fn found<T>(result: rustix::io::Result<T>) -> Result<Option<T>, Stop> {
    match result {
        Ok(result) => Ok(Some(result)),
        Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => Ok(None),
        Err(err) => Err(err.into()),
    }
}

impl From<FileType> for Kind {
    fn from(kind: FileType) -> Self {
        match kind {
            FileType::RegularFile => Self::File,
            FileType::Directory => Self::Directory,
            FileType::Symlink => Self::Link,
            _ => Self::Other,
        }
    }
}

/// The names of a path that are left. A link adds its target in front.
#[derive(Default)]
struct Rest(Vec<(Vec<u8>, usize)>);

impl Rest {
    fn push(&mut self, path: Vec<u8>) {
        self.0.push((path, 0));
    }

    fn next(&mut self) -> Option<Vec<u8>> {
        let (path, start) = self.0.last_mut()?;
        let name = path[*start..].split(|b| *b == b'/').next();
        let name = name.unwrap_or_default().to_vec();
        *start += name.len() + 1;
        if *start > path.len() {
            self.0.pop();
        }
        Some(name)
    }

    /// Also if only a slash is left.
    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// What `path` in the directory `root` of `source` leads to, or `None` if that does
/// not exist. `source` is canonical, and `root` is a path in it. The path can lead
/// out of the source and back.
pub(super) fn find(
    source: &Path,
    root: &[u8],
    path: &str,
    budget: &Budget,
) -> Result<Option<Place>, Stop> {
    budget.look_up()?;
    let base = source.as_os_str().as_bytes().split(|b| *b == b'/');
    let base: Vec<_> = base.filter(|name| !name.is_empty()).collect();
    let mut walk = Walk {
        source,
        names: base.iter().map(|name| name.to_vec()).collect(),
        len: base.iter().map(|name| 1 + name.len()).sum(),
        base,
        dir: None,
        budget,
    };
    let mut rest = Rest::default();
    rest.push(path.into());
    if path.starts_with('/') {
        walk.restart();
    } else if !root.is_empty() {
        rest.push(root.to_vec());
    }
    let mut links = 0;
    while let Some(name) = rest.next() {
        budget.look_up()?;
        match name.as_slice() {
            // An absolute path starts with an empty name, too.
            b"" | b"." => continue,
            b".." => {
                walk.leave();
                continue;
            }
            _ => {}
        }
        if walk.len + 1 + name.len() >= TOO_LONG {
            return Err(Errno::NAMETOOLONG.into());
        }
        let Some(kind) = walk.kind(&name)? else {
            return Ok(None);
        };
        match kind {
            Kind::Directory => {
                if !walk.enter(name)? {
                    return Ok(None);
                }
            }
            Kind::Link => {
                links += 1;
                if links > MAX_LINKS {
                    return Ok(None);
                }
                let target = walk.read_link(&name)?;
                budget.step(target.len() as u64)?;
                if target.starts_with(b"/") {
                    walk.restart();
                }
                rest.push(target);
            }
            // Also for a slash after the name.
            _ if !rest.is_empty() => return Ok(None),
            _ => {
                let Some(dir) = walk.dir.take() else {
                    return Err(format!("{path} leads out of src").into());
                };
                return Ok(Some(Place::Entry(dir, name, kind)));
            }
        }
    }
    if !walk.is_inside() {
        return Err(format!("{path} leads out of src").into());
    }
    let path = walk.names[walk.base.len()..].join(&b'/');
    Ok(walk.open()?.map(|dir| Place::Directory(dir, path)))
}

/// A directory of the system, by the names from its root. None of them is a link.
struct Walk<'a> {
    source: &'a Path,
    /// The names of `source`.
    base: Vec<&'a [u8]>,
    names: Vec<Vec<u8>>,
    /// The length of its path, with a slash before each name.
    len: usize,
    /// The directory itself, if it is in the source and was needed.
    dir: Option<OwnedFd>,
    budget: &'a Budget,
}

impl Walk<'_> {
    fn is_inside(&self) -> bool {
        let mut names = self.names.iter();
        self.base
            .iter()
            .all(|base| names.next().is_some_and(|name| name == base))
    }

    /// The kind of `name` here. In the source, this directory is open then.
    fn kind(&mut self, name: &[u8]) -> Result<Option<Kind>, Stop> {
        if self.is_inside() {
            self.dir = self.open()?;
            return self.dir.as_ref().map_or(Ok(None), |dir| kind(dir, name));
        }
        kind_of(rustix::fs::lstat(self.path(name)))
    }

    /// The target of the link `name` here, after [Self::kind].
    fn read_link(&self, name: &[u8]) -> Result<Vec<u8>, Stop> {
        let target = match &self.dir {
            Some(dir) => rustix::fs::readlinkat(dir, name, Vec::new())?,
            None => rustix::fs::readlink(self.path(name), Vec::new())?,
        };
        Ok(target.into_bytes())
    }

    /// Go to the directory `name` here, after [Self::kind]. False if it is gone.
    fn enter(&mut self, name: Vec<u8>) -> Result<bool, Stop> {
        let inside = self.dir.is_some();
        if let Some(dir) = self.dir.take() {
            self.dir = open_in(&dir, &name)?;
        }
        self.len += 1 + name.len();
        self.names.push(name);
        Ok(!inside || self.dir.is_some())
    }

    /// Go to the parent directory. That of the root is the root.
    fn leave(&mut self) {
        self.len -= self.names.pop().map_or(0, |name| 1 + name.len());
        self.dir = None;
    }

    /// Go to the root of the system.
    fn restart(&mut self) {
        self.names.clear();
        self.len = 0;
        self.dir = None;
    }

    /// Only for what is not in the source, of which nothing but this is seen.
    fn path(&self, name: &[u8]) -> Vec<u8> {
        let mut path = Vec::new();
        for name in self.names.iter().map(Vec::as_slice).chain([name]) {
            path.push(b'/');
            path.extend(name);
        }
        path
    }

    /// This directory, which is in the source, or `None` if it is gone. After a
    /// `..` that is from the source again, as a directory can move meanwhile.
    fn open(&mut self) -> Result<Option<OwnedFd>, Stop> {
        if let Some(dir) = self.dir.take() {
            return Ok(Some(dir));
        }
        let mut dir = found(rustix::fs::open(self.source, DIRECTORY, Mode::empty()))?;
        for name in &self.names[self.base.len()..] {
            let Some(parent) = dir else { break };
            self.budget.look_up()?;
            dir = open_in(&parent, name)?;
        }
        Ok(dir)
    }
}

fn open_in(dir: &OwnedFd, name: &[u8]) -> Result<Option<OwnedFd>, Stop> {
    found(rustix::fs::openat(dir, name, DIRECTORY, Mode::empty()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Read;
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// A path from the source, or why there is none.
    fn describe(source: &Path, path: &str) -> String {
        let text = |path: Vec<u8>| String::from_utf8(path).unwrap();
        match find(source, b"", path, &Budget::new()) {
            Ok(None) => "missing".to_owned(),
            Ok(Some(Place::Directory(dir, path))) => {
                let same = rustix::fs::stat(source.join(text(path.clone()))).unwrap();
                assert_eq!(rustix::fs::fstat(&dir).unwrap().st_ino, same.st_ino);
                format!("directory {}", text(path))
            }
            Ok(Some(place)) => match place.open().unwrap() {
                Some(mut file) => {
                    let mut contents = String::new();
                    file.read_to_string(&mut contents).unwrap();
                    format!("file {contents}")
                }
                None => "special".to_owned(),
            },
            Err(Stop::Reason(reason)) => format!("it{}", reason.strip_prefix(path).unwrap()),
            Err(_) => "error".to_owned(),
        }
    }

    /// The same if the system resolves the path. Each file contains its path.
    fn resolved(source: &Path, path: &str) -> String {
        let slash = path.ends_with('/');
        let path = source.join(path);
        // On macOS, `canonicalize` accepts a slash after a file. On macOS 15, so
        // does everything else if the file is reached through a link.
        let target = fs::canonicalize(&path).and_then(|target| match fs::metadata(&path) {
            Err(err) if Errno::from_io_error(&err) == Some(Errno::NOTDIR) => Err(err),
            Ok(found) if slash && !found.is_dir() => Err(Errno::NOTDIR.into()),
            _ => Ok(target),
        });
        match target {
            Ok(target) => match target.strip_prefix(source) {
                Ok(path) if target.is_dir() => format!("directory {}", path.display()),
                Ok(path) if target.is_file() => format!("file {}", path.display()),
                Ok(_) => "special".to_owned(),
                Err(_) => "it leads out of src".to_owned(),
            },
            Err(err) => match Errno::from_io_error(&err) {
                Some(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => "missing".to_owned(),
                _ => "error".to_owned(),
            },
        }
    }

    #[test]
    fn leads_where_the_system_does() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let source = root.join("src");
        fs::create_dir_all(source.join("d/e")).unwrap();
        for file in ["x", "d/x", "d/e/x"] {
            fs::write(source.join(file), file).unwrap();
        }
        fs::create_dir(root.join("srcs")).unwrap();
        fs::write(root.join("srcs/x"), "secret").unwrap();
        symlink("src/d", root.join("in")).unwrap();
        let fifo = std::process::Command::new("mkfifo")
            .arg(source.join("fifo"))
            .status();
        assert!(fifo.unwrap().success());
        let inside = source.join("d//e/").into_os_string().into_string().unwrap();
        let links = [
            ("l", "d/e"),
            ("d/up", "../x"),
            ("d/e/top", "../.."),
            ("slash", "x/"),
            ("dot", "x/."),
            ("dir", "./d/./"),
            ("gone", "nothing/x"),
            ("loop", "loop"),
            ("pipe", "fifo"),
            ("out", "../srcs"),
            ("out-x", "d/../../srcs/x"),
            ("back", "../src/d/x"),
            ("in", "../in/e"),
            ("absolute", inside.as_str()),
            ("system", "/"),
            ("above", "../../../../../../../../../../../../../.."),
        ];
        for (link, target) in links {
            symlink(target, source.join(link)).unwrap();
        }
        let mut names = vec![
            "", ".", "..", "x", "d", "e", "fifo", "nothing", "src", "srcs",
        ];
        names.extend(links.map(|(link, _)| link.rsplit('/').next().unwrap()));
        let mut kinds = std::collections::BTreeMap::<_, usize>::new();
        let mut check = |path: &str| {
            let found = describe(&source, path);
            assert_eq!(found, resolved(&source, path), "{path}");
            *kinds
                .entry(found.split(' ').next().unwrap().to_owned())
                .or_default() += 1;
        };
        for a in &names {
            check(a);
            for b in &names {
                check(&format!("{a}/{b}"));
                for c in &names {
                    check(&format!("{a}/{b}/{c}"));
                }
            }
        }
        check(&inside);
        check("/");
        check(&"n".repeat(300));
        if cfg!(target_os = "linux") {
            check(&format!("{}x", "d/../".repeat(2000)));
        }
        assert_eq!(kinds.len(), 6, "{kinds:?}");
        assert!(kinds.values().all(|count| *count >= 1), "{kinds:?}");
    }

    /// Nothing is found that the system finds too long, or behind more links
    /// than it follows.
    #[test]
    fn follows_no_more_than_the_system() {
        let tmp = tempfile::tempdir().unwrap();
        let source = fs::canonicalize(tmp.path()).unwrap();
        fs::write(source.join("l0"), "l0").unwrap();
        for n in 1..=MAX_LINKS + 1 {
            symlink(format!("l{}", n - 1), source.join(format!("l{n}"))).unwrap();
        }
        assert_eq!(describe(&source, &format!("l{MAX_LINKS}")), "file l0");
        assert_eq!(describe(&source, &format!("l{}", MAX_LINKS + 1)), "missing");
        if cfg!(target_os = "linux") {
            for n in 0..=MAX_LINKS + 1 {
                let path = format!("l{n}");
                assert_eq!(describe(&source, &path), resolved(&source, &path));
            }
        }

        // The last byte decides whether the path is too long.
        let left = |path: &str| TOO_LONG - source.join(path).as_os_str().len();
        let mut path = String::new();
        while left(&path) > 250 {
            path += &format!("{}/", "n".repeat(200));
        }
        path += &format!("{}/", "n".repeat(left(&path) - 12));
        fs::create_dir_all(source.join(&path)).unwrap();
        let (fits, long) = (format!("{path}{:0>10}", 0), format!("{path}{:0>11}", 0));
        assert_eq!(left(&fits), 1);
        fs::write(source.join(&fits), "fits").unwrap();
        assert_eq!(describe(&source, &fits), "file fits");
        assert_eq!(describe(&source, &long), "error");
        assert_eq!(resolved(&source, &long), "error");
    }

    /// What is opened is in the source, also if directories and links trade
    /// places after they were looked up.
    #[test]
    fn stays_inside_while_links_change() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let path = |name: &str| root.join(name);
        for (directory, text) in [("outside", "secret"), ("src/real", "inside")] {
            fs::create_dir_all(path(directory)).unwrap();
            fs::write(path(directory).join("x"), text).unwrap();
        }
        symlink("../outside", path("src/link")).unwrap();
        symlink("../../outside/x", path("src/real/link")).unwrap();
        let done = AtomicBool::new(false);
        let mut read = 0;
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let swap = |a: &str, b: &str| {
                    for (from, to) in [(a, "src/tmp"), (b, a), ("src/tmp", b)] {
                        fs::rename(path(from), path(to)).unwrap();
                    }
                };
                while !done.load(Ordering::Relaxed) {
                    swap("src/real", "src/link");
                    swap("src/real", "src/link");
                    swap("src/real/x", "src/real/link");
                    swap("src/real/x", "src/real/link");
                }
            });
            let budget = Budget::with(0, u64::MAX);
            for _ in 0..20_000 {
                // It can also fail, as the names are not always there.
                let Ok(Some(place)) = find(&path("src"), b"", "real/x", &budget) else {
                    continue;
                };
                if let Ok(Some(mut file)) = place.open() {
                    let mut text = String::new();
                    file.read_to_string(&mut text).unwrap();
                    if text != "inside" {
                        done.store(true, Ordering::Relaxed);
                        panic!("read {text:?}");
                    }
                    read += 1;
                }
            }
            done.store(true, Ordering::Relaxed);
        });
        assert!(read > 0);
    }

    /// The names of one directory have a limit, too.
    #[test]
    fn limits_a_listing() {
        let tmp = tempfile::tempdir().unwrap();
        let source = fs::canonicalize(tmp.path()).unwrap();
        for name in ["a", "bc"] {
            fs::write(source.join(name), "").unwrap();
        }
        let budget = Budget::new();
        let place = find(&source, b"", "", &budget).unwrap().unwrap();
        let list = |left| place.list_within("", &budget, left);
        assert_eq!(list(2 * ITEM + 3).unwrap().unwrap().len(), 2);
        assert!(matches!(list(2 * ITEM + 2), Err(Stop::Limit(_))));
    }

    /// Every name in every link counts, and the parents that `..` opens again.
    #[test]
    fn counts_the_names_in_links() {
        let tmp = tempfile::tempdir().unwrap();
        let source = fs::canonicalize(tmp.path()).unwrap();
        fs::create_dir_all(source.join("a/b/c")).unwrap();
        fs::write(source.join("a/b/x"), "").unwrap();
        let hops = "c/../".repeat(100);
        symlink(format!("{hops}x"), source.join("a/b/l0")).unwrap();
        symlink(format!("{hops}l0"), source.join("a/b/l1")).unwrap();
        symlink("a/b/l1", source.join("l")).unwrap();
        let cost = |path| {
            let budget = Budget::with(0, 1 << 40);
            assert!(
                find(&source, b"", path, &budget)
                    .unwrap()
                    .unwrap()
                    .is_file()
            );
            let steps = (1 << 40) - budget.left().1;
            let left = Budget::with(0, steps - 1);
            assert!(matches!(
                find(&source, b"", path, &left),
                Err(Stop::Limit(_))
            ));
            steps
        };
        let look_up = 8 * super::super::budget::STEP;
        assert_eq!(cost("a/b/x"), 4 * look_up);
        // Both links have 201 names, and open `a` and `b` again 100 times.
        let links = 2 * (201 + 200) * look_up + 2 * 501 + 1;
        assert_eq!(cost("l"), 5 * look_up + links + 6);
    }
}
