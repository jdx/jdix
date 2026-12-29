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
use jdix_store::{Client, MAX_NARINFO_SIZE, Present};
use std::collections::BTreeSet;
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

/// What installs read, which [Client::check_narinfo] checks the form of. A cache
/// can add other fields, and they could say anything. So could `Deriver`, which
/// nobody signs either.
const FIELDS: [&str; 8] = [
    "StorePath",
    "URL",
    "Compression",
    "FileHash",
    "FileSize",
    "NarHash",
    "NarSize",
    "References",
];

/// As many signatures as [Client::check_narinfo] accepts.
const MAX_SIGNATURES: usize = 16;

pub(crate) struct Narinfos {
    dir: PathBuf,
    store: PathBuf,
    max_files: usize,
}

impl Narinfos {
    /// For the shared store in the jdix root `root`.
    pub(crate) fn new(root: &Path) -> Self {
        let runtime = root.join("runtime");
        Self {
            dir: runtime.join("narinfos"),
            store: runtime.join("store"),
            max_files: MAX_FILES,
        }
    }

    /// The narinfo kept for `key`, `<hash>.narinfo`. None if there is none, if
    /// no trusted key signed it, or if its object isn't in the store.
    pub(crate) fn read(&self, client: &Client, key: &str) -> io::Result<Option<String>> {
        if !is_key(key) {
            return Ok(None);
        }
        let path = self.dir.join(key);
        let checked = match read_file(&path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => Err(unusable(&path, err)),
            Ok(text) => match client.check_narinfo(key, &text) {
                Ok(object) => Ok((object, text)),
                Err(err) => {
                    let err = io::Error::new(io::ErrorKind::InvalidData, err.to_string());
                    Err(unusable(&path, err))
                }
            },
        };
        match checked {
            Ok((Some(object), text)) => Ok(self.has(&object)?.then_some(text)),
            Ok((None, _)) => Ok(None),
            // It is of no use without its object, whatever it says.
            Err(damaged) => match self.objects() {
                Ok(objects) if objects.contains(key) => Err(damaged),
                Ok(_) => Ok(None),
                // Without a store there is no object either.
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(err) => Err(err),
            },
        }
    }

    /// Check those of the `objects` that are in the store and have a kept narinfo. One that
    /// can't be read is an error, too, as nothing is known about its object then, and so is
    /// an object that nobody can tell is there.
    pub(crate) fn check(&self, client: &Client, objects: &[String]) -> Result<()> {
        for object in objects {
            if !self.has(object)? {
                continue;
            }
            let Some(key) = crate::realise::narinfo_key(object) else {
                continue;
            };
            let Some(text) = self.read(client, &key)? else {
                continue;
            };
            let store = self.store.canonicalize()?;
            match Present::new(&store).narinfo(client, &key, &text) {
                Err(err) if self.is_gone(object, &err)? => {}
                Err(err) => {
                    // As [crate::realise] takes an install's error.
                    let what = match err.kind() {
                        io::ErrorKind::InvalidData | io::ErrorKind::PermissionDenied => {
                            "was damaged"
                        }
                        _ => "can't be checked",
                    };
                    let store = self.store.display();
                    let message = format!("{object} {what} ({err}) in {store}");
                    return Err(crate::Error::msg(message));
                }
                Ok(_) => {}
            }
        }
        Ok(())
    }

