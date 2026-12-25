//! Fetch one locked commit over Git's smart HTTP protocol, version 2
//! (gitprotocol-http and gitprotocol-v2), through the caller's transport.
//! No `git` binary, SSH or local repository is involved.

use super::{Request, budget::Work, failure::Failure};
use crate::BuildError;
use jdix_store::source::{LimitExceeded, PinnedArchive, TarballLimits};
use std::collections::{BTreeMap, HashSet};
use std::io::{self, Read};
use std::sync::OnceLock;

mod attributes;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) mod demand;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) mod local;
mod pack;
mod pkt;
mod submodules;
mod tree;

use pack::{Kind, Objects, Oid};
use pkt::{Packet, Reader};

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn too_large(reason: &'static str) -> io::Error {
    LimitExceeded::new(reason).into()
}

fn unsupported(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, reason)
}

/// The locked fields of a `git` node.
pub(super) struct Pin<'a> {
    pub url: &'a str,
    pub rev: &'a str,
    pub submodules: bool,
    pub last_modified: Option<u64>,
    pub rev_count: Option<u64>,
}

// The v2 capability advertisement is a few lines. A server answering with a
// version 0 ref list is rejected after its first line.
const MAX_ADVERTISEMENT: usize = 1 << 20;
// Commit history for a locked revCount: a commit-only pack via
// `filter tree:0`, or the whole history when the server cannot filter.
const MAX_HISTORY_TRANSFER: usize = 128 << 20;
const MAX_HISTORY_INFLATED: usize = 512 << 20;
const MAX_HISTORY_OBJECTS: usize = 2_000_000;

const UPLOAD_PACK_HEADERS: [(&str, &str); 3] = [
    ("Content-Type", "application/x-git-upload-pack-request"),
    ("Accept", "application/x-git-upload-pack-result"),
    ("Git-Protocol", "version=2"),
];

struct Capabilities {
    shallow: bool,
    filter: bool,
    object_format: bool,
    ls_refs: bool,
}

#[derive(Clone, Copy)]
struct Fetch {
    deepen: bool,
    filter_trees: bool,
    max_transfer: usize,
    limits: pack::Limits,
}

impl Fetch {
    fn snapshot(deepen: bool, limits: TarballLimits, max_transfer: usize) -> Self {
        Self {
            deepen,
            filter_trees: false,
            max_transfer,
            limits: pack::Limits {
                // At most one tree or blob per node, plus the commit.
                objects: limits.entries.saturating_add(1),
                inflated: limits.nar_bytes.saturating_mul(2).saturating_add(16 << 20),
            },
        }
    }
}

