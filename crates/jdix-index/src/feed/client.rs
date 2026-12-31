//! Read one verified installer shard per request through the index root and
//! one bucket. The transport and clock belong to the host. Never hold the
//! publication lock during a callback.

mod cache;

use super::{Checkpoint, Error, Snapshot};
use crate::tree::{BUCKET_LIMIT, ROOT_LIMIT};
use crate::{SHARD_LIMIT, Shard, digest};
use cache::{Cache, Object};
use jdix_core::progress::Task;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error(transparent)]
    Feed(#[from] Error),
    #[error(transparent)]
    Index(#[from] crate::Error),
    /// An offline lookup verified the current root and local history. The
    /// tool's listed bucket, or the listed shard in its verified bucket, has
    /// never been accepted in this key namespace.
    #[error("verified feed object has not been fetched")]
    Unfetched,
    #[error("feed I/O: {0}")]
    Io(#[from] io::Error),
}

/// A saved index file whose contents fail verification, when nothing could
/// download it again. It is the source of a [ClientError::Io] of the kind
/// [io::ErrorKind::InvalidData].
#[derive(Debug, thiserror::Error)]
#[error("saved index file {} is damaged: {reason}", .path.display())]
pub struct DamagedFile {
    path: PathBuf,
    reason: String,
}

impl DamagedFile {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

type Result<T> = std::result::Result<T, ClientError>;

enum Lookup {
    Found(Shard),
    Absent,
    /// The cache path prefix and digest of a listed object never fetched.
    Unfetched(&'static str, [u8; 32]),
}

impl Lookup {
    fn shard(self) -> Result<Shard> {
        match self {
            Self::Found(shard) => Ok(shard),
            Self::Absent => Err(crate::Error::Missing.into()),
            Self::Unfetched(..) => Err(ClientError::Unfetched),
        }
    }
}

/// A single trusted feed. Use an absolute, private, persistent directory
/// under trusted parents. Keep it outside project-controlled and evictable
/// caches. Both key and minimum must come from an independent trust channel.
pub struct Client {
    key: [u8; 32],
    prefix: String,
    cache: Cache,
    minimum: Checkpoint,
}

impl Client {
    /// Bind to the publisher's key namespace without creating or resetting state.
    pub fn new(root: &Path, key: [u8; 32], minimum: Checkpoint) -> Self {
        let id = digest(&key);
        Self {
            key,
            prefix: format!("v1/{id}"),
            cache: Cache::new(root.join(id)),
            minimum,
        }
    }

    /// Explicit first use only. The parent must exist. Refuse any existing
    /// namespace, even one with damaged state. Never retry a failed read by
    /// initializing again.
    pub fn initialize(&self) -> Result<()> {
        self.cache.initialize(&self.minimum)
    }

    /// The effective rollback floor, including any newer independently
    /// provisioned minimum. A conflicting hash at the same sequence fails.
    pub fn checkpoint(&self) -> Result<Checkpoint> {
        let floor = self.floor()?;
        self.cache.sync()?;
        Ok(floor)
    }

    fn floor(&self) -> Result<Checkpoint> {
        let saved = self.cache.checkpoint()?;
        if saved.sequence() < self.minimum.sequence() {
            return Ok(self.minimum.clone());
        }
        saved.check_floor(&self.minimum)?;
        Ok(saved)
    }

    /// Fetch the channel pointer and any missing immutable objects. The host
    /// supplies trusted Unix seconds and a streaming reader for each relative
    /// path. Require successful responses, a fixed origin and bounded timeouts.
    /// A saved object that fails verification counts as missing: it is fetched
    /// once more, verified and replaced. The checkpoint and its history are
    /// never repaired.
    /// A failed refresh never substitutes the previous selection. A final
    /// sync error can leave the new checkpoint visible. Once storage recovers,
    /// read [Self::checkpoint] and use [Self::current] for each required shard.
    /// A verified [crate::Error::Missing] also persists the signed proof,
    /// including the tool's bucket, and advances the checkpoint even though
    /// there is no shard to return.
    /// Never restore the old floor after an uncertain commit.
    pub fn refresh<R: Read>(
        &self,
        tool: &str,
        system: &str,
        now: u64,
        mut fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Shard> {
        let task = Task::start(format!("refreshing the package index for {tool}"));
        let lookup = self
            .load(tool, system, now, true, |path| {
                task.message(path);
                fetch(path).map(Some)
            })?
            .0;
        // A verified absence is a finished lookup, not a failed one.
        task.finish();
        lookup.shard()
    }

    /// Use the accepted checkpoint without consulting the channel. Fetch
    /// missing or damaged immutable objects only. Match exact locks with select_locked
    /// in the root crate before installing.
    pub fn current<R: Read>(
        &self,
        tool: &str,
        system: &str,
        now: u64,
        mut fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Shard> {
        let task = Task::start(format!("looking up {tool} in the package index"));
        let lookup = self
            .load(tool, system, now, false, |path| {
                task.message(path);
                fetch(path).map(Some)
            })?
            .0;
        // A verified absence is a finished lookup, not a failed one.
        task.finish();
        lookup.shard()
    }

    /// Offline only. Missing, corrupt or expired metadata is an error. For a
    /// damaged object it has a [DamagedFile].
    pub fn cached(&self, tool: &str, system: &str, now: u64) -> Result<Shard> {
        self.read_cached(tool, system, || Ok(now))
    }

    /// Reopen the accepted shard offline immediately before use. Supply a
    /// trusted clock in Unix seconds. It runs before verification and again
    /// after cache synchronization, outside the publication lock.
    ///
    /// Match the independent request and full saved lock inside `consume`.
    /// Only a borrow is provided, so an installer cannot return the verified
    /// shard for later use. A returned record alone is not authorization.
    /// This checks a point in time. Another writer can advance the checkpoint
    /// during the callback. [crate::Error::Missing] proves absence from the
    /// tool's verified bucket. [ClientError::Unfetched] is specific to offline
    /// reads of a listed but never accepted bucket or shard. Neither
    /// authorizes a different source for a lock.
    ///
    /// ```compile_fail
    /// # use jdix_index::feed::Client;
    /// # fn example(client: &Client) {
    /// let escaped = client.with_cached("demo", "x86_64-linux", || Ok(150), |s| s);
    /// # }
    /// ```
    pub fn with_cached<T>(
        &self,
        tool: &str,
        system: &str,
        clock: impl FnMut() -> io::Result<u64>,
        consume: impl FnOnce(&Shard) -> T,
    ) -> Result<T> {
        Ok(consume(&self.read_cached(tool, system, clock)?))
    }

    fn read_cached(
        &self,
        tool: &str,
        system: &str,
        mut clock: impl FnMut() -> io::Result<u64>,
    ) -> Result<Shard> {
        let (lookup, snapshot) =
            self.load(tool, system, clock()?, false, |_| Ok(None::<io::Empty>))?;
        snapshot.doc.check_time(clock()?)?;
        // The clock callback can itself yield to a concurrent refresh or
        // a fill at the same checkpoint. Check both before signaling a miss.
        if let Lookup::Unfetched(kind, hash) = &lookup {
            self.cache
                .confirm_unfetched(snapshot.checkpoint(), kind, hash)?;
        } else if snapshot.checkpoint() != &self.floor()? {
            return Err(Error::Rollback.into());
        }
        lookup.shard()
    }

    fn load<R: Read>(
        &self,
        tool: &str,
        system: &str,
        now: u64,
        refresh: bool,
        mut fetch: impl FnMut(&str) -> io::Result<Option<R>>,
    ) -> Result<(Lookup, Snapshot)> {
        let previous = self.floor()?;
        let target = if refresh {
            let reader =
                fetch(&format!("{}/stable.json", self.prefix))?.ok_or(Error::Checkpoint)?;
            let next = Checkpoint::from_pointer(&bounded(reader, 256)?)?;
            next.check_floor(&previous)?;
            next
        } else {
            previous.clone()
        };
        let mut download = |path: &str, limit| -> Result<Option<Object>> {
            let Some(reader) = fetch(&format!("{}/{path}", self.prefix))? else {
                return Ok(None);
            };
            let bytes = bounded(reader, limit)?;
            Ok(Some(self.cache.downloaded(path, bytes)))
        };
        let (snapshot, meta, sig) = self.snapshot(&target, &previous, now, &mut download)?;

        let path = format!("roots/{}", snapshot.root_sha256());
        let (index, root) = self
            .verified(&path, ROOT_LIMIT, &mut download, |bytes| {
                Ok(snapshot.open_root(bytes)?)
            })?
            .ok_or_else(not_found)?;

        // The bucket and shard are immutable fills. Each is recorded in the
        // history so an offline read can tell a deletion from a miss.
        let mut fills = Vec::with_capacity(2);
        let hash = index.bucket_sha256(tool);
        let id = object_id(hash)?;
        let lookup = match self.verified(
            &format!("buckets/{hash}"),
            BUCKET_LIMIT,
            &mut download,
            |bytes| Ok(index.open_bucket(tool, bytes)?),
        )? {
            None => Lookup::Unfetched("buckets", id),
            Some((bucket, data)) => {
                let listed = bucket.digest(tool, system)?.map(str::to_owned);
                fills.push((id, data));
                match listed {
                    None => Lookup::Absent,
                    Some(hash) => {
                        let id = object_id(&hash)?;
                        match self.verified(
                            &format!("shards/{hash}"),
                            SHARD_LIMIT,
                            &mut download,
                            |bytes| Ok(bucket.open(tool, system, bytes)?),
                        )? {
                            Some((shard, data)) => {
                                fills.push((id, data));
                                Lookup::Found(shard)
                            }
                            None => Lookup::Unfetched("shards", id),
                        }
                    }
                }
            }
        };
        self.cache.commit(&target, [meta, sig, root], fills)?;
        Ok((lookup, snapshot))
    }

    /// The saved object, or a download if there is none.
    fn object(
        &self,
        path: &str,
        limit: usize,
        download: &mut impl FnMut(&str, usize) -> Result<Option<Object>>,
    ) -> Result<Option<Object>> {
        match self.cache.saved(path, limit)? {
            Some(saved) => Ok(Some(saved)),
            None => download(path, limit),
        }
    }

    /// An object that `open` verifies against its digest. A saved one that
    /// isn't what the digest names is worth no more than a missing one. So
    /// download it again, but only once, and hold it to the same check.
    fn verified<T>(
        &self,
        path: &str,
        limit: usize,
        download: &mut impl FnMut(&str, usize) -> Result<Option<Object>>,
        open: impl Fn(&[u8]) -> Result<T>,
    ) -> Result<Option<(T, Object)>> {
        let Some(object) = self.object(path, limit, download)? else {
            return Ok(None);
        };
        let error = match open(&object.bytes) {
            Ok(value) => return Ok(Some((value, object))),
            Err(error) if object.saved && is_damage(&error) => error,
            Err(error) => return Err(error),
        };
        let object = download(path, limit)?.ok_or_else(|| object.damaged(error))?;
        Ok(Some((open(&object.bytes)?, object)))
    }

    /// The snapshot that `target` names, its bytes and its signature.
    fn snapshot(
        &self,
        target: &Checkpoint,
        previous: &Checkpoint,
        now: u64,
        download: &mut impl FnMut(&str, usize) -> Result<Option<Object>>,
    ) -> Result<(Snapshot, Object, Object)> {
        let base = format!("snapshots/{}/snapshot", target.snapshot_sha256());
        let (meta_path, sig_path) = (format!("{base}.json"), format!("{base}.sig"));
        let mut meta = (self.object(&meta_path, META_LIMIT, download)?).ok_or_else(not_found)?;
        let mut sig = (self.object(&sig_path, SIG_LIMIT, download)?).ok_or_else(not_found)?;
        let verify = |meta: &Object, sig: &Object| -> Result<Snapshot> {
            let signature = sig.signature()?;
            Ok(target.verify_snapshot(&meta.bytes, signature, &self.key, now, Some(previous))?)
        };
        let mut result = verify(&meta, &sig);
        // A wrong signature can be the fault of either file. The digest tells which.
        let intact = |meta: &Object| digest(&meta.bytes) == target.snapshot_sha256();
        if let Err(error) = &result
            && meta.saved
            && !intact(&meta)
        {
            meta = download(&meta_path, META_LIMIT)?.ok_or_else(|| meta.damaged(error))?;
            result = verify(&meta, &sig);
        }
        if let Err(error @ ClientError::Feed(Error::Signature)) = &result
            && sig.saved
            && intact(&meta)
        {
            sig = download(&sig_path, SIG_LIMIT)?.ok_or_else(|| sig.damaged(error))?;
            result = verify(&meta, &sig);
        }
        Ok((result?, meta, sig))
    }
}

const META_LIMIT: usize = 4096;
const SIG_LIMIT: usize = 64;

fn not_found() -> ClientError {
    io::Error::from(io::ErrorKind::NotFound).into()
}

/// Whether the bytes are not the ones that the digest names. A bad document
/// with the right digest would be the same after a download.
fn is_damage(error: &ClientError) -> bool {
    let (ClientError::Index(error) | ClientError::Feed(Error::Index(error))) = error else {
        return false;
    };
    matches!(error, crate::Error::Digest | crate::Error::TooLarge)
}

// Verified roots and buckets only contain canonical lowercase digests.
fn object_id(hash: &str) -> Result<[u8; 32]> {
    let mut id = [0; 32];
    hex::decode_to_slice(hash, &mut id).map_err(|_| crate::Error::Digest)?;
    Ok(id)
}

fn bounded(reader: impl Read, limit: usize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "feed object too large",
        ));
    }
    Ok(bytes)
}