    /// Keep those of `narinfos` that `client` trusts and whose objects are in
    /// the store with the contents they sign. Caches can have several builds of one
    /// path, and the narinfo of another one would be of no use offline, but replace
    /// the right one. The caller holds the lock of the runtime directory.
    pub(crate) fn keep<'a>(
        &self,
        client: &Client,
        narinfos: impl IntoIterator<Item = (&'a str, &'a [u8])>,
    ) -> Result<()> {
        let mut new = Vec::new();
        let mut store = None;
        for (key, bytes) in narinfos {
            let Some(text) = std::str::from_utf8(bytes).ok().and_then(known_fields) else {
                continue;
            };
            if !is_key(key) {
                continue;
            }
            let kept = read_file(&self.dir.join(key)).ok();
            let both = kept.as_ref().and_then(|kept| merged(&text, kept));
            let wanted = both.as_ref().unwrap_or(&text);
            if kept.is_some_and(|kept| same_lines(&kept, wanted)) {
                continue;
            }
            if store.is_none() {
                store = Some(self.store.canonicalize()?);
            }
            let present = Present::new(store.as_deref().unwrap_or(&self.store));
            // Its own signatures have to do, whatever the kept ones say.
            if present.narinfo(client, key, &text).is_ok() {
                let both =
                    both.filter(|both| matches!(client.check_narinfo(key, both), Ok(Some(_))));
                new.push((key, both.unwrap_or(text)));
            }
        }
        if new.is_empty() {
            return Ok(());
        }
        crate::fs::private_dir(&self.dir)?;
        let (mut files, mut total) = self.prune()?;
        // What a new file replaces, which the numbers above include.
        let mut new: Vec<_> = new
            .into_iter()
            .map(|(key, text)| {
                let old = self.dir.join(key).symlink_metadata().ok();
                (key, text, old.map(|meta| meta.len()))
            })
            .collect();
        // Replacements first, as one can make room, and a damaged file is worse
        // than none.
        new.sort_by_key(|(_, _, old)| old.is_none());
        let mut full = false;
        for (key, text, old) in new {
            let files_after = files + usize::from(old.is_none());
            let total_after = total.saturating_sub(old.unwrap_or(0)) + text.len() as u64;
            if files_after > self.max_files || total_after > MAX_TOTAL {
                full = true;
                continue;
            }
            // Not synced: a file that a power loss cuts short is refused, and
            // replaced online.
            let mut temp = tempfile::Builder::new()
                .prefix(TEMP)
                .tempfile_in(&self.dir)?;
            temp.write_all(text.as_bytes())?;
            temp.persist(self.dir.join(key)).map_err(|err| err.error)?;
            (files, total) = (files_after, total_after);
        }
        if full {
            return Err(crate::Error::msg("too many files"));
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
        let objects = self.objects()?;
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

    /// The keys of all objects in the store.
    fn objects(&self) -> io::Result<BTreeSet<String>> {
        let mut objects = BTreeSet::new();
        for object in fs::read_dir(&self.store)? {
            let name = object?.file_name();
            if let Some((hash, _)) = name.to_str().and_then(|name| name.split_once('-')) {
                objects.insert(format!("{hash}.narinfo"));
            }
        }
        Ok(objects)
    }

    /// Whether checking `object` failed with `err` only because it is no longer there.
    /// Something in it can be missing, too.
    fn is_gone(&self, object: &str, err: &io::Error) -> io::Result<bool> {
        Ok(err.kind() == io::ErrorKind::NotFound && !self.has(object)?)
    }

    /// Whether `object` is in the store. Only NotFound says that it isn't.
    fn has(&self, object: &str) -> io::Result<bool> {
        let Some(name) = object.strip_prefix("/nix/store/") else {
            return Ok(false);
        };
        let path = self.store.join(name);
        match path.symlink_metadata() {
            Ok(_) => Ok(true),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => {
                let message = format!("{} can't be checked: {err}", path.display());
                Err(io::Error::new(err.kind(), message))
            }
        }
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
        .open(path);
    let file = file.map_err(|err| match rustix::io::Errno::from_io_error(&err) {
        // jdix writes no link.
        Some(rustix::io::Errno::LOOP) => io::Error::new(io::ErrorKind::InvalidData, err),
        _ => err,
    })?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "not a file"));
    }
    let mut text = String::new();
    file.take(MAX_NARINFO_SIZE + 1).read_to_string(&mut text)?;
    if text.len() as u64 > MAX_NARINFO_SIZE {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "too large"));
    }
    Ok(text)
}

