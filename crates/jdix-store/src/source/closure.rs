use super::{MAX_PATH, invalid};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{self, Read};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod verify;
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod verify {
    use super::{ClosureSize, Node};
    use std::{fs::File, io, path::Path};

    pub(super) fn open_file(_: &Path) -> io::Result<File> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(super) fn index(_: &Path, _: &str, _: ClosureSize) -> io::Result<(Node, ClosureSize)> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

const STORE: &str = "/nix/store/";
const MAX_LINKS: usize = 40;

/// One unrelocated store object kept in a private directory.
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
/// gigabytes. The first lookup in an object reads it completely, checks it
/// against its NAR hash and keeps an index of its tree. Every answer comes
/// from that index, and file contents must match the digest it holds. An
/// object that is removed or changed on disk can thus make a read fail, but
/// never changes an answer. Clones share the indexes. A lookup never leaves
/// the closure: a link is followed by its original store path, never through
/// the host.
#[derive(Clone, Debug, Default)]
pub struct ClosureFiles(Arc<BTreeMap<String, Slot>>);

#[derive(Debug)]
struct Slot {
    object: ClosureObject,
    index: OnceLock<(Node, ClosureSize)>,
}

impl Slot {
    // An object over `max` is `QuotaExceeded`. The walk stops, and drops its
    // index, at one entry too many or before it reads a byte too many.
    fn index(&self, max: ClosureSize) -> io::Result<&(Node, ClosureSize)> {
        if let Some(index) = self.index.get() {
            let size = index.1;
            return match size.entries <= max.entries && size.bytes <= max.bytes {
                true => Ok(index),
                false => Err(io::ErrorKind::QuotaExceeded.into()),
            };
        }
        let index =
            verify::index(&self.object.path, &self.object.nar_hash, max).map_err(|error| {
                match error.kind() {
                    io::ErrorKind::QuotaExceeded => error,
                    _ => removed(error),
                }
            })?;
        Ok(self.index.get_or_init(|| index))
    }
}

// Part of an object whose NAR hash was checked. Names and link targets can
// be non-UTF-8.
#[derive(Debug)]
enum Node {
    Directory(BTreeMap<Box<[u8]>, Node>),
    Regular { len: u64, sha256: [u8; 32] },
    Symlink(Box<[u8]>),
}

impl Node {
    fn entry(&self) -> ClosureEntry {
        match self {
            Self::Directory(_) => ClosureEntry::Directory,
            Self::Regular { .. } => ClosureEntry::Regular,
            Self::Symlink(_) => ClosureEntry::Symlink,
        }
    }
}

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

/// The size of a [ClosureFiles] object, or a bound on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClosureSize {
    /// Entries, with the root. The index of the object keeps them in memory.
    pub entries: usize,
    /// Bytes of the object's NAR, which building the index reads and hashes.
    pub bytes: u64,
}

impl ClosureSize {
    /// A bound that admits every object.
    pub const MAX: Self = Self {
        entries: usize::MAX,
        bytes: u64::MAX,
    };
}

/// Work that a [ClosureFiles] lookup reports.
pub enum ClosureVisit<'a> {
    /// The lookup is about to consult this object, which can read it to build
    /// an index and keep that. Lower the size to the largest object allowed.
    /// The lookup of a larger object is `QuotaExceeded`.
    Index(&'a ClosureObject, &'a mut ClosureSize),
    /// The lookup consults this object, which matches its NAR hash and has
    /// this size, whether or not this lookup built the index.
    Object(&'a str, &'a ClosureObject, ClosureSize),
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
    // The entry and the directories above it, from the object's root.
    nodes: Vec<&'a Node>,
}

impl ClosureFiles {
    /// Bind each original store path to its object.
    pub fn new(objects: BTreeMap<String, ClosureObject>) -> Self {
        let slot = |object| Slot {
            object,
            index: OnceLock::new(),
        };
        Self(Arc::new(
            objects
                .into_iter()
                .map(|(store_path, object)| (store_path, slot(object)))
                .collect(),
        ))
    }

    /// The object at a complete original store path.
    pub fn object(&self, store_path: &str) -> Option<&ClosureObject> {
        self.0.get(store_path).map(|slot| &slot.object)
    }

