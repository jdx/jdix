//! The files of a module, in a directory of the source or in a module's ZIP.

use super::super::go_proxy::MAX_MOD_BYTES;
use super::super::tar::invalid;
use super::Stop;
use super::budget::{Budget, OPEN, STEP};
use super::embed::join;
use super::walk::{self, Place};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use zip::ZipArchive;

/// A file that is read into memory. Only Go files, `go.sum` and `go.mod` files
/// are, and a `go.mod` file has the limit of one from the proxy.
const MAX_TEXT: u64 = 64 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    File,
    Directory,
    Link,
    Other,
}

/// Names and kinds of a directory's entries.
pub(super) type Entries = BTreeMap<String, Kind>;

/// Paths in it are relative, with `/` between names. Its root is `""`. Whatever is
/// looked up, listed or read in it counts towards the work for the output, each
/// time.
pub(super) enum Tree {
    Directory(Directory),
    Archive(Box<Archive>),
}

impl Tree {
    /// The entries of the directory `path`, or `None` if it is not one.
    pub(super) fn list(&self, path: &str) -> Result<Option<Entries>, Stop> {
        match self {
            Self::Directory(tree) => {
                let place = tree.find(path)?;
                place.map_or(Ok(None), |place| place.list(path, &tree.budget))
            }
            Self::Archive(tree) => tree.list(path),
        }
    }

    /// The kind of what the link `path` leads to, or `None` if that does not
    /// exist.
    pub(super) fn target(&self, path: &str) -> Result<Option<Kind>, Stop> {
        let place = match self {
            Self::Directory(tree) => tree.find(path)?,
            // An archive has no links in it.
            Self::Archive(_) => None,
        };
        Ok(place.map(|place| match place {
            Place::Directory(..) => Kind::Directory,
            Place::Entry(_, _, kind) => kind,
        }))
    }

    /// Whether the directory `path` is the root of another module. Go does not
    /// see a link to nothing.
    pub(super) fn is_module(&self, path: &str) -> Result<bool, Stop> {
        let kind = match self {
            Self::Directory(tree) => {
                tree.budget.look_up()?;
                let place = tree.find(path)?;
                match place.map_or(Ok(None), |place| place.kind("go.mod"))? {
                    Some(Kind::Link) => self.target(&join(path, "go.mod"))?,
                    kind => kind,
                }
            }
            // An archive has no other modules in it.
            Self::Archive(_) => None,
        };
        Ok(kind.is_some_and(|kind| kind != Kind::Directory))
    }

    /// Whether `path` is a regular file, or a link to one.
    pub(super) fn is_file(&self, path: &str) -> Result<bool, Stop> {
        Ok(match self {
            Self::Directory(tree) => tree.find(path)?.is_some_and(|place| place.is_file()),
            Self::Archive(tree) => tree.files.contains_key(path),
        })
    }

    /// The contents of a regular file, or of the one a link leads to.
    pub(super) fn read(&self, path: &str) -> Result<Vec<u8>, Stop> {
        let limit = match path {
            "go.mod" => MAX_MOD_BYTES as u64,
            _ => MAX_TEXT,
        };
        let text = self.open(path, |file| {
            let mut text = Vec::new();
            file.take(limit + 1).read_to_end(&mut text)?;
            Ok(text)
        })?;
        if text.len() as u64 > limit {
            let reason = format!("{path} exceeds {} MiB", limit >> 20);
            return Err(Stop::Limit(reason));
        }
        self.budget().step(text.len() as u64)?;
        Ok(text)
    }

    /// Copy a regular file of at most `limit` bytes to the new file `dest`, and
    /// return its size.
    pub(super) fn copy(&self, path: &str, dest: &Path, limit: u64) -> Result<u64, Stop> {
        let size = self.open(path, |file| {
            let mut dest = fs::File::create_new(dest)?;
            io::copy(&mut file.take(limit.saturating_add(1)), &mut dest)
        })?;
        if size > limit {
            let reason = "the vendored files exceed the size limit";
            return Err(Stop::Limit(reason.to_owned()));
        }
        Ok(size)
    }

