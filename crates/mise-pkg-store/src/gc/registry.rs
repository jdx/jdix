use super::{Error, Graph, Inventory, Object, Plan, Root, RootKind, decide, validate};
use crate::{
    metadata,
    store::{self, StoreLock},
};
use rustix::fs::{CWD, Mode, OFlags, RenameFlags, fsync, open, renameat_with};
use rustix::io::Errno;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

const DIRECTORY: &str = ".mise-pkg-roots-v1";
const PENDING: &str = ".pending-";
const RANDOM_LEN: usize = 16;
const MAX_RECORD: u64 = 512;

fn invalid(reason: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

// A pre-rename file sync cannot persist the directory entry. On macOS
// fsync alone does not ask the device to flush its volatile write cache.
fn sync_directory(dir: &File) -> io::Result<()> {
    fsync(dir)?;
    #[cfg(target_os = "macos")]
    rustix::fs::fcntl_fullfsync(dir)?;
    Ok(())
}

/// Persistent, additive roots in a dedicated private [crate::Client::install]
/// store. Use a stable path under trusted parents and cooperating writers.
/// There is no root retirement or object removal. The registry does not
/// discover old installations or track use after a cache install returns.
/// A durable root commits to the signed metadata of the root object. Callers
/// still authenticate the full transitive inventory for every snapshot.
pub struct Registry {
    store: PathBuf,
}

/// Keep this guard alive from before using an object through publication of
/// its receipt. Each holder has an independent shared lock. Process exit or
/// dropping the last guard ends protection without removing the record.
#[must_use]
pub struct Lease<'a> {
    registry: &'a Registry,
    object: &'a Object,
    _guard: StoreLock,
}

impl Lease<'_> {
    /// Verify the installed root and persist its receipt before publishing the
    /// relocated installation. If publication subsequently fails, the extra
    /// receipt conservatively retains the tree.
    pub fn record_receipt(&self) -> io::Result<()> {
        self.registry.register(self.object, RootKind::Receipt)?;
        Ok(())
    }
}

impl Registry {
    /// Explicitly bootstrap the registry, once. Existing installations must
    /// still be supplied as external roots until reconciled. Use [Self::open]
    /// on restart so a missing registry never looks like an empty one.
    pub fn initialize(store: &Path) -> io::Result<Self> {
        let store = std::path::absolute(store.components().as_path())?;
        let dir = StoreLock::shared(store::create_private(&store)?)?;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(store.join(DIRECTORY))?;
        sync_directory(&dir.0)?;
        Ok(Self { store })
    }

    /// Open an existing registry without creating or cleaning anything.
    pub fn open(store: &Path) -> io::Result<Self> {
        let store = std::path::absolute(store.components().as_path())?;
        store::open_private(&store)?;
        store::open_private(&store.join(DIRECTORY))?;
        Ok(Self { store })
    }

    /// Lease a verified identity before installation or use. A live lease
    /// for a still-missing object prevents a complete plan.
    pub fn lease<'a>(&'a self, object: &'a Object) -> io::Result<Lease<'a>> {
        Ok(Lease {
            registry: self,
            object,
            _guard: self.register(object, RootKind::Lease)?,
        })
    }

    /// Permanently retain an authenticated offline pin and its dependencies.
    /// The root must already be installed and match the supplied metadata.
    pub fn pin(&self, object: &Object) -> io::Result<()> {
        self.register(object, RootKind::Pin)?;
        Ok(())
    }

    // Concurrent installers only add missing objects, never replace
    // published trees. Check the exact retained name even on case-folding
    // filesystems. Only a lease may precede installation.
    fn verify_installed_root(&self, object: &Object) -> io::Result<()> {
        let name = &object.store_path[metadata::PREFIX.len()..];
        for entry in fs::read_dir(&self.store)? {
            if entry?.file_name() == name {
                return store::verify_inventory_object(&self.store, object);
            }
        }
        Err(invalid("root is not installed"))
    }

