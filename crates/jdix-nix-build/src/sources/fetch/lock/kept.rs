//! Sources of remote flake references that an earlier run downloaded. A record
//! says which commit a reference had and which NAR that commit unpacked to. Both are
//! as trustworthy as that download, so the cache must be private to the user.
use super::reference::{self, Attrs};
use super::{
    FetchedFlake, GITHUB, MAX_ARCHIVE_ENTRIES, Source, check_git, check_pin, fetched, flag,
    github_repository, only, optional, resolve_ref, resolve_source, sorted, text,
};
use crate::sources::fetch::{Request, cache};
use crate::{BuildError, printable_text};
use jdix_core::redact;
use jdix_store::source::{LargeSource, PinnedArchive, TarballLimits, canonical_nar_hash};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const VERSION: u64 = 1;

/// Keeps the last source of each remote flake reference for [fetch_flake_with]. Whoever
/// can write to it decides what a reference is, so keep it in a directory that only the
/// user can change. It can drop anything at any time.
pub trait ReferenceCache {
    /// The record that was stored last under `key`. Return None if it can't be read. Hash
    /// the key before you use it as a file name.
    fn record(&self, key: &str) -> Option<String>;

    /// Open the source with this hash for positional reads. Its contents are checked. Keep
    /// the file unchanged while it is in use, but it can lose its name.
    fn source(&self, nar_hash: &str) -> Option<File>;

    /// Replace what is stored under `key`. An error stops nothing: it becomes
    /// [RemoteFlake::not_kept].
    fn store(
        &self,
        key: &str,
        record: &str,
        nar_hash: &str,
        source: &PinnedArchive,
    ) -> io::Result<()>;

    /// Replace the record `old` under `key`. Both are for the source with this hash. Another
    /// process can have changed the cache since `old` was read, so change nothing if the
    /// record is another one now, and don't keep it if the source is gone. An error is like
    /// one of [store](Self::store).
    fn renew(&self, key: &str, old: &str, new: &str, nar_hash: &str) -> io::Result<()>;

    /// The directory that the user can delete to start again, for an error message.
    fn dir(&self) -> Option<&Path> {
        None
    }
}

/// The result of [fetch_flake_with].
#[non_exhaustive]
pub struct RemoteFlake {
    pub fetched: FetchedFlake,
    /// Set if the source was not downloaded now.
    pub kept: Option<KeptSource>,
    /// Why the [ReferenceCache] could not keep the source or its record.
    pub not_kept: Option<io::Error>,
}

/// A source that was downloaded earlier.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct KeptSource {
    /// When the server last said that the reference has this source.
    pub checked: SystemTime,
    /// The reference names the commit, so the source can't be outdated.
    pub fixed: bool,
}