    fn budget(&self) -> &Budget {
        match self {
            Self::Directory(tree) => &tree.budget,
            Self::Archive(tree) => &tree.budget,
        }
    }

    fn open<T>(
        &self,
        path: &str,
        read: impl FnOnce(&mut dyn Read) -> io::Result<T>,
    ) -> Result<T, Stop> {
        self.budget().step(OPEN)?;
        match self {
            Self::Directory(tree) => {
                let place = tree.find(path)?;
                let file = place.map_or(Ok(None), |place| place.open())?;
                let mut file = file.ok_or_else(|| Stop::from(format!("{path} is not a file")))?;
                Ok(read(&mut file)?)
            }
            Self::Archive(tree) => {
                tree.budget.look_up()?;
                let index = tree.files.get(path);
                let index = *index.ok_or_else(|| Stop::from(format!("{path} is not a file")))?;
                let mut zip = tree.zip.borrow_mut();
                let mut file = zip.by_index(index).map_err(io::Error::from)?;
                Ok(read(&mut file)?)
            }
        }
    }
}

pub(super) struct Directory {
    /// The canonical path of the derivation's source, outside of which nothing is
    /// read.
    source: PathBuf,
    /// The path in it, without links.
    root: Vec<u8>,
    budget: Rc<Budget>,
}

impl Directory {
    /// The directory `path` in `source`, or `None` if there is none.
    pub(super) fn new(
        source: &Path,
        path: &str,
        budget: &Rc<Budget>,
    ) -> Result<Option<Self>, Stop> {
        let source = fs::canonicalize(source)?;
        let root = match walk::find(&source, b"", path, budget)? {
            Some(Place::Directory(_, root)) => root,
            _ => return Ok(None),
        };
        Ok(Some(Self {
            source,
            root,
            budget: budget.clone(),
        }))
    }

    /// Where `path` leads, or `None` if that does not exist.
    fn find(&self, path: &str) -> Result<Option<Place>, Stop> {
        walk::find(&self.source, &self.root, path, &self.budget)
    }
}

/// Count an entry of the directory `path` before it is listed. Whoever lists it
/// may join the two.
pub(super) fn count_entry(budget: &Budget, path: &str, name: &str) -> Result<(), Stop> {
    budget.step(STEP + (path.len() + name.len()) as u64)
}

/// A verified module ZIP, which has regular files only.
pub(super) struct Archive {
    zip: RefCell<ZipArchive<BufReader<Section>>>,
    /// The index of every file by its path in the module.
    files: BTreeMap<String, usize>,
    budget: Rc<Budget>,
}

impl Archive {
    /// `prefix` is that of all names.
    pub(super) fn new(
        mut zip: ZipArchive<BufReader<Section>>,
        prefix: &str,
        budget: Rc<Budget>,
    ) -> io::Result<Self> {
        let mut files = BTreeMap::new();
        for index in 0..zip.len() {
            let file = zip.by_index_raw(index)?;
            let name = std::str::from_utf8(file.name_raw()).ok();
            let name = name.and_then(|name| name.strip_prefix(prefix));
            let name = name.ok_or_else(|| invalid("incorrect Go module ZIP prefix"))?;
            if !name.is_empty() && !name.ends_with('/') {
                files.insert(name.to_owned(), index);
            }
        }
        Ok(Self {
            zip: RefCell::new(zip),
            files,
            budget,
        })
    }