    fn register(&self, object: &Object, kind: RootKind) -> io::Result<StoreLock> {
        let activity = StoreLock::shared(store::open_private(&self.store)?)?;
        let directory = self.store.join(DIRECTORY);
        let dir = store::open_private(&directory)?;
        let (name, record) = encode(kind, object)?;
        let path = directory.join(name);
        // Durable roles share a cache key. Serialize the check of the other
        // role and publication so conflicting concurrent writers cannot both
        // commit. A lease, in contrast, may expire without a durable root.
        let other = match kind {
            RootKind::Receipt => Some(RootKind::Pin),
            RootKind::Pin => Some(RootKind::Receipt),
            RootKind::Lease => None,
        };
        let dir = if let Some(other) = other {
            self.verify_installed_root(object)?;
            // A concurrent installer can have renamed the tree but not
            // yet flushed the store. Persist its name before the record.
            sync_directory(&activity.0)?;
            let guard = StoreLock::exclusive(dir)?;
            let (name, expected) = encode(other, object)?;
            match read_record(&directory.join(name)) {
                Ok((_, text)) if text == expected => {}
                Ok(_) => return Err(invalid("conflicting durable root")),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            guard
        } else {
            StoreLock::shared(dir)?
        };
        let mut pending = tempfile::Builder::new()
            .prefix(PENDING)
            .rand_bytes(RANDOM_LEN)
            .tempfile_in(&directory)?;
        pending.write_all(record.as_bytes())?;
        pending.as_file().sync_all()?;
        // Never replace a record. Other processes may hold leases on its inode.
        // A link/unlink fallback could leave two names after a crash, which
        // would violate the single-link check on every subsequent read.
        let file = match renameat_with(CWD, pending.path(), CWD, &path, RenameFlags::NOREPLACE) {
            Ok(()) => {
                pending.disable_cleanup(true);
                pending.into_file()
            }
            Err(Errno::EXIST) => {
                let (file, existing) = read_record(&path)?;
                if existing != record {
                    return Err(invalid("conflicting root record"));
                }
                file
            }
            Err(e) => return Err(e.into()),
        };
        let guard = StoreLock::shared(file)?;
        sync_directory(&dir.0)?;
        Ok(guard)
    }

    /// Dry run against caller-authenticated entries and all external roots.
    /// The caller must still attest completeness and discard uncertain grace
    /// history, including when a lease could have come and gone between scans.
    /// Returns WouldBlock during an install or root registration. Unknown
    /// files, unfinished object stages and inconsistent evidence fail closed.
    /// This validates the regular store layout, not verbatim build inputs.
    pub fn plan<'a>(
        &self,
        inventory: &Inventory<'a>,
        now: u64,
        grace: u64,
    ) -> io::Result<Plan<'a>> {
        if !inventory.complete {
            return Err(invalid(Error::Incomplete));
        }
        // New leases cannot start under this lock. Concurrent drops can
        // only over-retain objects until the next snapshot.
        let _activity = StoreLock::try_exclusive(store::open_private(&self.store)?)?;
        let graph = validate(inventory.entries, now).map_err(invalid)?;
        let mut missing: BTreeSet<_> = graph.keys().copied().collect();
        for entry in fs::read_dir(&self.store)? {
            let name = entry?.file_name();
            if name == DIRECTORY {
                continue;
            }
            let name = name.to_str().ok_or_else(|| invalid(Error::Incomplete))?;
            if !missing.remove(format!("{}{name}", metadata::PREFIX).as_str()) {
                return Err(invalid(Error::Incomplete));
            }
        }
        if !missing.is_empty() {
            return Err(invalid(Error::Incomplete));
        }
        let mut roots = inventory.roots.to_vec();
        self.read_roots(&graph, &mut roots)?;
        for entry in inventory.entries {
            store::verify_inventory_object(&self.store, entry.object)?;
        }
        decide(graph, &roots, now, grace).map_err(invalid)
    }

    fn read_roots<'a>(&self, graph: &Graph<'a>, roots: &mut Vec<Root<'a>>) -> io::Result<()> {
        let directory = self.store.join(DIRECTORY);
        store::open_private(&directory)?;
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let name = entry.file_name();
            let bytes = name.as_encoded_bytes();
            let pending = bytes
                .strip_prefix(PENDING.as_bytes())
                .is_some_and(|suffix| {
                    suffix.len() == RANDOM_LEN && suffix.iter().all(u8::is_ascii_alphanumeric)
                });
            if !entry.file_type()?.is_file() {
                return Err(invalid("unexpected root registry entry"));
            }
            let (file, record) = read_record(&entry.path())?;
            if pending {
                // An interrupted write cannot commit a root. Only private,
                // regular staging files are eligible for this exception.
                continue;
            }
            let mut fields = record.split('\n');
            let kind = match fields.next() {
                Some("lease") => RootKind::Lease,
                Some("receipt") => RootKind::Receipt,
                Some("pin") => RootKind::Pin,
                _ => return Err(invalid("unknown root kind")),
            };
            let path = fields.next().unwrap_or_default();
            if kind == RootKind::Lease {
                if name != lease_name(&record).as_str() {
                    return Err(invalid("invalid lease record"));
                }
                match StoreLock::try_exclusive(file) {
                    Ok(_idle) => continue,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(e) => return Err(e),
                }
            }
            let object = graph
                .get(path)
                .ok_or_else(|| invalid(Error::Missing(path.to_owned())))?
                .object;
            let (expected_name, expected) = encode(kind, object)?;
            if name != expected_name.as_str() || record != expected {
                return Err(invalid("registered root disagrees with signed metadata"));
            }
            roots.push(Root {
                kind,
                store_path: &object.store_path,
                nar_hash: &object.nar_hash,
            });
        }
        Ok(())
    }
}