/// Like [fetch_flake](super::fetch_flake), but keep the source in `cache` and use it again.
///
/// The branch, tag or `HEAD` of a `github:` or `git+https:` reference is still looked up
/// each time. Only if it has the recorded commit, or the reference names that commit
/// itself, is the source not downloaded again. An archive of a URL always is.
///
/// With `offline`, the last known source is used without a request, however old it is.
/// If there is none, `send` is called and should return an error.
///
/// The kept source must match the hash that was recorded when it was downloaded, and any
/// `narHash` in the reference. A record or source that is damaged or does not belong to the
/// reference counts as missing. But if the same commit of a `github:` or `git+https:`
/// reference without a `narHash` is downloaded again and has other contents than the
/// record says, that is an error. References with a password or an unknown query parameter
/// are not kept, and neither is a URL without HTTPS.
pub fn fetch_flake_with<R: Read>(
    reference: &str,
    cache: &dyn ReferenceCache,
    offline: bool,
    mut send: impl FnMut(&Request<'_>) -> io::Result<R>,
) -> Result<RemoteFlake, BuildError> {
    let original = reference::parse(reference)?;
    let label = printable_text(&redact::url(reference));
    let key = key(&original);
    if key.is_some() {
        // Before the first request, and also if the source is there.
        match optional(&original, "type") {
            Some("github") => only(&original, &GITHUB, &label)?,
            Some("git") => check_git(&original, &label)?,
            _ => {}
        }
    }
    let text = key.as_deref().and_then(|key| cache.record(key));
    let record = key
        .as_deref()
        .zip(text.as_deref())
        .and_then(|(key, text)| Record::parse(text, key));
    // The server says what the reference is at some time after this.
    let checked = SystemTime::now();
    let fixed = is_commit(optional(&original, "rev")) && !is_archive(&original);
    let done = |source: Source, kept: Option<SystemTime>, not_kept| {
        Ok(RemoteFlake {
            fetched: fetched(
                source,
                original.clone(),
                &label,
                crate::LocalFlake::from_verified,
            )?,
            kept: kept.map(|checked| KeptSource { checked, fixed }),
            not_kept,
        })
    };

    if offline
        && let Some(record) = &record
        && let Some(source) = record.open(cache, &original)
    {
        return done(source, Some(record.checked), None);
    }
    // The reference with the commit that it has now.
    let mut now = original.clone();
    let mut opened = None;
    if !offline && key.is_some() && !is_archive(&original) {
        // Most often the commit is the same, so check its source in the meantime.
        let entry = match &record {
            Some(record) if !fixed => record.entry(cache, &original),
            _ => None,
        };
        opened = std::thread::scope(|scope| {
            let check = entry.and_then(|(file, nar_hash)| {
                std::thread::Builder::new()
                    .spawn_scoped(scope, move || verified(file, &nar_hash))
                    .ok()
            });
            look_up(&mut send, &mut now, &label)?;
            Ok::<_, BuildError>(check.and_then(|check| check.join().ok().flatten()))
        })?;
    }
    // What the record says about the same commit.
    let same = record.as_ref().filter(|record| {
        let recorded = optional(&record.extra, "rev").or(optional(&original, "rev"));
        let rev = optional(&now, "rev");
        !is_archive(&original) && is_commit(rev) && recorded == rev
    });
    if !offline
        && let (Some(key), Some(old), Some(record)) = (&key, &text, same)
        && let Some(mut source) = match opened {
            Some(archive) => Some(record.with(archive, &original)),
            None => record.open(cache, &original),
        }
    {
        // Another branch can be the default one now, or none.
        if optional(&now, "type") == Some("git") {
            match now.get("ref") {
                Some(name) => source.locked.insert("ref".into(), name.clone()),
                None => source.locked.remove("ref"),
            };
        }
        let stored = Record::new(&original, &source, checked)
            .map(|record| cache.renew(key, old, &record.render(key), &source.nar_hash));
        return done(source, Some(checked), stored.and_then(Result::err));
    }
    let source = resolve_source(&mut send, &now, limits(), None, &label)?;
    // A hash in the reference says what the contents have to be. It was checked now.
    if let Some(record) = same.filter(|_| !original.contains_key("narHash")) {
        record.check_same(&source.nar_hash, cache.dir(), &label)?;
    }
    let stored = key.as_deref().and_then(|key| {
        let record = Record::new(&original, &source, checked)?;
        Some(cache.store(key, &record.render(key), &source.nar_hash, &source.archive))
    });
    done(source, None, stored.and_then(Result::err))
}

fn limits() -> TarballLimits {
    TarballLimits {
        nar_bytes: LargeSource::MAX_NAR,
        entries: MAX_ARCHIVE_ENTRIES,
    }
}

fn is_archive(original: &Attrs) -> bool {
    optional(original, "type") == Some("tarball")
}

fn is_commit(rev: Option<&str>) -> bool {
    rev.is_some_and(|rev| {
        matches!(rev.len(), 40 | 64) && rev.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

// Ask the server for the commit, unless the reference names one. This is the first
// request of [resolve_source], which then doesn't need it.
fn look_up<R: Read>(
    send: &mut impl FnMut(&Request<'_>) -> io::Result<R>,
    now: &mut Attrs,
    label: &str,
) -> Result<(), BuildError> {
    if now.contains_key("rev") {
        return Ok(());
    }
    let name = optional(now, "ref");
    let github = optional(now, "type") == Some("github");
    let base = match github {
        true => github_repository(
            optional(now, "host"),
            text(now, "owner", label)?,
            text(now, "repo", label)?,
        ),
        false => text(now, "url", label)?.to_owned(),
    };
    let (rev, full) = resolve_ref(send, &base, name, label)?;
    if !github
        && name.is_none()
        && let Some(full) = full
    {
        now.insert("ref".into(), full.into());
    }
    now.insert("rev".into(), rev.into());
    Ok(())
}

// What identifies the source of a reference. `None` if it is not kept. The directory in
// it and a hash to check don't change what the server is asked for.
fn key(original: &Attrs) -> Option<String> {
    match optional(original, "type")? {
        "github" => {}
        "git" if flag(original, "submodules") => return None,
        "git" | "tarball" if is_public(optional(original, "url")?) => {}
        _ => return None,
    }
    // The branch or the directory can have a password in its name too.
    let mut names = original.iter().filter(|(name, _)| *name != "url");
    if names.any(|(_, value)| value.as_str().is_some_and(redact::name_has_secret)) {
        return None;
    }
    let mut key = original.clone();
    key.remove("dir");
    key.remove("narHash");
    Some(sorted(key).to_string())
}

// The query parameters of an archive or its immutable link that are known to select the
// source and hold no secret. Messages show some more.
const KNOWN: [&str; 7] = [
    "dir",
    "lastModified",
    "narHash",
    "ref",
    "rev",
    "revCount",
    "sha",
];

// Whether a source of this URL can be kept. There must be no password in it, and nothing
// that could be one.
fn is_public(url: &str) -> bool {
    let query = url.split_once('?').map_or("", |(_, query)| query);
    // Some servers also separate parameters with a semicolon.
    let known = !query.contains(';')
        && reference::parameters(url, query)
            .is_ok_and(|all| all.iter().all(|param| KNOWN.contains(&&*param.name)));
    known && url.starts_with("https://") && !redact::url_has_secret(url)
}

// The part of the locked attributes that the reference itself has.
fn base(original: &Attrs) -> Attrs {
    let names: &[&str] = match optional(original, "type") {
        Some("github") => &["type", "dir", "host", "owner", "repo"],
        Some("git") => &["type", "dir", "ref", "url"],
        _ => &["type", "dir", "rev", "revCount", "lastModified", "url"],
    };
    let mut base = Attrs::new();
    for name in names {
        if let Some(value) = original.get(*name) {
            base.insert((*name).into(), value.clone());
        }
    }
    if flag(original, "shallow") {
        base.insert("shallow".into(), true.into());
    }
    base
}

struct Record {
    checked: SystemTime,
    // The locked attributes that [base] does not have, and no other.
    extra: Attrs,
}

impl Record {
    fn new(original: &Attrs, source: &Source, checked: SystemTime) -> Option<Self> {
        let base = base(original);
        let mut extra = source.locked.clone();
        extra.retain(|name, value| base.get(name) != Some(value));
        let record = Self { checked, extra };
        // Otherwise, a later run would lock something else.
        (record.is_valid() && record.locked(original) == source.locked).then_some(record)
    }

    fn locked(&self, original: &Attrs) -> Attrs {
        let mut locked = base(original);
        locked.extend(self.extra.clone());
        locked
    }

    fn is_valid(&self) -> bool {
        let known = self.extra.iter().all(|(name, value)| match name.as_str() {
            "narHash" => value
                .as_str()
                .is_some_and(|hash| canonical_nar_hash(hash).as_deref() == Some(hash)),
            "rev" => is_commit(value.as_str()),
            "lastModified" | "revCount" => value.is_u64(),
            "ref" => value.is_string(),
            // From the immutable link of a server.
            "url" => value.as_str().is_some_and(is_public),
            _ => false,
        });
        known && self.extra.contains_key("narHash")
    }

    // Damage to the times is not visible in the source, so the record has a digest.
    fn render(&self, key: &str) -> String {
        let checked = self.checked.duration_since(UNIX_EPOCH).unwrap_or_default();
        let body = json!({
            "version": VERSION,
            "reference": hex::encode(Sha256::digest(key)),
            "checked": checked.as_secs(),
            "locked": sorted(self.extra.clone()),
        })
        .to_string();
        format!("{}\n{body}", hex::encode(Sha256::digest(&body)))
    }

    fn parse(text: &str, key: &str) -> Option<Self> {
        let (digest, body) = text.split_once('\n')?;
        if hex::encode(Sha256::digest(body)) != digest {
            return None;
        }
        let body: Value = serde_json::from_str(body).ok()?;
        if body["version"].as_u64() != Some(VERSION)
            || body["reference"].as_str() != Some(&hex::encode(Sha256::digest(key)))
        {
            return None;
        }
        let record = Self {
            checked: UNIX_EPOCH.checked_add(Duration::from_secs(body["checked"].as_u64()?))?,
            extra: body["locked"].as_object()?.clone(),
        };
        record.is_valid().then_some(record)
    }

    // A commit always has the same contents.
    fn check_same(
        &self,
        nar_hash: &str,
        dir: Option<&Path>,
        label: &str,
    ) -> Result<(), BuildError> {
        let recorded = optional(&self.extra, "narHash").unwrap_or_default();
        if recorded == nar_hash {
            return Ok(());
        }
        let rev = optional(&self.extra, "rev").map_or(String::new(), |rev| format!(" {rev}"));
        let dir = dir.map_or("the cache".into(), |dir| {
            format!("'{}'", printable_text(&dir.display().to_string()))
        });
        Err(BuildError::Invalid(format!(
            "'{label}': commit{rev} has other contents than when it was downloaded before: \
             expected {recorded}, got {nar_hash}; if you trust the new contents, delete {dir}"
        )))
    }

    // The source, if it is all there.
    fn open(&self, cache: &dyn ReferenceCache, original: &Attrs) -> Option<Source> {
        let (file, nar_hash) = self.entry(cache, original)?;
        Some(self.with(verified(file, &nar_hash)?, original))
    }

    // The file that should have the source, and the hash to check it against.
    fn entry(&self, cache: &dyn ReferenceCache, original: &Attrs) -> Option<(File, String)> {
        let nar_hash = optional(&self.extra, "narHash")?.to_owned();
        check_pin(original, &nar_hash, "").ok()?;
        Some((cache.source(&nar_hash)?, nar_hash))
    }

    // `archive` is [verified] with the hash in this record.
    fn with(&self, archive: PinnedArchive, original: &Attrs) -> Source {
        Source {
            locked: self.locked(original),
            nar_hash: archive.nar_hash(),
            archive,
            warning: None,
        }
    }
}

fn verified(file: File, nar_hash: &str) -> Option<PinnedArchive> {
    let file = cache::Cached::File(file);
    let (archive, _) = cache::verify(file, nar_hash, limits(), "", false).ok()?;
    Some(archive)
}