    fn list(&self, path: &str) -> Result<Option<Entries>, Stop> {
        self.budget.look_up()?;
        let prefix = if path.is_empty() {
            String::new()
        } else {
            format!("{path}/")
        };
        let mut entries = Entries::new();
        let mut from = prefix.clone();
        while let Some((name, _)) = self.files.range(from..).next()
            && let Some(rest) = name.strip_prefix(&prefix)
        {
            let (child, kind) = match rest.split_once('/') {
                Some((child, _)) => (child, Kind::Directory),
                None => (rest, Kind::File),
            };
            count_entry(&self.budget, path, child)?;
            // Go on after everything in the directory, or after the file.
            from = format!("{prefix}{child}");
            from.push(if kind == Kind::Directory { '0' } else { '\0' });
            if entries.insert(child.to_owned(), kind).is_some() {
                return Err(format!("{prefix}{child} is a file and a directory").into());
            }
        }
        Ok((path.is_empty() || !entries.is_empty()).then_some(entries))
    }
}

/// A part of a file that others also read.
#[derive(Clone)]
pub(super) struct Section {
    file: Rc<fs::File>,
    start: u64,
    len: u64,
    at: u64,
}

impl Section {
    pub(super) fn new(file: Rc<fs::File>, start: u64, len: u64) -> Self {
        Self {
            file,
            start,
            len,
            at: 0,
        }
    }
}

impl Read for Section {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        // A damaged archive can ask for any position.
        let left = self.len.saturating_sub(self.at);
        if left == 0 {
            return Ok(0);
        }
        let len = buffer
            .len()
            .min(usize::try_from(left).unwrap_or(usize::MAX));
        let read = self
            .file
            .read_at(&mut buffer[..len], self.start + self.at)?;
        self.at += read as u64;
        Ok(read)
    }
}

impl Seek for Section {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let at = match to {
            SeekFrom::Start(at) => Some(at),
            SeekFrom::End(by) => self.len.checked_add_signed(by),
            SeekFrom::Current(by) => self.at.checked_add_signed(by),
        };
        self.at = at.ok_or_else(|| invalid("invalid seek"))?;
        Ok(self.at)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::derivation::fixed::unzip;
    use std::io::Write;
    use zip::{ZipWriter, write::SimpleFileOptions};

    #[test]
    fn a_section_is_a_file_of_its_own() {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(b"before[section]after").unwrap();
        let mut section = Section::new(Rc::new(file), 6, 9);
        let mut text = String::new();
        section.read_to_string(&mut text).unwrap();
        assert_eq!(text, "[section]");
        assert_eq!(section.seek(SeekFrom::End(-3)).unwrap(), 6);
        text.clear();
        section.read_to_string(&mut text).unwrap();
        assert_eq!(text, "on]");
        assert!(section.seek(SeekFrom::Current(-10)).is_err());
        for past in [9, 100, u64::MAX] {
            section.seek(SeekFrom::Start(past)).unwrap();
            assert_eq!(section.read(&mut [0; 4]).unwrap(), 0);
        }
    }

    fn archive(names: &[&str]) -> Tree {
        let file = tempfile::tempfile().unwrap();
        let mut zip = ZipWriter::new(file);
        for name in names {
            zip.start_file(*name, SimpleFileOptions::default()).unwrap();
            zip.write_all(name.as_bytes()).unwrap();
        }
        let file = zip.finish().unwrap();
        let len = file.metadata().unwrap().len();
        let section = BufReader::new(Section::new(Rc::new(file), 0, len));
        let zip = unzip::open(section, 100, false).unwrap();
        Tree::Archive(Box::new(
            Archive::new(zip, "m@v1/", Rc::new(Budget::new())).unwrap(),
        ))
    }

