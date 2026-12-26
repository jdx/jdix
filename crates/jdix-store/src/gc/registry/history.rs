//! Track uninterrupted time without a root, including leases that start and
//! end between observations. Only the exclusive observer consumes touches.
use super::{
    Faults, Graph, Inventory, Object, Observation, Plan, Registry, identity, invalid,
    pending_record, store, sync_directory,
};
use rustix::fs::{Mode, OFlags, open};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::Path;

pub(super) const DIRECTORY: &str = "grace-v1";
const CHECKPOINT: &str = "checkpoint";

// The store activity lock prevents observation until this change is durable.
// Multiple simultaneous readers can touch the same key. Even the reader that
// sees an existing marker must sync it before returning its guard.
pub(super) fn invalidate(registry: &Path, object: &Object) -> io::Result<()> {
    let path = registry.join(DIRECTORY);
    let dir = match store::open_private(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let marker = path.join(marker_name(&identity(object)?));
    match File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&marker)
    {
        Ok(file) => file.sync_all()?,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let (file, contents) = super::read_record(&marker)?;
            if !contents.is_empty() {
                return Err(invalid("invalid grace marker"));
            }
            file.sync_all()?;
        }
        Err(e) => return Err(e),
    }
    sync_directory(&dir)
}

fn marker_name(id: &[u8; 32]) -> String {
    format!("touch-{}", crate::identity::hex(id))
}

impl Registry {
    /// Verify an inventory and checkpoint grace periods in this registry.
    /// Pass `None` for each entry's timestamp. Unlike [Self::plan], this
    /// method persists local history, but it never removes store objects.
    /// As in [Self::plan], only candidates have their full contents hashed:
    /// see [Self::objects]. A successful plan says nothing about the
    /// contents of retained trees.
    ///
    /// Use a trustworthy clock and the same registry for all writers and
    /// consumers. Every use between observations must acquire a registry
    /// lease or durable root, including uses via external installations.
    /// Supply additional live roots in the inventory. A missing checkpoint,
    /// clock rollback or a new identity starts a fresh grace interval. If a
    /// transient root cannot be matched, reset the entire store's history.
    /// Only enable this with cooperating writers that invalidate history
    /// on registration. Signed dependencies must remain consistent for
    /// each path between observations. A returned plan is historical and
    /// never authorizes deletion.
    ///
    /// # Store compatibility and recovery
    ///
    /// The first observation can create `.mise-pkg-roots-v1/grace-v1`
    /// even if interrupted. Older scanners reject this directory. Once it
    /// exists, all new registrations must durably mark use there, even if
    /// their caller never observes the store. If marking fails, registration
    /// fails closed. Damage confined to the checkpoint blocks observation
    /// but does not prevent registration.
    ///
    /// Stop all store activity before resetting history or downgrading.
    /// For a history reset, move `grace-v1` outside the store. For a downgrade
    /// also move `narinfo-v1` outside the store if the target reader does not
    /// support it, even if either directory is empty. Sync the affected parent
    /// directories and preserve every live and retired root. Never restore
    /// stale history. Resume observations only with compatible writers and
    /// fresh authenticated evidence for every installed object.
    pub fn observe<'a>(
        &self,
        inventory: &Inventory<'a>,
        now: u64,
        grace: u64,
    ) -> io::Result<Plan<'a>> {
        if inventory
            .entries
            .iter()
            .any(|entry| entry.unreferenced_since.is_some())
        {
            return Err(invalid(
                "registry observation requires entries without history",
            ));
        }
        let observation = self.observation()?;
        let faults = &mut Faults::end();
        observation.observe(inventory, now, grace, super::candidates, faults)
    }
}

impl Observation<'_> {
    /// The candidates that `select` names are checked before the checkpoint
    /// is saved, so a pass that ends there never advances grace history.
    pub(super) fn observe<'a>(
        &self,
        inventory: &Inventory<'a>,
        now: u64,
        grace: u64,
        select: impl for<'p> Fn(&Plan<'p>) -> Vec<&'p Object>,
        faults: &mut Faults,
    ) -> io::Result<Plan<'a>> {
        let (mut graph, roots) = self.snapshot(inventory, now, faults)?;
        let registry = self.registry.store.join(super::DIRECTORY);
        let history = registry.join(DIRECTORY);
        if let Err(e) = fs::DirBuilder::new().mode(0o700).create(&history)
            && e.kind() != io::ErrorKind::AlreadyExists
        {
            return Err(e);
        }
        let dir = store::open_private(&history)?;
        sync_directory(&store::open_private(&registry)?)?;
        let touched = restore(&history, &mut graph, now)?;
        let plan = self.judge(graph, &roots, now, grace, select, faults)?;
        save(&history, &plan, now)?;
        // Never consume any marker before the new checkpoint is durable.
        // A crash can then only cause an extra reset on the next observation.
        sync_directory(&dir)?;
        for name in touched {
            fs::remove_file(history.join(name))?;
        }
        Ok(plan)
    }
}

