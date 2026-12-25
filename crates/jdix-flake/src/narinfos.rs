//! Signed metadata of the objects in the shared store, kept for offline use.
//!
//! An object that is there still needs its narinfo to be used in a new build,
//! and offline no cache can send it. So jdix keeps those it verified, one file
//! for each object, in `<root>/runtime/narinfos`. Nothing trusts a file because
//! it is there: jdix reads one only offline, only for an object that is in the
//! store, and checks its signature against the keys that are trusted then. The
//! install checks it again, and the object against it. Online, the cache is
//! always asked, and its answer replaces the file.
//!
//! jdix 1.5 and earlier don't look at this directory.
use crate::Result;
use jdix_store::{Client, MAX_NARINFO_SIZE};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// Beyond either limit, jdix keeps no more until a collection makes room. A
/// narinfo has about 1 KiB.
const MAX_FILES: usize = 1 << 16;
const MAX_TOTAL: u64 = 64 << 20;

/// How the name of a file starts until it is complete.
const TEMP: &str = ".narinfo-";

/// What installs and [crate::metadata] read. A cache can add other fields, and
/// they could say anything.
const FIELDS: [&str; 10] = [
    "StorePath",
    "URL",
    "Compression",
    "FileHash",
    "FileSize",
    "NarHash",
    "NarSize",
    "References",
    "Deriver",
    "Sig",
];

pub(crate) struct Narinfos {
    dir: PathBuf,
    store: PathBuf,
}

impl Narinfos {
    /// For the shared store in the jdix root `root`.
    pub(crate) fn new(root: &Path) -> Self {
        let runtime = root.join("runtime");
        Self {
            dir: runtime.join("narinfos"),
            store: runtime.join("store"),
        }
    }

    /// The narinfo kept for `key`, `<hash>.narinfo`. None if there is none, if
    /// no trusted key signed it, or if its object isn't in the store.
    pub(crate) fn read(&self, client: &Client, key: &str) -> io::Result<Option<String>> {
        if !is_key(key) {
            return Ok(None);
        }
        let path = self.dir.join(key);
        let text = match read_file(&path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            text => text.map_err(|err| damaged(&path, err))?,
        };
        let object = client
            .check_narinfo(key, &text)
            .map_err(|err| damaged(&path, err))?;
        Ok(object
            .is_some_and(|object| self.has(&object))
            .then_some(text))
    }

    /// Keep those of `narinfos` that `client` trusts and whose objects are in
    /// the store. The caller holds the lock of the runtime directory.
    pub(crate) fn keep(&self, client: &Client, narinfos: &BTreeMap<String, Vec<u8>>) -> Result<()> {
        let mut new = Vec::new();
        for (key, bytes) in narinfos {
            let Some(text) = std::str::from_utf8(bytes).ok().and_then(known_fields) else {
                continue;
            };
            let object = client.check_narinfo(key, &text).ok().flatten();
            if object.is_some_and(|object| self.has(&object))
                && read_file(&self.dir.join(key)).ok().as_ref() != Some(&text)
            {
                new.push((key, text));
            }
        }
        if new.is_empty() {
            return Ok(());
        }
        crate::fs::private_dir(&self.dir)?;
        let (mut files, mut total) = self.prune()?;
        for (key, text) in new {
            files += 1;
            total += text.len() as u64;
            if files > MAX_FILES || total > MAX_TOTAL {
                return Err(crate::Error::msg("too many files"));
            }
            // Not synced: a file that a power loss cuts short is refused, and
            // replaced online.
            let mut temp = tempfile::Builder::new()
                .prefix(TEMP)
                .tempfile_in(&self.dir)?;
            temp.write_all(text.as_bytes())?;
            temp.persist(self.dir.join(key)).map_err(|err| err.error)?;
        }
        Ok(())
    }

    /// Remove every file without an object in the store, and what an
    /// interrupted [Self::keep] left. Returns the number and size of the rest.
    /// A link or a directory that isn't private is an error, and files with
    /// other names than jdix gives stay. The caller holds the lock of the runtime
    /// directory.
    pub(crate) fn prune(&self) -> Result<(usize, u64)> {
        match self.dir.symlink_metadata() {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok((0, 0)),
            meta => meta?,
        };
        crate::fs::private_dir(&self.dir)?;
        let entries = fs::read_dir(&self.dir)?;
        let mut objects = BTreeSet::new();
        for object in fs::read_dir(&self.store)? {
            let name = object?.file_name();
            if let Some((hash, _)) = name.to_str().and_then(|name| name.split_once('-')) {
                objects.insert(format!("{hash}.narinfo"));
            }
        }
        let (mut files, mut total) = (0, 0);
        for entry in entries {
            let entry = entry?;
            let meta = entry.metadata()?;
            let name = entry.file_name();
            let Some(name) = name
                .to_str()
                .filter(|name| !meta.is_dir() && (is_key(name) || name.starts_with(TEMP)))
            else {
                continue;
            };
            if objects.contains(name) {
                files += 1;
                total += meta.len();
            } else {
                fs::remove_file(entry.path())?;
            }
        }
        Ok((files, total))
    }

    fn has(&self, object: &str) -> bool {
        object
            .strip_prefix("/nix/store/")
            .is_some_and(|name| self.store.join(name).symlink_metadata().is_ok())
    }
}

fn is_key(key: &str) -> bool {
    key.strip_suffix(".narinfo").is_some_and(|hash| {
        hash.len() == 32 && hash.bytes().all(|byte| byte.is_ascii_alphanumeric())
    })
}