/// A file that is damaged, or that can't be read, perhaps only now.
fn unusable(path: &Path, err: io::Error) -> io::Error {
    let what = match err.kind() {
        io::ErrorKind::InvalidData => "is damaged",
        _ => "can't be read",
    };
    let path = path.display();
    let message = format!("the signed metadata kept in {path} {what} ({err})");
    io::Error::new(err.kind(), message)
}

/// `new` with the signatures of `kept` too, if both are for the same contents.
/// Projects can trust different keys, and offline each needs its own. Who reads
/// the file checks them. None if there is nothing to add.
fn merged(new: &str, kept: &str) -> Option<String> {
    let kept = known_fields(kept)?;
    if signed_fields(new)? != signed_fields(&kept)? {
        return None;
    }
    let signatures = |text: &str| {
        text.lines()
            .filter(|line| line.starts_with("Sig: "))
            .count()
    };
    let mut both = new.to_owned();
    for line in kept.lines().filter(|line| line.starts_with("Sig: ")) {
        if signatures(&both) < MAX_SIGNATURES && !both.lines().any(|other| other == line) {
            both.push_str(line);
            both.push('\n');
        }
    }
    (both != new && both.len() as u64 <= MAX_NARINFO_SIZE).then_some(both)
}

/// What a signature covers, however the text spells it: caches write a hash in
/// hex or in Nix's base 32, and the references in any order. A reader brings
/// them into one form before it checks a signature, so one fits either text.
fn signed_fields(text: &str) -> Option<(String, String, u64, Vec<String>)> {
    let (path, info) = crate::metadata::parse_narinfo(text, 0)?;
    Some((path, info.nar_hash, info.nar_size, info.references))
}

fn same_lines(a: &str, b: &str) -> bool {
    let sorted = |text: &str| {
        let mut lines: Vec<_> = text.lines().map(str::to_owned).collect();
        lines.sort_unstable();
        lines
    };
    a == b || sorted(a) == sorted(b)
}

/// Whether `value` is a key's name and 64 bytes in Base64, as an Ed25519
/// signature is.
fn is_signature(value: &str) -> bool {
    value.split_once(':').is_some_and(|(name, signature)| {
        let digits = signature.strip_suffix("==").unwrap_or_default();
        !name.is_empty()
            && digits.len() == 86
            && digits
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"+/".contains(&byte))
    })
}