    /// Find `path`, relative and possibly empty, inside `store_path`. Links
    /// can lead to other objects of the closure. The final link is followed
    /// only with `follow_final`. `NotFound` and `NotADirectory` describe the
    /// entry. A path or link that leaves the closure is `InvalidData`. An
    /// object that is gone or doesn't match its NAR hash is `Other`.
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
                    found.nodes.pop();
                    continue;
                }
                (name, None) => {
                    let (store_path, slot) = self
                        .0
                        .get_key_value(&format!("{STORE}{name}"))
                        .ok_or_else(outside)?;
                    let mut max = ClosureSize::MAX;
                    visit(ClosureVisit::Index(&slot.object, &mut max))?;
                    let (root, size) = slot.index(max)?;
                    visit(ClosureVisit::Object(store_path, &slot.object, *size))?;
                    at = Some(ClosureLocation {
                        store_path,
                        object: &slot.object,
                        path: String::new(),
                        entry: root.entry(),
                        nodes: vec![root],
                    });
                }
                (name, Some(found)) => {
                    let Some(Node::Directory(children)) = found.nodes.last() else {
                        return Err(io::ErrorKind::NotADirectory.into());
                    };
                    let node = children
                        .get(name.as_bytes())
                        .ok_or(io::ErrorKind::NotFound)?;
                    if let Node::Symlink(target) = node
                        && (follow_final || !pending.is_empty())
                    {
                        links += 1;
                        if links > MAX_LINKS {
                            return Err(invalid("too many source links"));
                        }
                        let target = std::str::from_utf8(target)
                            .ok()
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
                    found.entry = node.entry();
                    found.nodes.push(node);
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
        let Some(Node::Directory(children)) = dir.nodes.last() else {
            return Err(io::ErrorKind::NotADirectory.into());
        };
        children
            .iter()
            .map(|(name, node)| {
                let name =
                    std::str::from_utf8(name).map_err(|_| invalid("non-UTF-8 directory entry"))?;
                visit(name.len())?;
                Ok((name.to_owned(), node.entry()))
            })
            .collect()
    }

    /// The contents of a resolved regular file. `admit` sees the size before
    /// anything is read. Contents that changed since the object was checked
    /// are an error.
    pub fn read(
        &self,
        file: &ClosureLocation<'_>,
        admit: impl FnOnce(u64) -> io::Result<()>,
    ) -> io::Result<Vec<u8>> {
        let Some(Node::Regular { len, sha256 }) = file.nodes.last() else {
            return Err(invalid("expected a regular source file"));
        };
        admit(*len)?;
        // Joining an empty path would add a slash to an object that is a file.
        let mut host = file.object.path.clone();
        if !file.path.is_empty() {
            host.push(&file.path);
        }
        let mut bytes = Vec::new();
        verify::open_file(&host)
            .and_then(|host| host.take(len + 1).read_to_end(&mut bytes))
            .map_err(removed)?;
        if Sha256::digest(&bytes)[..] != sha256[..] {
            return Err(removed(io::Error::other("the file changed")));
        }
        Ok(bytes)
    }
}