fn restore(history: &Path, graph: &mut Graph<'_>, now: u64) -> io::Result<HashSet<String>> {
    let mut ages = read(history, graph.len(), now)?;
    let mut touched = HashSet::new();
    for entry in fs::read_dir(history)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == CHECKPOINT || (super::is_pending(&name) && entry.file_type()?.is_file()) {
            continue;
        }
        let name = name
            .into_string()
            .map_err(|_| invalid("invalid grace entry"))?;
        if !name
            .strip_prefix("touch-")
            .is_some_and(|hash| hash.len() == 64 && hash.bytes().all(|c| c.is_ascii_hexdigit()))
            || !super::read_record(&entry.path())?.1.is_empty()
        {
            return Err(invalid("invalid grace marker"));
        }
        touched.insert(name);
    }

    let mut pending = Vec::new();
    let mut matched = 0;
    for (&path, entry) in graph.iter_mut() {
        let id = identity(entry.object)?;
        let since = ages.remove(&id);
        if touched.contains(&marker_name(&id)) {
            matched += 1;
        } else {
            entry.unreferenced_since = since;
        }
        if entry.unreferenced_since.is_none() {
            pending.push(path);
        }
    }
    if matched != touched.len() || !ages.is_empty() {
        // A transient lease or a replaced identity may have referenced
        // dependencies that can no longer be reached in the current graph.
        for decision in graph.values_mut() {
            decision.unreferenced_since = None;
        }
        return Ok(touched);
    }
    // A transient root protects all of its dependencies, including cycles.
    let mut visited = HashSet::new();
    while let Some(path) = pending.pop() {
        if visited.insert(path) {
            let decision = graph.get_mut(path).expect("validated graph");
            decision.unreferenced_since = None;
            pending.extend(decision.object.references.iter().map(String::as_str));
        }
    }
    Ok(touched)
}

// The directory version fixes the format. A timestamp, zero or more
// (identity, since) pairs and a SHA-256 checksum. Missing history is safe.
const HEADER: usize = 8;
const PAIR: usize = 32 + 8;
const DIGEST: usize = 32;

fn read(history: &Path, count: usize, now: u64) -> io::Result<HashMap<[u8; 32], u64>> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let file = match open(history.join(CHECKPOINT), flags, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(rustix::io::Errno::NOENT) => return Ok(HashMap::new()),
        Err(e) => return Err(e.into()),
    };
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.nlink() != 1
        || meta.mode() & 0o077 != 0
        || meta.uid() != rustix::process::geteuid().as_raw()
    {
        return Err(invalid("unsafe grace checkpoint"));
    }
    let limit = (HEADER + DIGEST + PAIR * count) as u64;
    if meta.len() > limit {
        // The inventory shrank. Do not allocate based on a previous scan.
        return Ok(HashMap::new());
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() < HEADER + DIGEST
        || bytes.len() as u64 > limit
        || !(bytes.len() - HEADER - DIGEST).is_multiple_of(PAIR)
    {
        return Err(invalid("invalid grace checkpoint size"));
    }
    let (body, checksum) = bytes.split_at(bytes.len() - DIGEST);
    if &Sha256::digest(body)[..] != checksum {
        return Err(invalid("damaged grace checkpoint"));
    }
    let last = u64::from_be_bytes(body[..HEADER].try_into().unwrap());
    let mut ages = HashMap::new();
    if last <= now {
        for pair in body[HEADER..].as_chunks::<PAIR>().0 {
            let since = u64::from_be_bytes(pair[DIGEST..].try_into().unwrap());
            if since > last
                || ages
                    .insert(pair[..DIGEST].try_into().unwrap(), since)
                    .is_some()
            {
                return Err(invalid("invalid grace history"));
            }
        }
    }
    Ok(ages)
}

pub(super) fn save(history: &Path, plan: &Plan<'_>, now: u64) -> io::Result<()> {
    let mut bytes = now.to_be_bytes().to_vec();
    for entry in &plan.objects {
        if let Some(since) = entry.unreferenced_since {
            bytes.extend_from_slice(&identity(entry.object)?);
            bytes.extend_from_slice(&since.to_be_bytes());
        }
    }
    bytes.extend_from_slice(&Sha256::digest(&bytes));
    let mut pending = pending_record(history)?;
    pending.write_all(&bytes)?;
    pending.as_file().sync_all()?;
    pending.persist(history.join(CHECKPOINT))?;
    Ok(())
}