fn encode(kind: RootKind, object: &Object) -> io::Result<(String, String)> {
    let path = &object.store_path;
    let hash = &object.nar_hash;
    let key = metadata::path_hash(path).ok_or_else(|| invalid("invalid root path"))?;
    if !hash.strip_prefix("sha256:").is_some_and(metadata::digest)
        || !(1..=1 << 30).contains(&object.nar_size)
        || object.references.windows(2).any(|pair| pair[0] >= pair[1])
    {
        return Err(invalid("invalid root metadata"));
    }

    // NAR bytes alone do not commit to declared references. Bind the signed
    // size and ordered reference list too, without storing unbounded lists.
    let mut digest = Sha256::new_with_prefix(object.nar_size.to_be_bytes());
    for reference in &object.references {
        if metadata::path_hash(reference).is_none() {
            return Err(invalid("invalid root reference"));
        }
        digest.update(reference.as_bytes());
        digest.update([0]);
    }
    let tag = match kind {
        RootKind::Receipt => "receipt",
        RootKind::Pin => "pin",
        RootKind::Lease => "lease",
    };
    let record = format!("{tag}\n{path}\n{hash}\n{:x}\n", digest.finalize());
    let name = if kind == RootKind::Lease {
        lease_name(&record)
    } else {
        format!("{tag}-{key}")
    };
    Ok((name, record))
}

fn lease_name(record: &str) -> String {
    format!("lease-{:x}", Sha256::digest(record.as_bytes()))
}

fn read_record(path: &Path) -> io::Result<(File, String)> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let file = File::from(open(path, flags, Mode::empty())?);
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.uid() != rustix::process::geteuid().as_raw()
        || meta.nlink() != 1
        || meta.mode() & 0o077 != 0
        || meta.len() > MAX_RECORD
    {
        return Err(invalid("unsafe root record"));
    }
    let mut text = String::new();
    (&file).take(MAX_RECORD + 1).read_to_string(&mut text)?;
    Ok((file, text))
}