/// Fetch `pin.rev`, serialize its tree as a NAR and return it only if it
/// matches `nar_hash`, together with its node count. A locked
/// `lastModified` and `revCount` must match the fetched commit.
pub(super) fn download<R: Read>(
    send: &mut impl FnMut(&Request<'_>) -> io::Result<R>,
    pin: &Pin<'_>,
    nar_hash: &str,
    limits: TarballLimits,
    label: &str,
) -> Result<(PinnedArchive, usize), Failure> {
    download_counted(send, pin, nar_hash, limits, label, &mut Work::default())
}

/// Like [download], and also count in `work` what the packs unpacked to, up to
/// `limits`. That matters when the repository is refused afterwards.
pub(super) fn download_counted<R: Read>(
    send: &mut impl FnMut(&Request<'_>) -> io::Result<R>,
    pin: &Pin<'_>,
    nar_hash: &str,
    limits: TarballLimits,
    label: &str,
    work: &mut Work,
) -> Result<(PinnedArchive, usize), Failure> {
    let mut budget = FetchBudget::new(limits, pin.submodules);
    let whole = budget.pack;
    let result = download_within(send, pin, nar_hash, limits, &mut budget, label);
    *work = Work {
        bytes: (whole.inflated - budget.pack.inflated).min(limits.nar_bytes),
        entries: (whole.objects - budget.pack.objects).min(limits.entries),
    };
    result
}

fn download_within<R: Read>(
    send: &mut impl FnMut(&Request<'_>) -> io::Result<R>,
    pin: &Pin<'_>,
    nar_hash: &str,
    limits: TarballLimits,
    budget: &mut FetchBudget,
    label: &str,
) -> Result<(PinnedArchive, usize), Failure> {
    let fail = |e| remote_failure(label, pin.url, e);
    let rev = tree::hex_id(pin.rev.as_bytes())
        .ok_or_else(|| BuildError::Invalid(format!("source node {label:?}: invalid git rev")))?;
    let remote = Remote::connect(send, pin.url, label)?;

    // A compressed pack can exceed the NAR through headers and
    // incompressible content, as for tarballs.
    budget.charge_transfer(remote.advertised);
    let tree_fetch = Fetch {
        deepen: remote.caps.shallow,
        filter_trees: false,
        max_transfer: budget.transfer,
        limits: budget.pack,
    };
    let response = remote.upload(send, rev, tree_fetch)?;
    let response_len = response.len();
    let objects = packfile(&response)
        .and_then(|pack| pack::parse(&pack, tree_fetch.limits))
        .map_err(fail)?;
    drop(response);
    budget.charge(response_len, &objects);
    let (archive, entries, _) = if pin.submodules {
        let commit = locked_commit(&objects, rev, pin.last_modified, label)?;
        let (nar, entries) =
            expand_submodules(send, &objects, &commit, pin.url, limits, budget, label)?;
        let (archive, entries) = pin_nar(nar, entries, Some(nar_hash), limits, label)?;
        (archive, entries, commit.time)
    } else {
        verify_tree(
            &objects,
            rev,
            pin.last_modified,
            Some(nar_hash),
            limits,
            label,
        )?
    };
    // Without shallow support, the tree fetch already holds the history.
    let counted = (pin.rev_count.is_some() && !tree_fetch.deepen)
        .then(|| rev_count(&objects, rev))
        .transpose()
        .map_err(fail)?;
    drop(objects);

    if let Some(locked) = pin.rev_count {
        let count = match counted {
            Some(count) => count,
            None => history_count(send, &remote, rev)?,
        };
        if count != locked {
            return Err(BuildError::Invalid(format!(
                "source node {label:?}: revCount mismatch: locked {locked}, history has {count}"
            ))
            .into());
        }
    }
    Ok((archive, entries))
}

// Count the commits reachable from `rev` with a commit-only fetch, or the
// whole history when the server cannot filter trees.
fn history_count<R: Read>(
    send: &mut impl FnMut(&Request<'_>) -> io::Result<R>,
    remote: &Remote<'_>,
    rev: Oid,
) -> Result<u64, Failure> {
    let fail = |e| remote_failure(remote.label, remote.url, e);
    let mut upload = |fetch: Fetch| -> Result<io::Result<Objects>, Failure> {
        let response = remote.upload(send, rev, fetch)?;
        Ok(packfile(&response).and_then(|pack| pack::parse(&pack, fetch.limits)))
    };
    let history = |filter_trees| Fetch {
        deepen: false,
        filter_trees,
        max_transfer: MAX_HISTORY_TRANSFER,
        limits: pack::Limits {
            objects: MAX_HISTORY_OBJECTS,
            inflated: MAX_HISTORY_INFLATED,
        },
    };
    let objects = match upload(history(remote.caps.filter))? {
        Ok(objects) => objects,
        // A server can advertise `filter` and still refuse tree
        // filters. It reports that as an error packet.
        Err(err) if remote.caps.filter && err.kind() == io::ErrorKind::Other => {
            upload(history(false))?.map_err(fail)?
        }
        Err(err) => return Err(fail(err)),
    };
    rev_count(&objects, rev).map_err(fail)
}

/// A commit resolved without a pinned hash: its tree as a NAR, the NAR's
/// SHA-256 SRI, the committer time and, unless shallow, the revision count.
pub(super) struct Resolved {
    pub archive: PinnedArchive,
    pub nar_hash: String,
    pub last_modified: u64,
    pub rev_count: Option<u64>,
}

/// Fetch `rev` from a smart HTTP remote with no pinned hash, as a new lock
/// entry needs it. The commit ID authenticates the tree. Unless `shallow`,
/// also count its history for `revCount`.
pub(super) fn resolve<R: Read>(
    send: &mut impl FnMut(&Request<'_>) -> io::Result<R>,
    url: &str,
    rev: &str,
    shallow: bool,
    limits: TarballLimits,
    label: &str,
) -> Result<Resolved, Failure> {
    let fail = |e| remote_failure(label, url, e);
    let rev = tree::hex_id(rev.as_bytes())
        .ok_or_else(|| BuildError::Invalid(format!("source node {label:?}: invalid git rev")))?;
    let remote = Remote::connect(send, url, label)?;
    let tree_fetch = Fetch::snapshot(
        remote.caps.shallow,
        limits,
        limits.nar_bytes + limits.nar_bytes / 4 + (1 << 20),
    );
    let response = remote.upload(send, rev, tree_fetch)?;
    let objects = packfile(&response)
        .and_then(|pack| pack::parse(&pack, tree_fetch.limits))
        .map_err(fail)?;
    drop(response);
    let (archive, _, last_modified) = verify_tree(&objects, rev, None, None, limits, label)?;
    let rev_count = if shallow {
        None
    } else if !tree_fetch.deepen {
        Some(rev_count(&objects, rev).map_err(fail)?)
    } else {
        drop(objects);
        Some(history_count(send, &remote, rev)?)
    };
    let nar_hash = jdix_store::source::nar_hash(&archive.nar()?);
    Ok(Resolved {
        archive,
        nar_hash,
        last_modified,
        rev_count,
    })
}

/// One reference listed by `ls-refs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RemoteRef {
    pub name: String,
    /// The full commit or tag ID the reference points to.
    pub id: String,
    /// The target of a symbolic reference such as `HEAD`.
    pub symref_target: Option<String>,
    /// The commit an annotated tag points to.
    pub peeled: Option<String>,
}

const MAX_REF_LISTING: usize = 1 << 20;

/// List the references starting with any of `prefixes` with protocol
/// version 2's `ls-refs` command, including symbolic targets and peeled
/// tags. A prefix keeps the response small for repositories with many refs.
pub(super) fn ls_refs<R: Read>(
    send: &mut impl FnMut(&Request<'_>) -> io::Result<R>,
    url: &str,
    prefixes: &[String],
    label: &str,
) -> Result<Vec<RemoteRef>, Failure> {
    let fail = |e| remote_failure(label, url, e);
    let remote = Remote::connect(send, url, label)?;
    if !remote.caps.ls_refs {
        return Err(fail(unsupported(
            "git server does not offer the ls-refs command",
        )));
    }
    let mut body = Vec::new();
    pkt::write_line(&mut body, "command=ls-refs");
    if remote.caps.object_format {
        pkt::write_line(&mut body, "object-format=sha1");
    }
    pkt::write_delim(&mut body);
    pkt::write_line(&mut body, "symrefs");
    pkt::write_line(&mut body, "peel");
    for prefix in prefixes {
        pkt::write_line(&mut body, &format!("ref-prefix {prefix}"));
    }
    pkt::write_flush(&mut body);
    let response = transfer(
        send,
        &Request {
            url: &remote.upload_url,
            headers: &UPLOAD_PACK_HEADERS,
            body: Some(&body),
            final_url: None,
            link: None,
            hosts: None,
        },
        MAX_REF_LISTING,
        label,
    )?;
    parse_ref_listing(&response).map_err(fail)
}

fn parse_ref_listing(response: &[u8]) -> io::Result<Vec<RemoteRef>> {
    let bad = || invalid("invalid git ref listing");
    let hex = |text: &[u8]| -> io::Result<String> {
        tree::hex_id(text)
            .map(hex::encode)
            .ok_or_else(|| invalid("invalid git ref listing"))
    };
    let mut reader = Reader::new(response);
    let mut refs = Vec::new();
    while let Some(line) = reader.line()? {
        let mut words = line.split(|&b| b == b' ');
        let id = words.next().ok_or_else(bad)?;
        let name = words.next().ok_or_else(bad)?;
        let name = std::str::from_utf8(name).map_err(|_| bad())?.to_owned();
        let mut entry = RemoteRef {
            name,
            // An unborn HEAD has no ID.
            id: if id == b"unborn" {
                String::new()
            } else {
                hex(id)?
            },
            symref_target: None,
            peeled: None,
        };
        for attribute in words {
            if let Some(target) = attribute.strip_prefix(b"symref-target:") {
                entry.symref_target =
                    Some(std::str::from_utf8(target).map_err(|_| bad())?.to_owned());
            } else if let Some(peeled) = attribute.strip_prefix(b"peeled:") {
                entry.peeled = Some(hex(peeled)?);
            }
        }
        refs.push(entry);
    }
    if !reader.is_empty() {
        return Err(invalid("trailing data after git ref listing"));
    }
    Ok(refs)
}

fn failure(label: &str, err: io::Error) -> Failure {
    Failure::archive(&err, format!("source node {label:?}: {err}"))
}

// As [failure], for data from a Git server. A server that refuses the
// request has sent nothing to verify, so that is a failed fetch.
fn remote_failure(label: &str, url: &str, err: io::Error) -> Failure {
    if pkt::is_server_error(&err) {
        let error = BuildError::Invalid(format!("source node {label:?}: {err}"));
        let refused = BuildError::fetch(url, err);
        Failure::refused(error, refused.to_string())
    } else {
        failure(label, err)
    }
}

fn fixed_failure(drv: &str, err: io::Error) -> BuildError {
    match err.kind() {
        io::ErrorKind::Unsupported => {
            BuildError::Unsupported(format!("fixed-output derivation {drv}: {err}"))
        }
        _ => BuildError::Fixed {
            drv: drv.to_owned(),
            reason: err.to_string(),
        },
    }
}

/// Validate a `fetchgit` `rev` attribute: either a 40-digit lowercase SHA-1
/// object ID, an explicit `refs/...` reference, or a tag name that
/// `nix-prefetch-git` resolves as `refs/tags/<rev>`.
pub(crate) fn check_fetchgit_rev(rev: &str) -> Result<(), &'static str> {
    if rev.is_empty() {
        return Err("rev must be a nonempty string");
    }
    if rev == "HEAD" {
        return Err("unpinned HEAD rev is unsupported");
    }
    if tree::hex_id(rev.as_bytes()).is_some() {
        return Ok(());
    }
    if rev
        .bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err("abbreviated git rev is unsupported");
    }
    let full = if rev.starts_with("refs/") {
        std::borrow::Cow::Borrowed(rev)
    } else {
        std::borrow::Cow::Owned(format!("refs/tags/{rev}"))
    };
    if !valid_ref(&full) {
        return Err("invalid git rev");
    }
    Ok(())
}

fn valid_ref(name: &str) -> bool {
    if name.len() > 255 || name.contains("..") || name.contains("@{") {
        return false;
    }
    let mut parts = 0usize;
    for part in name.split('/') {
        if part.is_empty()
            || part.starts_with('.')
            || part.ends_with('.')
            || part.ends_with(".lock")
        {
            return false;
        }
        parts += 1;
    }
    parts >= 2
        && name
            .bytes()
            .all(|b| (0x21..=0x7e).contains(&b) && !b"~^:?*[\\".contains(&b))
}

/// Maximum recursive submodule nesting depth.
const MAX_SUBMODULE_DEPTH: usize = 16;
/// Maximum total submodule checkouts for one git checkout.
const MAX_SUBMODULES: usize = 256;

struct FetchBudget {
    transfer: usize,
    pack: pack::Limits,
}

impl FetchBudget {
    fn new(limits: TarballLimits, submodules: bool) -> Self {
        let transfer = limits
            .nar_bytes
            .saturating_add(limits.nar_bytes / 4)
            .saturating_add(1 << 20);
        let mut pack = Fetch::snapshot(false, limits, transfer).limits;
        if submodules {
            // Each submodule adds its own commit, root tree, and optional
            // annotated tag chain (up to 8 tags) on top of the NAR entries.
            pack.objects = pack.objects.saturating_add(MAX_SUBMODULES * 10);
        }
        Self { transfer, pack }
    }

    fn charge_transfer(&mut self, bytes: usize) {
        self.transfer = self.transfer.saturating_sub(bytes);
    }

    // Charge an upload response and what parsing its pack consumed, which
    // can be far more than the distinct objects it left.
    fn charge(&mut self, transfer_bytes: usize, objects: &Objects) {
        self.charge_transfer(transfer_bytes);
        let consumed = objects.consumed();
        self.pack.objects = self.pack.objects.saturating_sub(consumed.entries);
        self.pack.inflated = self.pack.inflated.saturating_sub(consumed.inflated);
    }
}

struct SubmoduleContext<'a> {
    url: &'a str,
    limits: TarballLimits,
    budget: &'a mut FetchBudget,
    apply_gitattributes: bool,
    /// Follow `git submodule update`, as `fetchgit` does: skip submodules with
    /// `update = none`, and refuse a gitlink that `.gitmodules` does not list.
    /// Nix's own git fetcher ignores `update` and leaves an unlisted gitlink as
    /// an empty directory.
    submodule_update: bool,
}

fn serialize_tree_with_submodules<R: Read>(
    send: &mut impl FnMut(&Request<'_>) -> io::Result<R>,
    objects: &Objects,
    root_tree: &Oid,
    ctx: &mut SubmoduleContext<'_>,
    fail: &impl Fn(io::Error) -> Failure,
) -> Result<(Vec<u8>, usize), Failure> {
    let tree_limits = tree::Limits {
        bytes: ctx.limits.nar_bytes,
        entries: ctx.limits.entries,
    };
    let mut gitmodules_cache: BTreeMap<Oid, BTreeMap<String, submodules::Submodule>> =
        BTreeMap::new();
    let mut fetched_submodules = 0usize;
    tree::nar_with_submodules(
        objects,
        root_tree,
        ctx.url,
        tree_limits,
        ctx.apply_gitattributes,
        fail,
        |req| {
            let mut rel_path = String::new();
            for (index, part) in req.path.iter().enumerate() {
                if index > 0 {
                    rel_path.push('/');
                }
                let Ok(part) = std::str::from_utf8(part) else {
                    // `.gitmodules` is read as UTF-8, so it cannot list this path.
                    if !ctx.submodule_update {
                        return Ok(tree::SubmoduleCheckout::Empty);
                    }
                    return Err(fail(invalid("submodule path is not valid UTF-8")));
                };
                rel_path.push_str(part);
            }
            let map = match gitmodules_cache.entry(*req.repo_tree) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(slot) => {
                    let parsed = match tree::root_blob(
                        req.repo_objects,
                        req.repo_tree,
                        b".gitmodules",
                        ctx.limits.entries,
                    )
                    .map_err(fail)?
                    {
                        Some(blob) => submodules::parse_gitmodules(blob).map_err(fail)?,
                        None => BTreeMap::new(),
                    };
                    slot.insert(parsed)
                }
            };
            let Some(entry) = map.get(&rel_path) else {
                if !ctx.submodule_update {
                    return Ok(tree::SubmoduleCheckout::Empty);
                }
                return Err(fail(unsupported(
                    "git submodules: missing .gitmodules entry",
                )));
            };
            if ctx.submodule_update && entry.update_none {
                return Ok(tree::SubmoduleCheckout::Empty);
            }
            let Some(raw_url) = &entry.url else {
                return Err(fail(unsupported(
                    "git submodules: .gitmodules entry has no url",
                )));
            };
            if req.sub_depth >= MAX_SUBMODULE_DEPTH {
                return Err(fail(too_large("git submodule nesting exceeds limit")));
            }
            if fetched_submodules >= MAX_SUBMODULES {
                return Err(fail(too_large("git submodule count exceeds limit")));
            }
            let sub_url = submodules::resolve_url(req.repo_url, raw_url).map_err(fail)?;
            fetched_submodules += 1;
            let sub_rev = hex::encode(req.oid);
            let (sub_objects, sub_tree) = fetch_rev_tree(
                send,
                &sub_url,
                &sub_rev,
                RevObject::Tag,
                ctx.budget,
                &|err| {
                    let url = jdix_core::redact::url(&sub_url);
                    fail(pkt::in_submodule(err, &url))
                },
            )?;
            Ok(tree::SubmoduleCheckout::Tree {
                objects: sub_objects,
                tree: sub_tree,
                url: sub_url,
            })
        },
    )
}

/// How [`fetch_fixed`] checks out a commit.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Checkout {
    pub(crate) submodules: bool,
    /// Apply `.gitattributes`. Otherwise every file is as committed.
    pub(crate) attributes: bool,
}

/// An ordinary checkout, with or without submodules.
impl From<bool> for Checkout {
    fn from(submodules: bool) -> Self {
        Self {
            submodules,
            attributes: true,
        }
    }
}

/// Fetch one `fetchgit` fixed-output checkout (`rev` as a 40-digit SHA-1
/// commit, tag or tree ID, `refs/...`, or tag name resolved as
/// `refs/tags/<rev>`), serialize its tree as a NAR without `.git`, and verify
/// it against `nar_hash`. When `fetch_submodules` is true, each `160000`
/// gitlink is resolved recursively through `.gitmodules` and checked out at its
/// pinned commit SHA; missing mappings or non-HTTPS submodule URLs fail closed.
/// Without a `nar_hash`, `rev` must be the ID of a commit itself, which pins the
/// tree, and not of a tag for one.
pub(crate) fn fetch_fixed<R: Read>(
    send: &mut impl FnMut(&Request<'_>) -> io::Result<R>,
    url: &str,
    rev: &str,
    checkout: impl Into<Checkout>,
    nar_hash: Option<&str>,
    limits: TarballLimits,
    drv: &str,
) -> Result<PinnedArchive, BuildError> {
    let Checkout {
        submodules: fetch_submodules,
        attributes,
    } = checkout.into();
    let fail = |err| Failure::from(fixed_failure(drv, err));
    check_fetchgit_rev(rev).map_err(|reason| fail(invalid(reason)))?;
    if nar_hash.is_none() && tree::hex_id(rev.as_bytes()).is_none() {
        return Err(fail(invalid("git revision without a hash is not a commit ID")).into());
    }
    let mut budget = FetchBudget::new(limits, fetch_submodules);
    budget.pack.objects = budget.pack.objects.saturating_add(8);
    let allowed = match nar_hash {
        Some(_) => RevObject::Tree,
        None => RevObject::Commit,
    };
    let (objects, root_tree) = fetch_rev_tree(send, url, rev, allowed, &mut budget, &fail)?;

    let (nar, _) = if !fetch_submodules {
        let tree_limits = tree::Limits {
            bytes: limits.nar_bytes,
            entries: limits.entries,
        };
        tree::nar_with_submodules(
            &objects,
            &root_tree,
            url,
            tree_limits,
            attributes,
            fail,
            |_| Ok(tree::SubmoduleCheckout::Empty),
        )?
    } else {
        let mut ctx = SubmoduleContext {
            url,
            limits,
            budget: &mut budget,
            apply_gitattributes: attributes,
            submodule_update: true,
        };
        serialize_tree_with_submodules(send, &objects, &root_tree, &mut ctx, &fail)?
    };
    drop(objects);
    let computed;
    let nar_hash = match nar_hash {
        Some(hash) => hash,
        None => {
            computed = jdix_store::source::nar_hash(&nar);
            &computed
        }
    };
    Ok(limits.verify_nar(nar, nar_hash).map_err(fail)?)
}

/// What the ID of a revision may name.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum RevObject {
    Commit,
    /// Also a tag that leads to a commit.
    Tag,
    /// Also a tree itself.
    Tree,
}

/// Fetch `rev` and return its objects and root tree. A tag object that leads to
/// a tree is refused in any case, as `nix-prefetch-git` does.
fn fetch_rev_tree<R: Read>(
    send: &mut impl FnMut(&Request<'_>) -> io::Result<R>,
    url: &str,
    rev: &str,
    allowed: RevObject,
    budget: &mut FetchBudget,
    fail: &impl Fn(io::Error) -> Failure,
) -> Result<(Objects, Oid), Failure> {
    let max = MAX_ADVERTISEMENT.min(budget.transfer);
    let (advertisement, upload_url) = advertisement(send, url, max)?.map_err(fail)?;
    budget.charge_transfer(advertisement.len());
    let caps = capabilities(&advertisement).map_err(fail)?;

    let (want, peeled) = if let Some(oid) = tree::hex_id(rev.as_bytes()) {
        (oid, false)
    } else {
        if !caps.ls_refs {
            return Err(fail(unsupported(
                "git server does not offer the ls-refs command",
            )));
        }
        let target_ref = if rev.starts_with("refs/") {
            rev.to_owned()
        } else {
            format!("refs/tags/{rev}")
        };
        let mut body = Vec::new();
        pkt::write_line(&mut body, "command=ls-refs");
        if caps.object_format {
            pkt::write_line(&mut body, "object-format=sha1");
        }
        pkt::write_delim(&mut body);
        pkt::write_line(&mut body, "peel");
        pkt::write_line(&mut body, &format!("ref-prefix {target_ref}"));
        pkt::write_flush(&mut body);
        let listing = transfer_raw(
            send,
            &Request {
                url: &upload_url,
                headers: &UPLOAD_PACK_HEADERS,
                body: Some(&body),
                final_url: None,
                link: None,
                hosts: None,
            },
            MAX_REF_LISTING.min(budget.transfer),
        )?
        .map_err(fail)?;
        budget.charge_transfer(listing.len());
        let entry = parse_ref_listing(&listing)
            .map_err(fail)?
            .into_iter()
            .find(|entry| entry.name == target_ref && !entry.id.is_empty())
            .ok_or_else(|| fail(invalid("git remote does not have the requested ref")))?;
        let hex = entry.peeled.as_deref().unwrap_or(&entry.id);
        let oid =
            tree::hex_id(hex.as_bytes()).ok_or_else(|| fail(invalid("invalid git ref listing")))?;
        (oid, entry.peeled.is_some())
    };

    let tree_fetch = Fetch {
        deepen: caps.shallow,
        filter_trees: false,
        max_transfer: budget.transfer,
        limits: budget.pack,
    };
    let body = request(&caps, &want, tree_fetch);
    let response = transfer_raw(
        send,
        &Request {
            url: &upload_url,
            headers: &UPLOAD_PACK_HEADERS,
            body: Some(&body),
            final_url: None,
            link: None,
            hosts: None,
        },
        tree_fetch.max_transfer,
    )?
    .map_err(fail)?;
    let response_len = response.len();
    let objects = packfile(&response)
        .and_then(|pack| pack::parse(&pack, tree_fetch.limits))
        .map_err(fail)?;
    drop(response);
    budget.charge(response_len, &objects);

    let mut current = want;
    for _ in 0..=8 {
        match objects.get(&current) {
            Some((Kind::Commit, data)) => {
                let commit = tree::commit(data).map_err(fail)?;
                return Ok((objects, commit.tree));
            }
            Some((Kind::Tag, data)) if allowed >= RevObject::Tag => {
                current = tree::peel_tag(data).map_err(fail)?;
            }
            Some((Kind::Tree, _)) if allowed == RevObject::Tree && !peeled && current == want => {
                return Ok((objects, want));
            }
            Some(_) => return Err(fail(invalid("git rev is not a commit"))),
            None => return Err(fail(invalid("git pack does not contain the locked rev"))),
        }
    }
    Err(fail(invalid("git tag chain is too deep")))
}

struct Remote<'a> {
    label: &'a str,
    url: &'a str,
    caps: Capabilities,
    upload_url: String,
    // Size of the capability advertisement.
    advertised: usize,
}

impl<'a> Remote<'a> {
    fn connect<R: Read>(
        send: &mut impl FnMut(&Request<'_>) -> io::Result<R>,
        url: &'a str,
        label: &'a str,
    ) -> Result<Self, Failure> {
        let (advertisement, upload_url) = advertisement(send, url, MAX_ADVERTISEMENT)?
            .map_err(|e| remote_failure(label, url, e))?;
        let caps = capabilities(&advertisement).map_err(|e| remote_failure(label, url, e))?;
        Ok(Self {
            label,
            url,
            caps,
            upload_url,
            advertised: advertisement.len(),
        })
    }

    // Keep transport errors separate from protocol refusals so a server
    // refusing a history filter never masks a budget or transport failure.
    fn upload<R: Read>(
        &self,
        send: &mut impl FnMut(&Request<'_>) -> io::Result<R>,
        rev: Oid,
        fetch: Fetch,
    ) -> Result<Vec<u8>, Failure> {
        let body = request(&self.caps, &rev, fetch);
        transfer(
            send,
            &Request {
                url: &self.upload_url,
                headers: &UPLOAD_PACK_HEADERS,
                body: Some(&body),
                final_url: None,
                link: None,
                hosts: None,
            },
            fetch.max_transfer,
            self.label,
        )
    }
}

/// Fetch one shallow snapshot of `rev`, as Nix's git fetcher does for
/// `fetchTree { type = "git"; shallow = true; }`. The commit ID authenticates
/// the tree. Without `nar_hash`, return the hash computed from that tree.
/// Also returns the commit's committer time. With `submodules`, the tree
/// holds each submodule at the commit its parent tree names, recursively,
/// as for `fetchGit { submodules = true; }`.
pub(super) fn snapshot<R: Read>(
    send: &mut impl FnMut(&Request<'_>) -> io::Result<R>,
    url: &str,
    rev: &str,
    submodules: bool,
    nar_hash: Option<&str>,
    limits: TarballLimits,
    label: &str,
) -> Result<(PinnedArchive, String, u64), Failure> {
    let rev = tree::hex_id(rev.as_bytes())
        .ok_or_else(|| BuildError::Invalid(format!("source node {label:?}: invalid git rev")))?;
    let remote = Remote::connect(send, url, label)?;
    if !remote.caps.shallow {
        return Err(
            BuildError::Unsupported("Git server does not support shallow fetch".into()).into(),
        );
    }
    let mut budget = FetchBudget::new(limits, submodules);
    budget.charge_transfer(remote.advertised);
    let fetch = Fetch {
        deepen: true,
        filter_trees: false,
        max_transfer: budget.transfer,
        limits: budget.pack,
    };
    let response = remote.upload(send, rev, fetch)?;
    let objects = packfile(&response)
        .and_then(|pack| pack::parse(&pack, fetch.limits))
        .map_err(|e| remote_failure(label, url, e))?;
    budget.charge(response.len(), &objects);
    drop(response);
    let (archive, time) = if submodules {
        let commit = locked_commit(&objects, rev, None, label)?;
        let (nar, entries) =
            expand_submodules(send, &objects, &commit, url, limits, &mut budget, label)?;
        let (archive, _) = pin_nar(nar, entries, nar_hash, limits, label)?;
        (archive, commit.time)
    } else {
        let (archive, _, time) = verify_tree(&objects, rev, None, nar_hash, limits, label)?;
        (archive, time)
    };
    let hash = match nar_hash {
        Some(hash) => hash.to_owned(),
        None => jdix_store::source::nar_hash(&archive.nar()?),
    };
    Ok((archive, hash, time))
}

fn verify_tree(
    objects: &Objects,
    rev: Oid,
    last_modified: Option<u64>,
    nar_hash: Option<&str>,
    limits: TarballLimits,
    label: &str,
) -> Result<(PinnedArchive, usize, u64), Failure> {
    let commit = locked_commit(objects, rev, last_modified, label)?;
    let (nar, entries) = tree::nar(
        objects,
        &commit.tree,
        tree::Limits {
            bytes: limits.nar_bytes,
            entries: limits.entries,
        },
    )
    .map_err(|e| failure(label, e))?;
    let (archive, entries) = pin_nar(nar, entries, nar_hash, limits, label)?;
    Ok((archive, entries, commit.time))
}

// The commit `rev` names. A locked `lastModified` must be its time.
fn locked_commit(
    objects: &Objects,
    rev: Oid,
    last_modified: Option<u64>,
    label: &str,
) -> Result<tree::Commit, Failure> {
    let fail = |e| failure(label, e);
    let commit = match objects.get(&rev) {
        Some((Kind::Commit, data)) => tree::commit(data).map_err(fail)?,
        Some(_) => return Err(fail(invalid("git rev is not a commit"))),
        None => return Err(fail(invalid("git pack does not contain the locked rev"))),
    };
    if last_modified.is_some_and(|time| time != commit.time) {
        return Err(BuildError::Invalid(format!(
            "source node {label:?}: lastModified mismatch: locked {}, commit has {}",
            last_modified.unwrap_or_default(),
            commit.time
        ))
        .into());
    }
    Ok(commit)
}

// Serialize the commit's tree with its submodules checked out as Nix's own
// git fetcher does: blobs as committed, `update = none` ignored, and gitlinks
// missing from `.gitmodules` left as empty directories.
fn expand_submodules<R: Read>(
    send: &mut impl FnMut(&Request<'_>) -> io::Result<R>,
    objects: &Objects,
    commit: &tree::Commit,
    url: &str,
    limits: TarballLimits,
    budget: &mut FetchBudget,
    label: &str,
) -> Result<(Vec<u8>, usize), Failure> {
    let mut ctx = SubmoduleContext {
        url,
        limits,
        budget,
        apply_gitattributes: false,
        submodule_update: false,
    };
    serialize_tree_with_submodules(send, objects, &commit.tree, &mut ctx, &|e| {
        remote_failure(label, url, e)
    })
}

fn pin_nar(
    nar: Vec<u8>,
    entries: usize,
    nar_hash: Option<&str>,
    limits: TarballLimits,
    label: &str,
) -> Result<(PinnedArchive, usize), Failure> {
    // Git object IDs already authenticate an unpinned tree.
    let computed;
    let nar_hash = match nar_hash {
        Some(hash) => hash,
        None => {
            computed = jdix_store::source::nar_hash(&nar);
            &computed
        }
    };
    let archive = limits.verify_nar(nar, nar_hash).map_err(|err| {
        Failure::archive(
            &err,
            format!("source node {label:?} locked to {nar_hash}: {err}"),
        )
    })?;
    let entries = archive.entries().max(entries);
    Ok((archive, entries))
}

const REFS_PATH: &str = "/info/refs?service=git-upload-pack";

/// GET the capability advertisement of the repository at `url`, of up to `max`
/// bytes. Also returns the URL for the POSTs that follow it.
fn advertisement<R: Read>(
    send: &mut impl FnMut(&Request<'_>) -> io::Result<R>,
    url: &str,
    max: usize,
) -> Result<io::Result<(Vec<u8>, String)>, Failure> {
    let base = url.trim_end_matches('/');
    let final_url = OnceLock::new();
    let response = transfer_raw(
        send,
        &Request {
            url: &format!("{base}{REFS_PATH}"),
            headers: &[("Git-Protocol", "version=2")],
            body: None,
            final_url: Some(&final_url),
            link: None,
            hosts: None,
        },
        max,
    )?;
    let base = final_url
        .get()
        .and_then(|url| redirected_base(base, url))
        .unwrap_or(base);
    Ok(response.map(|bytes| (bytes, format!("{base}/git-upload-pack"))))
}

/// The repository that answered a request for `base`'s refs from `final_url`,
/// when it is one on the same HTTPS host and port. Any other redirect keeps
/// `base`: the user named that host, and no later request goes to another.
fn redirected_base<'u>(base: &str, final_url: &'u str) -> Option<&'u str> {
    fn authority(url: &str) -> Option<&str> {
        let host = url.strip_prefix("https://")?.split('/').next()?;
        Some(host.strip_suffix(":443").unwrap_or(host))
    }
    let to = final_url.strip_suffix(REFS_PATH)?;
    let host = authority(to)?;
    let plain = to
        .bytes()
        .all(|b| b.is_ascii_graphic() && !matches!(b, b'?' | b'#' | b'\\'));
    (plain && !host.contains('@') && host.eq_ignore_ascii_case(authority(base)?)).then_some(to)
}

// Read one response with a byte limit.
fn transfer<R: Read>(
    send: &mut impl FnMut(&Request<'_>) -> io::Result<R>,
    request: &Request<'_>,
    max: usize,
    label: &str,
) -> Result<Vec<u8>, Failure> {
    transfer_raw(send, request, max)?.map_err(|e| failure(label, e))
}

fn transfer_raw<R: Read>(
    send: &mut impl FnMut(&Request<'_>) -> io::Result<R>,
    request: &Request<'_>,
    max: usize,
) -> Result<io::Result<Vec<u8>>, Failure> {
    let mut bytes = Vec::new();
    send(request)
        .and_then(|r| r.take(max as u64 + 1).read_to_end(&mut bytes))
        .map_err(|source| BuildError::fetch(request.url, source))?;
    if bytes.len() > max {
        return Ok(Err(too_large("git response exceeds the remaining budget")));
    }
    Ok(Ok(bytes))
}

// Accept the v2 advertisement with or without the smart HTTP service
// preamble, as Git's own client does.
fn capabilities(advertisement: &[u8]) -> io::Result<Capabilities> {
    let mut reader = Reader::new(advertisement);
    let mut first = reader.line()?;
    if first == Some(b"# service=git-upload-pack") {
        // Optional metadata lines end at a flush.
        while reader.line()?.is_some() {}
        first = reader.line()?;
    }
    match first {
        Some(b"version 2") => {}
        Some(b"version 1") => {
            return Err(unsupported(
                "git server does not support protocol version 2",
            ));
        }
        Some(line) if line.len() >= 40 && tree::hex_id(&line[..40]).is_some() => {
            return Err(unsupported(
                "git server does not support protocol version 2",
            ));
        }
        _ => return Err(invalid("not a git smart HTTP advertisement")),
    }
    let mut fetch = None;
    let mut object_format = false;
    let mut ls_refs = false;
    while let Some(line) = reader.line()? {
        let (key, value) = match line.iter().position(|&b| b == b'=') {
            Some(eq) => (&line[..eq], Some(&line[eq + 1..])),
            None => (line, None),
        };
        match key {
            b"fetch" => fetch = Some(value.unwrap_or_default()),
            b"ls-refs" => ls_refs = true,
            b"object-format" => {
                if value != Some(b"sha1") {
                    return Err(unsupported("git object format other than SHA-1"));
                }
                object_format = true;
            }
            _ => {}
        }
    }
    let Some(features) = fetch else {
        return Err(unsupported("git server does not offer the fetch command"));
    };
    let has = |name: &[u8]| features.split(|&b| b == b' ').any(|f| f == name);
    Ok(Capabilities {
        shallow: has(b"shallow"),
        filter: has(b"filter"),
        object_format,
        ls_refs,
    })
}

fn request(caps: &Capabilities, rev: &Oid, fetch: Fetch) -> Vec<u8> {
    let mut body = Vec::new();
    pkt::write_line(&mut body, "command=fetch");
    if caps.object_format {
        pkt::write_line(&mut body, "object-format=sha1");
    }
    pkt::write_delim(&mut body);
    // No thin-pack: every delta base must be in the pack.
    pkt::write_line(&mut body, "no-progress");
    pkt::write_line(&mut body, "ofs-delta");
    if fetch.deepen {
        pkt::write_line(&mut body, "deepen 1");
    }
    if fetch.filter_trees {
        pkt::write_line(&mut body, "filter tree:0");
    }
    pkt::write_line(&mut body, &format!("want {}", hex::encode(rev)));
    pkt::write_line(&mut body, "done");
    pkt::write_flush(&mut body);
    body
}

// Skip the sections before `packfile`, then demultiplex side band 1.
fn packfile(response: &[u8]) -> io::Result<Vec<u8>> {
    let mut reader = Reader::new(response);
    loop {
        let Some(section) = reader.line()? else {
            return Err(invalid("git response has no packfile"));
        };
        if section == b"packfile" {
            break;
        }
        // acknowledgments, shallow-info and wanted-refs end at a delimiter.
        loop {
            match reader.next()? {
                Packet::Delim => break,
                Packet::Data(data) => {
                    pkt::text(data)?;
                }
                _ => return Err(invalid("git response has no packfile")),
            }
        }
    }
    let mut pack = Vec::new();
    loop {
        match reader.next()? {
            Packet::Flush => break,
            Packet::Data([1, data @ ..]) => pack.extend_from_slice(data),
            Packet::Data([2, ..]) => {}
            Packet::Data([3, message @ ..]) => return Err(pkt::server_error(message)),
            _ => return Err(invalid("invalid git side-band packet")),
        }
    }
    if !reader.is_empty() {
        return Err(invalid("trailing data after git packfile"));
    }
    Ok(pack)
}

// Commits reachable from `rev`, including itself, as Nix counts revCount.
fn rev_count(objects: &Objects, rev: Oid) -> io::Result<u64> {
    let mut seen = HashSet::from([rev]);
    let mut queue = vec![rev];
    while let Some(id) = queue.pop() {
        let commit = match objects.get(&id) {
            Some((Kind::Commit, data)) => tree::commit(data)?,
            _ => return Err(invalid("git history is incomplete")),
        };
        for parent in commit.parents {
            if seen.insert(parent) {
                queue.push(parent);
            }
        }
    }
    Ok(seen.len() as u64)
}

#[cfg(test)]
pub(super) mod tests;