// Keep a failure of the host apart from the answer that an entry is missing.
fn removed(error: io::Error) -> io::Error {
    io::Error::other(format!("cannot read a closure object: {error}"))
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use crate::source::SourceSnapshot;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::Path;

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
                    let nar = SourceSnapshot::capture_output(&path).unwrap();
                    let object = ClosureObject {
                        path,
                        nar_hash: nar.index().unwrap().nix_nar_hash(),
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
                if let ClosureVisit::Object(path, ..) = visit {
                    seen.push(path.to_owned());
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(seen, [TOP, LOW]);
        let stopped = files.resolve(TOP, "low/data", true, |visit| match visit {
            ClosureVisit::Object(LOW, ..) => Err(io::ErrorKind::QuotaExceeded.into()),
            _ => Ok(()),
        });
        assert_eq!(stopped.err().unwrap().kind(), io::ErrorKind::QuotaExceeded);
    }

    #[test]
    fn an_object_over_the_bound_leaves_no_index() {
        let dir = tempfile::tempdir().unwrap();
        let files = closure(dir.path());
        let find = |entries, bytes| {
            let mut counted = None;
            files
                .resolve(LOW, "data", true, |visit| {
                    match visit {
                        ClosureVisit::Index(_, max) => *max = ClosureSize { entries, bytes },
                        ClosureVisit::Object(_, _, size) => counted = Some(size),
                        ClosureVisit::Bytes(_) => {}
                    }
                    Ok(())
                })
                .map(|_| counted.unwrap())
                .map_err(|error| error.kind())
        };
        let indexed = || files.0[LOW].index.get().is_some();
        // The root, `data`, `lib` and its three entries, and the whole NAR.
        let snapshot = SourceSnapshot::capture_output(&dir.path().join("b")).unwrap();
        let size = ClosureSize {
            entries: 6,
            bytes: snapshot.index().unwrap().nar_size() as u64,
        };
        let over = [(0, u64::MAX), (1, u64::MAX), (5, u64::MAX)]
            .into_iter()
            .chain([0, 1, 100, size.bytes - 1].map(|bytes| (6, bytes)));
        for (entries, bytes) in over.clone() {
            assert_eq!(find(entries, bytes), Err(io::ErrorKind::QuotaExceeded));
            assert!(!indexed(), "{entries} {bytes}");
        }
        assert_eq!(find(6, size.bytes), Ok(size));
        assert!(indexed());
        // An index that another lookup built counts the same.
        for (entries, bytes) in over {
            assert_eq!(find(entries, bytes), Err(io::ErrorKind::QuotaExceeded));
        }
        assert_eq!(find(6, size.bytes), Ok(size));
    }

    #[test]
    fn contents_are_sized_before_reading() {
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
        assert_eq!(
            files.read(&find("file").unwrap(), |_| Ok(())).unwrap(),
            b"file"
        );
    }

    #[test]
    fn an_object_must_match_its_hash_before_the_first_answer() {
        type Change = fn(&Path);
        let changes: [Change; 7] = [
            |low| fs::write(low.join("data"), "DATA").unwrap(),
            |low| fs::write(low.join("lib/new"), "").unwrap(),
            |low| fs::remove_file(low.join("lib/a")).unwrap(),
            |low| fs::rename(low.join("lib/a"), low.join("lib/c")).unwrap(),
            |low| {
                let mode = fs::Permissions::from_mode(0o755);
                fs::set_permissions(low.join("data"), mode).unwrap();
            },
            |low| {
                fs::rename(low.join("lib"), low.join("../moved")).unwrap();
                symlink("../moved", low.join("lib")).unwrap();
            },
            |low| fs::remove_dir_all(low).unwrap(),
        ];
        for change in changes {
            let dir = tempfile::tempdir().unwrap();
            let files = closure(dir.path());
            change(&dir.path().join("b"));
            for path in ["abs", "low", "low/none"] {
                let error = files.resolve(TOP, path, true, |_| Ok(())).err().unwrap();
                assert_eq!(error.kind(), io::ErrorKind::Other, "{path}: {error}");
            }
            assert!(files.resolve(TOP, "lib/own", true, |_| Ok(())).is_ok());
        }
    }

    #[test]
    fn a_later_change_can_fail_a_read_but_never_alters_an_answer() {
        let dir = tempfile::tempdir().unwrap();
        let files = closure(dir.path());
        let low = dir.path().join("b");
        let find = |path| files.resolve(LOW, path, true, |_| Ok(())).unwrap();
        let listed = files.read_dir(&find("lib"), |_| Ok(())).unwrap();
        let read = || files.clone().read(&find("data"), |_| Ok(()));
        for change in ["DATA", "dat", "data and more"] {
            fs::write(low.join("data"), change).unwrap();
            assert_eq!(read().unwrap_err().kind(), io::ErrorKind::Other);
        }
        fs::remove_file(low.join("data")).unwrap();
        fs::write(dir.path().join("same"), "data").unwrap();
        symlink("../same", low.join("data")).unwrap();
        assert!(read().is_err());
        fs::remove_dir_all(&low).unwrap();
        assert!(read().is_err());
        assert_eq!(files.read_dir(&find("lib"), |_| Ok(())).unwrap(), listed);
        fs::create_dir(&low).unwrap();
        fs::write(low.join("data"), "data").unwrap();
        assert_eq!(read().unwrap(), b"data");
    }
}
