//! Read one verified installer shard per request. The transport and clock
//! belong to the host. Never hold the publication lock during a callback.

mod cache;

use super::{Checkpoint, Error, Snapshot};
use crate::{Shard, digest};
use cache::{Cache, Object};
use std::io::{self, Read};
use std::path::Path;

const MAX_BYTES: usize = 16 << 20;

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error(transparent)]
    Feed(#[from] Error),
    #[error(transparent)]
    Index(#[from] crate::Error),
    /// An offline lookup verified the current manifest and local history.
    /// This listed shard has never been accepted in this key namespace.
    #[error("verified feed shard has not been fetched")]
    Unfetched,
    #[error("feed I/O: {0}")]
    Io(#[from] io::Error),
}

type Result<T> = std::result::Result<T, ClientError>;

enum Lookup {
    Found(Shard),
    Absent,
    Unfetched([u8; 32]),
}

impl Lookup {
    fn shard(self) -> Result<Shard> {
        match self {
            Self::Found(shard) => Ok(shard),
            Self::Absent => Err(crate::Error::Missing.into()),
            Self::Unfetched(_) => Err(ClientError::Unfetched),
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
    /// A failed refresh never substitutes the previous selection. A final
    /// sync error can leave the new checkpoint visible. Once storage recovers,
    /// read [Self::checkpoint] and use [Self::current] for each required shard.
    /// A verified [crate::Error::Missing] also persists the signed proof and
    /// advances the checkpoint even though there is no shard to return.
    /// Never restore the old floor after an uncertain commit.
    pub fn refresh<R: Read>(
        &self,
        tool: &str,
        system: &str,
        now: u64,
        mut fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Shard> {
        self.load(tool, system, now, true, |path| fetch(path).map(Some))?
            .0
            .shard()
    }

    /// Use the accepted checkpoint without consulting the channel. Fetch
    /// missing immutable objects only. Match exact locks with select_locked
    /// in the root crate before installing.
    pub fn current<R: Read>(
        &self,
        tool: &str,
        system: &str,
        now: u64,
        mut fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Shard> {
        self.load(tool, system, now, false, |path| fetch(path).map(Some))?
            .0
            .shard()
    }

    /// Offline only. Missing, corrupt or expired metadata is an error.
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
    /// during the callback. [crate::Error::Missing] proves manifest absence.
    /// [ClientError::Unfetched] is specific to offline reads of a listed but
    /// never accepted shard. Neither authorizes a different source for a lock.
    ///
    /// ```compile_fail
    /// # use mise_pkg_index::feed::Client;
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
        if let Lookup::Unfetched(hash) = &lookup {
            self.cache.confirm_unfetched(snapshot.checkpoint(), hash)?;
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
        let mut get = |path: String, limit| {
            self.cache
                .object(&path, limit, || fetch(&format!("{}/{path}", self.prefix)))
        };
        let mut proof = |path, limit| -> Result<Object> {
            get(path, limit)?.ok_or_else(|| io::Error::from(io::ErrorKind::NotFound).into())
        };
        let base = format!("snapshots/{}/snapshot", target.snapshot_sha256());
        let meta = proof(format!("{base}.json"), 4096)?;
        let sig = proof(format!("{base}.sig"), 64)?;
        let snapshot = target.verify_snapshot(
            &meta.bytes,
            sig.signature()?,
            &self.key,
            now,
            Some(&previous),
        )?;

        let base = format!("manifests/{}/manifest", snapshot.manifest_sha256());
        let doc = proof(format!("{base}.json"), MAX_BYTES)?;
        let doc_sig = proof(format!("{base}.sig"), 64)?;
        let manifest = snapshot.verify_manifest(&doc.bytes, doc_sig.signature()?)?;
        if manifest.format != crate::INSTALL_FORMAT {
            return Err(crate::Error::MissingInstallMetadata.into());
        }
        let (lookup, shard) = match manifest.digest(tool, system) {
            None => (Lookup::Absent, None),
            Some(hash) => {
                let mut id = [0; 32];
                hex::decode_to_slice(hash, &mut id).map_err(|_| Error::Manifest)?;
                match get(format!("shards/{hash}"), MAX_BYTES)? {
                    Some(data) => {
                        let shard = manifest.open(tool, system, &data.bytes)?;
                        (Lookup::Found(shard), Some((id, data)))
                    }
                    None => (Lookup::Unfetched(id), None),
                }
            }
        };
        self.cache
            .commit(&target, [meta, sig, doc, doc_sig], shard)?;
        Ok((lookup, snapshot))
    }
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