/// The narinfo with only [FIELDS] and signatures, or None if it isn't one.
fn known_fields(text: &str) -> Option<String> {
    let mut known = String::new();
    for line in text.lines() {
        let (name, value) = line.split_once(": ")?;
        if FIELDS.contains(&name) || (name == "Sig" && is_signature(value)) {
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

    /// The SHA-256 and the size of the NAR of an empty directory.
    const EMPTY: (&str, u64) = ("0sjjj9z1dhilhpc8pq4154czrb79z9cm044jvn75kxcjv6v5l2m5", 96);
    const EMPTY_HEX: &str = "a50a5ab6d992f5598edd92105059fae9acfc192981e08bd88534c2167e92526a";

    /// Give the directory `object` the mode and time that installed ones have.
    fn seal(object: &Path) {
        use std::os::unix::fs::PermissionsExt;
        let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1);
        File::open(object).unwrap().set_modified(time).unwrap();
        fs::set_permissions(object, fs::Permissions::from_mode(0o555)).unwrap();
    }

    /// Put an empty directory at the path that [signed] has for `hash`.
    fn install(narinfos: &Narinfos, hash: &str) -> PathBuf {
        for dir in [narinfos.store.parent().unwrap(), &narinfos.store] {
            crate::fs::private_dir(dir).unwrap();
        }
        let object = narinfos.store.join(format!("{hash}-new"));
        fs::create_dir(&object).unwrap();
        seal(&object);
        object
    }

    /// A client, and a narinfo that it trusts for each of `hashes`, by key.
    fn signed(hashes: &[&str]) -> (Client, Vec<(String, String)>) {
        signed_by(7, hashes)
    }

    /// [signed] with the key that is made from `secret`, `test-<secret>`.
    fn signed_by(secret: u8, hashes: &[&str]) -> (Client, Vec<(String, String)>) {
        use base64::prelude::*;
        use ed25519_dalek::{Signer, SigningKey};
        let name = format!("test-{secret}");
        let secret = SigningKey::from_bytes(&[secret; 32]);
        let public = BASE64_STANDARD.encode(secret.verifying_key().as_bytes());
        let client = Client::with_keys(&[&format!("{name}:{public}")]).unwrap();
        let (nar, size) = EMPTY;
        let narinfo = |hash: &&str| {
            let path = format!("/nix/store/{hash}-new");
            let signature = secret.sign(format!("1;{path};sha256:{nar};{size};").as_bytes());
            let text = format!(
                "StorePath: {path}\nURL: nar/{nar}.nar\nCompression: none\nFileHash: sha256:{nar}\nFileSize: 1\n\
                 NarHash: sha256:{nar}\nNarSize: {size}\nReferences: \nSig: {name}:{}\n",
                BASE64_STANDARD.encode(signature.to_bytes())
            );
            (format!("{hash}.narinfo"), text)
        };
        (client, hashes.iter().map(narinfo).collect())
    }

    fn bytes(all: &[(String, String)]) -> impl Iterator<Item = (&str, &[u8])> {
        all.iter().map(|(key, text)| (&**key, text.as_bytes()))
    }

    #[test]
    fn no_more_than_the_limit_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let narinfos = Narinfos::new(root.path());
        let (hash, big) = ("0".repeat(32), "1".repeat(32));
        let (client, all) = signed(&[&hash]);
        let (key, text) = all[0].clone();
        install(&narinfos, &hash);
        fs::create_dir(narinfos.store.join(format!("{big}-big"))).unwrap();
        crate::fs::private_dir(&narinfos.dir).unwrap();
        let big = narinfos.dir.join(format!("{big}.narinfo"));
        File::create(&big).unwrap().set_len(MAX_TOTAL).unwrap();
        assert!(narinfos.keep(&client, bytes(&all)).is_err());
        assert_eq!(narinfos.read(&client, &key).unwrap(), None);
        fs::remove_file(big).unwrap();
        narinfos.keep(&client, bytes(&all)).unwrap();
        assert_eq!(narinfos.read(&client, &key).unwrap(), Some(text));
        fs::remove_dir(narinfos.store.join(format!("{hash}-new"))).unwrap();
        assert_eq!(narinfos.read(&client, &key).unwrap(), None);
        assert_eq!(narinfos.read(&client, "../x.narinfo").unwrap(), None);
    }

    #[test]
    fn a_narinfo_without_a_stated_transfer_is_kept_for_offline_use() {
        let hash = "0".repeat(32);
        let (client, all) = signed(&[&hash]);
        let (key, both) = &all[0];
        for left_out in [&["FileHash"][..], &["FileSize"], &["FileHash", "FileSize"]] {
            let root = tempfile::tempdir().unwrap();
            let narinfos = Narinfos::new(root.path());
            install(&narinfos, &hash);
            let there = |line: &&str| !left_out.iter().any(|name| line.starts_with(name));
            let lines = both.lines().filter(there);
            let text: String = lines.map(|line| format!("{line}\n")).collect();
            let new = [(key.clone(), text.clone())];
            narinfos.keep(&client, bytes(&new)).unwrap();
            assert_eq!(narinfos.read(&client, key).unwrap(), Some(text));
        }
    }

    #[test]
    fn a_file_that_cannot_be_read_now_is_not_called_damaged() {
        let busy = io::Error::from(rustix::io::Errno::MFILE);
        let err = unusable(Path::new("/x.narinfo"), busy).to_string();
        assert!(err.contains("/x.narinfo can't be read"), "{err}");
        assert!(!err.contains("damaged"), "{err}");
    }

    #[test]
    fn a_damaged_file_is_replaced_at_the_limit() {
        let root = tempfile::tempdir().unwrap();
        let mut narinfos = Narinfos::new(root.path());
        narinfos.max_files = 2;
        let hashes = ["0", "1", "2"].map(|digit| digit.repeat(32));
        let (client, all) = signed(&hashes.each_ref().map(|hash| &**hash));
        for hash in &hashes {
            install(&narinfos, hash);
        }
        narinfos.keep(&client, bytes(&all[1..])).unwrap();
        let read = |at: usize| narinfos.read(&client, &all[at].0);
        // By number, and by size: the good one fits only in place of the bad.
        for size in [4, MAX_TOTAL] {
            let file = File::create(narinfos.dir.join(&all[2].0)).unwrap();
            file.set_len(size).unwrap();
            assert!(read(2).unwrap_err().to_string().contains("is damaged"));
            // The first is one too many, but doesn't stop the last.
            assert!(narinfos.keep(&client, bytes(&all)).is_err());
            assert_eq!(read(0).unwrap(), None);
            assert_eq!(read(2).unwrap().as_ref(), Some(&all[2].1));
            assert_eq!(narinfos.prune().unwrap().0, 2);
        }
    }

    #[test]
    fn signatures_for_the_same_contents_are_kept_together() {
        let root = tempfile::tempdir().unwrap();
        let narinfos = Narinfos::new(root.path());
        let hash = "0".repeat(32);
        install(&narinfos, &hash);
        let (first, one) = signed_by(7, &[&hash]);
        let (second, two) = signed_by(8, &[&hash]);
        let key = &one[0].0;
        let path = narinfos.dir.join(key);
        let usable = |client: &Client| narinfos.read(client, key).unwrap().is_some();
        narinfos.keep(&first, bytes(&one)).unwrap();
        assert!(usable(&first) && !usable(&second));
        narinfos.keep(&second, bytes(&two)).unwrap();
        assert!(usable(&first) && usable(&second));
        // Then there is nothing to write, whoever comes next.
        let before = fs::read_to_string(&path).unwrap();
        narinfos.keep(&first, bytes(&one)).unwrap();
        narinfos.keep(&second, bytes(&two)).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
        // Another spelling of the same fields doesn't matter.
        let nar_hash = |hash| format!("NarHash: sha256:{hash}");
        let hex = two[0].1.replace(&nar_hash(EMPTY.0), &nar_hash(EMPTY_HEX));
        assert_ne!(hex, two[0].1);
        for (kept, client, new) in [(&one[0].1, &second, &hex), (&hex, &first, &one[0].1)] {
            fs::write(&path, kept).unwrap();
            let new = [(key.clone(), new.clone())];
            narinfos.keep(client, bytes(&new)).unwrap();
            assert!(usable(&first) && usable(&second));
        }
        fs::write(&path, &before).unwrap();
        // A client keeps only what it trusts itself.
        narinfos
            .keep(&first, bytes(&signed_by(9, &[&hash]).1))
            .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
        // Other contents have other signatures, and one that somebody put there
        // counts for nobody.
        let other = one[0].1.replace("NarSize: ", "NarSize: 2");
        fs::write(&path, &other).unwrap();
        narinfos.keep(&second, bytes(&two)).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), two[0].1);
        let made_up = format!("Sig: test-7:{}==\n", "A".repeat(86));
        fs::write(&path, format!("{}{made_up}", two[0].1)).unwrap();
        assert!(narinfos.read(&first, key).is_err());
        narinfos.keep(&first, bytes(&one)).unwrap();
        assert!(usable(&first) && usable(&second));
        // At most as many as a reader accepts, and always the new one.
        let many: String = (0..16)
            .map(|at| format!("Sig: other-{at}:{}==\n", "A".repeat(86)))
            .collect();
        let unsigned = two[0].1.split("Sig: ").next().unwrap();
        fs::write(&path, format!("{unsigned}{many}")).unwrap();
        narinfos.keep(&first, bytes(&one)).unwrap();
        assert!(usable(&first));
        assert_eq!(
            fs::read_to_string(&path).unwrap().matches("Sig: ").count(),
            16
        );
    }

    /// What the store has decides, not which narinfo came last.
    #[test]
    fn the_metadata_of_another_build_is_not_kept() {
        let root = tempfile::tempdir().unwrap();
        let narinfos = Narinfos::new(root.path());
        let hash = "0".repeat(32);
        let (client, all) = signed(&[&hash]);
        let key = &all[0].0;
        let object = install(&narinfos, &hash);
        fs::remove_dir(&object).unwrap();
        fs::create_dir(&object).unwrap();
        fs::create_dir(object.join("other")).unwrap();
        seal(&object.join("other"));
        seal(&object);
        narinfos.keep(&client, bytes(&all)).unwrap();
        assert!(!narinfos.dir.join(key).exists());
        // One for the object that is there stays.
        crate::fs::private_dir(&narinfos.dir).unwrap();
        fs::write(narinfos.dir.join(key), "right").unwrap();
        narinfos.keep(&client, bytes(&all)).unwrap();
        assert_eq!(fs::read(narinfos.dir.join(key)).unwrap(), b"right");
        fs::set_permissions(&object, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        fs::remove_dir(object.join("other")).unwrap();
        seal(&object);
        narinfos.keep(&client, bytes(&all)).unwrap();
        assert_eq!(
            narinfos.read(&client, key).unwrap().as_ref(),
            Some(&all[0].1)
        );
    }

    #[test]
    fn only_checked_values_are_written() {
        let hash = "0".repeat(32);
        let text = &signed(&[&hash]).1[0].1;
        let more =
            "Deriver: https://secret.example\nCA: x\nSig: https://secret.example\nSig: a:b\n";
        assert_eq!(known_fields(&format!("{text}{more}")).as_ref(), Some(text));
    }

    #[test]
    fn a_damaged_file_without_an_object_is_missing() {
        let root = tempfile::tempdir().unwrap();
        let narinfos = Narinfos::new(root.path());
        let hash = "0".repeat(32);
        let (client, all) = signed(&[&hash]);
        let object = narinfos.store.join(format!("{hash}-new"));
        fs::create_dir_all(&object).unwrap();
        crate::fs::private_dir(&narinfos.dir).unwrap();
        let path = narinfos.dir.join(&all[0].0);
        for bad in [&b"half"[..], b"\xff"] {
            fs::write(&path, bad).unwrap();
            assert!(narinfos.read(&client, &all[0].0).is_err());
            fs::remove_dir(&object).unwrap();
            assert_eq!(narinfos.read(&client, &all[0].0).unwrap(), None);
            fs::remove_dir(&narinfos.store).unwrap();
            assert_eq!(narinfos.read(&client, &all[0].0).unwrap(), None);
            fs::create_dir_all(&object).unwrap();
        }
    }

    #[test]
    fn only_an_object_that_is_gone_is_missing() {
        let root = tempfile::tempdir().unwrap();
        let narinfos = Narinfos::new(root.path());
        let object = format!("/nix/store/{}-new", "0".repeat(32));
        let missing = io::ErrorKind::NotFound.into();
        assert!(narinfos.is_gone(&object, &missing).unwrap());
        fs::create_dir_all(narinfos.store.join(&object["/nix/store/".len()..])).unwrap();
        assert!(!narinfos.is_gone(&object, &missing).unwrap());
    }

    #[test]
    fn an_object_that_nobody_can_look_for_is_not_missing() {
        let root = tempfile::tempdir().unwrap();
        let narinfos = Narinfos::new(root.path());
        let hash = "0".repeat(32);
        let (client, all) = signed(&[&hash]);
        let (key, text) = &all[0];
        let objects = [format!("/nix/store/{hash}-new")];
        crate::fs::private_dir(&narinfos.dir).unwrap();
        fs::write(narinfos.dir.join(key), text).unwrap();
        assert!(narinfos.check(&client, &objects).is_ok());
        assert_eq!(narinfos.read(&client, key).unwrap(), None);
        // A link to itself.
        std::os::unix::fs::symlink("store", &narinfos.store).unwrap();
        let err = narinfos.check(&client, &objects).unwrap_err().to_string();
        assert!(err.contains("can't be checked"), "{err}");
        assert!(narinfos.read(&client, key).is_err());
    }
}