    #[test]
    fn an_archive_has_the_directories_of_its_files() {
        let tree = archive(&["m@v1/a.go", "m@v1/a/b/c.go", "m@v1/a.b/d", "m@v1/a/b/e/f"]);
        let list = |path| {
            tree.list(path).unwrap().map(|entries| {
                let kinds = entries.into_iter();
                kinds
                    .map(|(name, kind)| (name, kind == Kind::Directory))
                    .collect::<Vec<_>>()
            })
        };
        let entry = |name: &str, dir| (name.to_owned(), dir);
        assert_eq!(
            list("").unwrap(),
            [entry("a", true), entry("a.b", true), entry("a.go", false)]
        );
        assert_eq!(list("a").unwrap(), [entry("b", true)]);
        assert_eq!(
            list("a/b").unwrap(),
            [entry("c.go", false), entry("e", true)]
        );
        assert_eq!(list("a.go"), None);
        assert_eq!(list("c"), None);
        assert_eq!(tree.read("a/b/c.go").unwrap(), b"m@v1/a/b/c.go");
        assert!(tree.is_file("a/b/c.go").unwrap() && !tree.is_file("a/b").unwrap());
        let steps = || tree.budget().left().1;
        let before = steps();
        list("a/b");
        let listed = steps();
        tree.read("a/b/c.go").unwrap();
        // Two entries with their paths, and a file of 13 bytes.
        assert_eq!(before - listed, 8 * STEP + 2 * STEP + 2 * 3 + 4 + 1);
        assert_eq!(listed - steps(), OPEN + 8 * STEP + 13);
        assert!(archive(&["m@v1/a", "m@v1/a/b"]).list("").is_err());
    }

    #[test]
    fn a_link_out_of_the_source_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("src");
        fs::create_dir_all(source.join("sub")).unwrap();
        fs::write(dir.path().join("secret.go"), "").unwrap();
        fs::write(source.join("a.go"), "a").unwrap();
        let link = |target: &str, name| std::os::unix::fs::symlink(target, source.join(name));
        link("../secret.go", "out.go").unwrap();
        link("a.go", "in.go").unwrap();
        link("nothing", "broken.go").unwrap();
        let new = |path| Directory::new(&source, path, &Rc::new(Budget::new()));
        let tree = Tree::Directory(new("").unwrap().unwrap());
        assert_eq!(tree.list("").unwrap().unwrap()["in.go"], Kind::Link);
        assert_eq!(tree.read("in.go").unwrap(), b"a");
        assert!(tree.is_file("in.go").unwrap() && !tree.is_file("broken.go").unwrap());
        assert!(tree.read("out.go").is_err() && tree.is_file("out.go").is_err());
        assert!(new("..").is_err());
        assert!(new("none").unwrap().is_none());
    }

    /// Anything but a directory with the name `go.mod` makes one, also through a
    /// link.
    #[test]
    fn finds_the_root_of_a_module() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        for name in ["file", "none", "dir/go.mod"] {
            fs::create_dir_all(path(name)).unwrap();
        }
        fs::write(path("file/go.mod"), "").unwrap();
        for (name, target) in [
            ("broken", "nothing"),
            ("loop", "go.mod"),
            ("link", "../file/go.mod"),
            ("link-to-dir", "../dir"),
            ("out", "/"),
        ] {
            fs::create_dir(path(name)).unwrap();
            std::os::unix::fs::symlink(target, path(name).join("go.mod")).unwrap();
        }
        let budget = Rc::new(Budget::new());
        let tree = Directory::new(dir.path(), "", &budget).unwrap().unwrap();
        let tree = Tree::Directory(tree);
        for (name, expected) in [
            ("file", true),
            ("link", true),
            ("link-to-dir", false),
            ("broken", false),
            ("loop", false),
            ("none", false),
        ] {
            assert_eq!(tree.is_module(name).unwrap(), expected, "{name}");
        }
        for name in ["dir", "nothing", "file/go.mod"] {
            assert!(!tree.is_module(name).unwrap(), "{name}");
        }
        assert!(tree.is_module("out").is_err());
        // The path, its only name and `go.mod`.
        let before = budget.left().1;
        tree.is_module("file").unwrap();
        assert_eq!(before - budget.left().1, 3 * 8 * STEP);
    }
}