fn read_file(path: &Path) -> io::Result<String> {
    let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
    let file = File::options()
        .read(true)
        .custom_flags(flags.bits() as i32)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("not a file"));
    }
    let mut text = String::new();
    file.take(MAX_NARINFO_SIZE + 1).read_to_string(&mut text)?;
    if text.len() as u64 > MAX_NARINFO_SIZE {
        return Err(io::Error::other("too large"));
    }
    Ok(text)
}

fn damaged(path: &Path, err: impl std::fmt::Display) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "the signed metadata kept in {} is damaged ({err}); run this once without --offline to get it again",
            path.display()
        ),
    )
}

/// The narinfo with only [FIELDS], or None if it isn't one.
fn known_fields(text: &str) -> Option<String> {
    let mut known = String::new();
    for line in text.lines() {
        let (name, _) = line.split_once(": ")?;
        if FIELDS.contains(&name) {
            known.push_str(line);
            known.push('\n');
        }
    }
    Some(known)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_without_an_object_are_pruned() {
        let root = tempfile::tempdir().unwrap();
        let narinfos = Narinfos::new(root.path());
        assert_eq!(narinfos.prune().unwrap(), (0, 0));
        crate::fs::private_dir(&narinfos.dir).unwrap();
        let hash = "0".repeat(32);
        fs::create_dir_all(narinfos.store.join(format!("{hash}-there"))).unwrap();
        let there = narinfos.dir.join(format!("{hash}.narinfo"));
        let gone = narinfos.dir.join(format!("{}.narinfo", "1".repeat(32)));
        fs::write(&there, "four").unwrap();
        fs::write(&gone, "").unwrap();
        fs::write(narinfos.dir.join(format!("{TEMP}abc")), "").unwrap();
        fs::write(narinfos.dir.join("thesis.txt"), "mine").unwrap();
        assert_eq!(narinfos.prune().unwrap(), (1, 4));
        assert!(there.exists() && !gone.exists());
        assert!(narinfos.dir.join("thesis.txt").exists());
        assert_eq!(fs::read_dir(&narinfos.dir).unwrap().count(), 2);
    }

    #[test]
    fn a_collection_follows_no_link() {
        let base = tempfile::tempdir().unwrap();
        let (root, foreign) = (base.path().join("root"), base.path().join("foreign"));
        let narinfos = Narinfos::new(&root);
        for dir in [&root, &foreign, &root.join("runtime"), &narinfos.store] {
            crate::fs::private_dir(dir).unwrap();
        }
        let names = [
            "thesis.txt".to_owned(),
            format!("{}.narinfo", "1".repeat(32)),
        ];
        for name in &names {
            fs::write(foreign.join(name), "mine").unwrap();
        }
        std::os::unix::fs::symlink(&foreign, &narinfos.dir).unwrap();
        assert!(narinfos.prune().is_err());
        let report = crate::store::auto_gc_store(&root, &Default::default(), true).unwrap();
        assert!(!report.skipped_throttled && !report.skipped_busy);
        for name in &names {
            assert!(foreign.join(name).exists(), "{name}");
        }
        assert!(narinfos.dir.is_symlink());
    }

    #[test]
    fn no_more_than_the_limit_is_kept() {
        use ed25519_dalek::{Signer, SigningKey};
        let root = tempfile::tempdir().unwrap();
        let narinfos = Narinfos::new(root.path());
        let secret = SigningKey::from_bytes(&[7; 32]);
        let encode =
            |bytes: &[u8]| base64::Engine::encode(&base64::prelude::BASE64_STANDARD, bytes);
        let key = format!("test:{}", encode(secret.verifying_key().as_bytes()));
        let client = Client::with_keys(&[&key]).unwrap();
        let (hash, nar) = ("0".repeat(32), "0".repeat(52));
        let path = format!("/nix/store/{hash}-new");
        let signature = secret.sign(format!("1;{path};sha256:{nar};1;").as_bytes());
        let text = format!(
            "StorePath: {path}\nURL: nar/{nar}.nar\nCompression: none\nFileHash: sha256:{nar}\nFileSize: 1\n\
             NarHash: sha256:{nar}\nNarSize: 1\nReferences: \nSig: test:{}\n",
            encode(&signature.to_bytes())
        );
        fs::create_dir_all(narinfos.store.join(format!("{hash}-new"))).unwrap();
        crate::fs::private_dir(&narinfos.dir).unwrap();
        let big = "1".repeat(32);
        fs::create_dir_all(narinfos.store.join(format!("{big}-big"))).unwrap();
        let big = narinfos.dir.join(format!("{big}.narinfo"));
        File::create(&big).unwrap().set_len(MAX_TOTAL).unwrap();
        let key = format!("{hash}.narinfo");
        let seen = BTreeMap::from([(key.clone(), text.clone().into_bytes())]);
        assert!(narinfos.keep(&client, &seen).is_err());
        assert_eq!(narinfos.read(&client, &key).unwrap(), None);
        fs::remove_file(big).unwrap();
        narinfos.keep(&client, &seen).unwrap();
        assert_eq!(narinfos.read(&client, &key).unwrap(), Some(text));
        fs::remove_dir(narinfos.store.join(format!("{hash}-new"))).unwrap();
        assert_eq!(narinfos.read(&client, &key).unwrap(), None);
        assert_eq!(narinfos.read(&client, "../x.narinfo").unwrap(), None);
    }
}
