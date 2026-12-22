//! The files of a module, in a directory of the source or in a module's ZIP.

use super::super::go_proxy::MAX_MOD_BYTES;
use super::super::tar::invalid;
use super::Stop;
use rustix::io::Errno;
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

/// Paths in it are relative, with `/` between names. Its root is `""`.
pub(super) enum Tree {
    Directory(Directory),
    Archive(Box<Archive>),
}

impl Tree {
    /// The entries of the directory `path`, or `None` if it is not one.
    pub(super) fn list(&self, path: &str) -> Result<Option<Entries>, Stop> {
        match self {
            Self::Directory(tree) => tree.list(path),
            Self::Archive(tree) => tree.list(path),
        }
    }

    /// Whether `path` is a regular file, or a link to one.
    pub(super) fn is_file(&self, path: &str) -> Result<bool, Stop> {
        Ok(match self {
            Self::Directory(tree) => tree.resolve(path)?.is_some_and(|path| path.is_file()),
            Self::Archive(tree) => tree.files.contains_key(path),
        })
    }

    /// The contents of a regular file, or of the one a link leads to.
    pub(super) fn read(&self, path: &str) -> Result<Vec<u8>, Stop> {
        let limit = match path {
            "go.mod" => MAX_MOD_BYTES as u64,
            _ => MAX_TEXT,
        };
        self.open(path, |file| {
            let mut text = Vec::new();
            file.take(limit + 1).read_to_end(&mut text)?;
            if text.len() as u64 > limit {
                return Err(invalid(format!("{path} exceeds {} MiB", limit >> 20)));
            }
            Ok(text)
        })
    }

    /// Copy a regular file of at most `limit` bytes to the new file `dest`, and
    /// return its size.
    pub(super) fn copy(&self, path: &str, dest: &Path, limit: u64) -> Result<u64, Stop> {
        self.open(path, |file| {
            let mut dest = fs::File::create_new(dest)?;
            let size = io::copy(&mut file.take(limit.saturating_add(1)), &mut dest)?;
            if size > limit {
                return Err(invalid("the vendored files exceed the size limit"));
            }
            Ok(size)
        })
    }

    fn open<T>(
        &self,
        path: &str,
        read: impl FnOnce(&mut dyn Read) -> io::Result<T>,
    ) -> Result<T, Stop> {
        match self {
            Self::Directory(tree) => {
                let file = tree.resolve(path)?.filter(|path| path.is_file());
                let file = file.ok_or_else(|| Stop::from(format!("{path} is not a file")))?;
                Ok(read(&mut fs::File::open(file)?)?)
            }
            Self::Archive(tree) => {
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
    /// Both are canonical.
    root: PathBuf,
    /// The derivation's source, outside of which nothing is read.
    source: PathBuf,
}

impl Directory {
    /// The directory `path` in `source`, or `None` if there is none.
    pub(super) fn new(source: &Path, path: &str) -> Result<Option<Self>, Stop> {
        let source = fs::canonicalize(source)?;
        let tree = Self {
            root: source.clone(),
            source: source.clone(),
        };
        let root = tree.resolve(path)?.filter(|root| root.is_dir());
        Ok(root.map(|root| Self { root, source }))
    }

    /// Where `path` leads, or `None` if that does not exist.
    fn resolve(&self, path: &str) -> Result<Option<PathBuf>, Stop> {
        match fs::canonicalize(self.root.join(path)) {
            Ok(target) if target.starts_with(&self.source) => Ok(Some(target)),
            Ok(_) => Err(format!("{path} leads out of src").into()),
            Err(err) => match Errno::from_io_error(&err) {
                Some(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => Ok(None),
                _ => Err(err.into()),
            },
        }
    }

    fn list(&self, path: &str) -> Result<Option<Entries>, Stop> {
        let Some(dir) = self.resolve(path)?.filter(|dir| dir.is_dir()) else {
            return Ok(None);
        };
        let mut entries = Entries::new();
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            let name = entry.file_name().into_string().map_err(|name| {
                Stop::from(format!("{path}: the file name {name:?} is not UTF-8"))
            })?;
            entries.insert(
                name,
                if kind.is_file() {
                    Kind::File
                } else if kind.is_dir() {
                    Kind::Directory
                } else if kind.is_symlink() {
                    Kind::Link
                } else {
                    Kind::Other
                },
            );
        }
        Ok(Some(entries))
    }
}

/// A verified module ZIP, which has regular files only.
pub(super) struct Archive {
    zip: RefCell<ZipArchive<BufReader<Section>>>,
    /// The index of every file by its path in the module.
    files: BTreeMap<String, usize>,
}

impl Archive {
    /// `prefix` is that of all names.
    pub(super) fn new(mut zip: ZipArchive<BufReader<Section>>, prefix: &str) -> io::Result<Self> {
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
        })
    }

    fn list(&self, path: &str) -> Result<Option<Entries>, Stop> {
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
        Tree::Archive(Box::new(Archive::new(zip, "m@v1/").unwrap()))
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
        let tree = Tree::Directory(Directory::new(&source, "").unwrap().unwrap());
        assert_eq!(tree.list("").unwrap().unwrap()["in.go"], Kind::Link);
        assert_eq!(tree.read("in.go").unwrap(), b"a");
        assert!(tree.is_file("in.go").unwrap() && !tree.is_file("broken.go").unwrap());
        assert!(tree.read("out.go").is_err() && tree.is_file("out.go").is_err());
        assert!(Directory::new(&source, "..").is_err());
        assert!(Directory::new(&source, "none").unwrap().is_none());
    }
}
