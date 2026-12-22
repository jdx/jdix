use super::{MAX_PATH, invalid};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

const STORE: &str = "/nix/store/";
const MAX_LINKS: usize = 40;

/// One verified, unrelocated store object kept in a private directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClosureObject {
    /// Private path of the object root, a directory or a regular file.
    pub path: PathBuf,
    /// The object's NAR hash in Nix's `sha256:<base32>` format.
    pub nar_hash: String,
    /// Complete store paths that this object references.
    pub references: BTreeSet<String>,
}

/// The runtime closure of a realized output, for reads during evaluation.
///
/// Files are looked up and read only on demand, since a closure can hold
/// gigabytes. The caller must have verified every object, and must keep the
/// objects in place and unchanged for as long as this value is used, as for
/// a build that mounts them. A lookup never leaves the closure: a link is
/// followed by its original store path, never through the host.
#[derive(Clone, Debug, Default)]
pub struct ClosureFiles(BTreeMap<String, ClosureObject>);

/// The type of an entry in a [ClosureFiles] object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClosureEntry {
    /// A directory.
    Directory,
    /// A regular file.
    Regular,
    /// A symbolic link.
    Symlink,
}

/// Work that a [ClosureFiles] lookup reports before it does it.
pub enum ClosureVisit<'a> {
    /// The lookup consults this object.
    Object(&'a str, &'a ClosureObject),
    /// The lookup processes this many bytes of names.
    Bytes(usize),
}

/// An entry that [ClosureFiles::resolve] found.
pub struct ClosureLocation<'a> {
    /// Original store path of the object that holds the entry.
    pub store_path: &'a str,
    /// The object that holds the entry.
    pub object: &'a ClosureObject,
    /// Path of the entry in its object, without links. Empty for the root.
    pub path: String,
    /// The entry's type.
    pub entry: ClosureEntry,
}

impl ClosureFiles {
    /// Bind each original store path to its verified object.
    pub fn new(objects: BTreeMap<String, ClosureObject>) -> Self {
        Self(objects)
    }

    /// The object at a complete original store path.
    pub fn object(&self, store_path: &str) -> Option<&ClosureObject> {
        self.0.get(store_path)
    }

    /// Find `path`, relative and possibly empty, inside `store_path`. Links
    /// can lead to other objects of the closure. The final link is followed
    /// only with `follow_final`. `NotFound` and `NotADirectory` describe the
    /// entry. A path or link that leaves the closure is `InvalidData`.
    pub fn resolve(
        &self,
        store_path: &str,
        path: &str,
        follow_final: bool,
        mut visit: impl FnMut(ClosureVisit<'_>) -> io::Result<()>,
    ) -> io::Result<ClosureLocation<'_>> {
        let outside = || invalid("path leaves the output's closure");
        if path.len() > MAX_PATH {
            return Err(invalid("invalid closure path"));
        }
        let name = store_path.strip_prefix(STORE).ok_or_else(outside)?;
        let mut pending = VecDeque::from([name.to_owned()]);
        if !path.is_empty() {
            pending.extend(path.split('/').map(Into::into));
        }
        // `None` stands for the store directory itself.
        let mut at: Option<ClosureLocation<'_>> = None;
        let mut links = 0;
        while let Some(part) = pending.pop_front() {
            visit(ClosureVisit::Bytes(part.len() + 1))?;
            if let Some(found) = &at
                && found.entry != ClosureEntry::Directory
            {
                return Err(io::ErrorKind::NotADirectory.into());
            }
            match (part.as_str(), &mut at) {
                ("" | ".", _) => continue,
                ("..", None) => return Err(outside()),
                ("..", Some(found)) if found.path.is_empty() => {
                    at = None;
                    continue;
                }
                ("..", Some(found)) => {
                    found
                        .path
                        .truncate(found.path.rfind('/').unwrap_or_default());
                    continue;
                }
                (name, None) => {
                    let (store_path, object) = self
                        .0
                        .get_key_value(&format!("{STORE}{name}"))
                        .ok_or_else(outside)?;
                    visit(ClosureVisit::Object(store_path, object))?;
                    // A missing root means that the object was removed, not
                    // that the evaluated path doesn't exist.
                    let entry = kind(&object.path).map_err(removed)?;
                    if entry == ClosureEntry::Symlink {
                        return Err(invalid("closure object is a symlink"));
                    }
                    at = Some(ClosureLocation {
                        store_path,
                        object,
                        path: String::new(),
                        entry,
                    });
                }
                (name, Some(found)) => {
                    let dir = found.object.path.join(&found.path);
                    // The host may ignore case or normalize names, so take
                    // the name from the listing.
                    let mut listed = false;
                    for child in std::fs::read_dir(&dir).map_err(removed)? {
                        let child = child?.file_name();
                        visit(ClosureVisit::Bytes(child.len()))?;
                        if child == name {
                            listed = true;
                            break;
                        }
                    }
                    if !listed {
                        return Err(io::ErrorKind::NotFound.into());
                    }
                    let host = dir.join(name);
                    let entry = kind(&host).map_err(removed)?;
                    if entry == ClosureEntry::Symlink && (follow_final || !pending.is_empty()) {
                        links += 1;
                        if links > MAX_LINKS {
                            return Err(invalid("too many source links"));
                        }
                        let target = std::fs::read_link(&host).map_err(removed)?;
                        let target = target
                            .to_str()
                            .filter(|target| !target.is_empty() && target.len() <= MAX_PATH)
                            .ok_or_else(|| invalid("invalid source link"))?;
                        visit(ClosureVisit::Bytes(target.len() + pending.len()))?;
                        if pending.iter().map(|part| part.len() + 1).sum::<usize>() + target.len()
                            > 2 * MAX_PATH
                        {
                            return Err(invalid("invalid source link"));
                        }
                        let relative = if target.starts_with('/') {
                            at = None;
                            target.strip_prefix(STORE).ok_or_else(outside)?
                        } else {
                            target
                        };
                        for part in relative.rsplit('/') {
                            pending.push_front(part.into());
                        }
                        continue;
                    }
                    if !found.path.is_empty() {
                        found.path.push('/');
                    }
                    found.path.push_str(name);
                    found.entry = entry;
                }
            }
        }
        at.ok_or_else(outside)
    }

    /// The names and types in a resolved directory, in byte order.
    pub fn read_dir(
        &self,
        dir: &ClosureLocation<'_>,
        mut visit: impl FnMut(usize) -> io::Result<()>,
    ) -> io::Result<Vec<(String, ClosureEntry)>> {
        let host = dir.object.path.join(&dir.path);
        let mut entries = Vec::new();
        for child in std::fs::read_dir(&host).map_err(removed)? {
            let name = child?
                .file_name()
                .into_string()
                .map_err(|_| invalid("non-UTF-8 directory entry"))?;
            visit(name.len())?;
            let entry = kind(&host.join(&name)).map_err(removed)?;
            entries.push((name, entry));
        }
        entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        Ok(entries)
    }

    /// The contents of a resolved regular file. `admit` sees the size before
    /// anything is read.
    pub fn read(
        &self,
        file: &ClosureLocation<'_>,
        admit: impl FnOnce(u64) -> io::Result<()>,
    ) -> io::Result<Vec<u8>> {
        if file.entry != ClosureEntry::Regular {
            return Err(invalid("expected a regular source file"));
        }
        let host = std::fs::File::open(file.object.path.join(&file.path)).map_err(removed)?;
        let len = host.metadata()?.len();
        admit(len)?;
        let mut bytes = Vec::new();
        host.take(len + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 != len {
            return Err(io::Error::other("closure file changed while being read"));
        }
        Ok(bytes)
    }
}

fn kind(path: &Path) -> io::Result<ClosureEntry> {
    let kind = std::fs::symlink_metadata(path)?.file_type();
    if kind.is_dir() {
        Ok(ClosureEntry::Directory)
    } else if kind.is_file() {
        Ok(ClosureEntry::Regular)
    } else if kind.is_symlink() {
        Ok(ClosureEntry::Symlink)
    } else {
        Err(io::Error::other("unsupported closure file type"))
    }
}

// Keep a failure of the host apart from the answer that an entry is missing.
fn removed(error: io::Error) -> io::Error {
    io::Error::other(format!("cannot read a closure object: {error}"))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    const TOP: &str = "/nix/store/00000000000000000000000000000001-top";
    const LOW: &str = "/nix/store/00000000000000000000000000000002-low";
    const FILE: &str = "/nix/store/00000000000000000000000000000003-file";

    fn closure(dir: &Path) -> ClosureFiles {
        let top = dir.join("a");
        let low = dir.join("b");
        fs::create_dir_all(top.join("lib")).unwrap();
        fs::create_dir_all(low.join("lib/inner")).unwrap();
        fs::write(top.join("lib/own"), "own").unwrap();
        fs::write(low.join("data"), "data").unwrap();
        fs::write(low.join("lib/B"), "").unwrap();
        fs::write(low.join("lib/a"), "").unwrap();
        fs::write(dir.join("c"), "file").unwrap();
        for (target, name) in [
            (format!("{LOW}/data"), "abs"),
            (LOW.into(), "low"),
            (format!("{LOW}/"), "slash"),
            (format!("{LOW}/data/"), "notdir"),
            (format!("{}/data", LOW.replace("/nix/store", "..")), "up"),
            (format!("{LOW}/none"), "dangling"),
            (FILE.into(), "file"),
            ("/etc/hostname".into(), "etc"),
            ("../../etc".into(), "escape"),
            ("/nix/store".into(), "store"),
            (format!("{STORE}{}-other", "4".repeat(32)), "other"),
            ("loop".into(), "loop"),
            ("lib/own".into(), "rel"),
        ] {
            symlink(target, top.join(name)).unwrap();
        }
        ClosureFiles::new(
            [(TOP, top), (LOW, low), (FILE, dir.join("c"))]
                .map(|(store_path, path)| {
                    let object = ClosureObject {
                        path,
                        nar_hash: String::new(),
                        references: BTreeSet::new(),
                    };
                    (store_path.into(), object)
                })
                .into(),
        )
    }

    #[test]
    fn links_lead_to_other_objects_but_never_outside_the_closure() {
        let dir = tempfile::tempdir().unwrap();
        let files = closure(dir.path());
        let find = |path: &str, follow| {
            files
                .resolve(TOP, path, follow, |_| Ok(()))
                .map(|found| (found.store_path.to_owned(), found.path, found.entry))
                .map_err(|error| error.kind())
        };
        use ClosureEntry::{Directory, Regular, Symlink};
        for (path, store_path, name, entry) in [
            ("", TOP, "", Directory),
            ("lib/own", TOP, "lib/own", Regular),
            ("rel", TOP, "lib/own", Regular),
            ("abs", LOW, "data", Regular),
            ("up", LOW, "data", Regular),
            ("low", LOW, "", Directory),
            ("slash", LOW, "", Directory),
            ("low/lib/a", LOW, "lib/a", Regular),
            ("file", FILE, "", Regular),
        ] {
            let expected = (store_path.to_owned(), name.to_owned(), entry);
            assert_eq!(find(path, true), Ok(expected), "{path}");
        }
        for path in ["abs", "etc", "dangling", "loop"] {
            let expected = (TOP.to_owned(), path.to_owned(), Symlink);
            assert_eq!(find(path, false), Ok(expected), "{path}");
        }
        for (path, error) in [
            ("none", io::ErrorKind::NotFound),
            ("LIB", io::ErrorKind::NotFound),
            ("dangling", io::ErrorKind::NotFound),
            ("low/none/x", io::ErrorKind::NotFound),
            ("lib/own/x", io::ErrorKind::NotADirectory),
            ("notdir", io::ErrorKind::NotADirectory),
            ("file/x", io::ErrorKind::NotADirectory),
            ("etc", io::ErrorKind::InvalidData),
            ("escape", io::ErrorKind::InvalidData),
            ("store", io::ErrorKind::InvalidData),
            ("other", io::ErrorKind::InvalidData),
            ("loop", io::ErrorKind::InvalidData),
        ] {
            assert_eq!(find(path, true), Err(error), "{path}");
        }
        assert!(files.resolve(FILE, "", true, |_| Ok(())).is_ok());
        assert!(files.resolve("/etc", "", true, |_| Ok(())).is_err());
    }

    #[test]
    fn lookups_report_every_object_and_stop_when_refused() {
        let dir = tempfile::tempdir().unwrap();
        let files = closure(dir.path());
        let mut seen = Vec::new();
        files
            .resolve(TOP, "low/data", true, |visit| {
                if let ClosureVisit::Object(path, _) = visit {
                    seen.push(path.to_owned());
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(seen, [TOP, LOW]);
        let stopped = files.resolve(TOP, "low/data", true, |visit| match visit {
            ClosureVisit::Object(LOW, _) => Err(io::ErrorKind::QuotaExceeded.into()),
            _ => Ok(()),
        });
        assert_eq!(stopped.err().unwrap().kind(), io::ErrorKind::QuotaExceeded);
    }

    #[test]
    fn contents_are_sized_before_reading_and_a_removed_object_is_not_absence() {
        let dir = tempfile::tempdir().unwrap();
        let files = closure(dir.path());
        let find = |path| files.resolve(TOP, path, true, |_| Ok(()));
        let listed = files.read_dir(&find("low/lib").unwrap(), |_| Ok(()));
        assert_eq!(
            listed.unwrap(),
            [
                ("B".into(), ClosureEntry::Regular),
                ("a".into(), ClosureEntry::Regular),
                ("inner".into(), ClosureEntry::Directory),
            ]
        );
        let data = find("abs").unwrap();
        assert_eq!(files.read(&data, |_| Ok(())).unwrap(), b"data");
        let refused = files.read(&data, |len| {
            assert_eq!(len, 4);
            Err(io::ErrorKind::QuotaExceeded.into())
        });
        assert_eq!(refused.unwrap_err().kind(), io::ErrorKind::QuotaExceeded);
        assert!(files.read(&find("low").unwrap(), |_| Ok(())).is_err());
        fs::remove_dir_all(dir.path().join("b")).unwrap();
        let error = find("abs").err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::Other);
    }
}
