//! Which directories in `<root>/local` are of local builds that nobody needs any
//! more. Only jdix uses them: to reopen a build without building it, and to take its
//! finished downloads for the next one. Without one, a program that was built still
//! runs, but going back to that build can need a rebuild or a download.
//!
//! A build stays if the prefix with its output does, if it is the last one that
//! some output of a project used, or if nobody can tell and it was used lately.
use crate::realise::{FINISHED, Local, MARKER, Marker, RECEIPT, Runtime};
use crate::store::{Garbage, prefixes, store_lock};
use crate::{Error, Result, projects};
use rustix::fs::FlockOperation;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// How long a build stays that doesn't say which project it is for: one of a remote
/// flake, or of jdix 1.5 or earlier.
const UNKNOWN_STAYS: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const SHELL: &str = "shell-";

struct Build {
    dir: PathBuf,
    finished: bool,
    /// Whether the prefix that has its output stays.
    live: bool,
    /// When each output of a project used it last, by the name of the note.
    notes: BTreeMap<String, SystemTime>,
    /// When anything did, as far as any file says.
    used: SystemTime,
}

/// The old local builds in `root`, once the prefixes in `dead` are gone. None if
/// a build or a collection is running. An error if a file that says what is needed
/// can't be read. Changes nothing.
pub fn garbage(root: &Path, dead: &[Garbage]) -> Result<Option<Vec<PathBuf>>> {
    let local = root.join("local");
    match local.symlink_metadata() {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Ok(Some(Vec::new())),
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Some(Vec::new())),
        Err(err) => return Err(err.into()),
    }
    // In the order that builds take them. Every version of jdix holds the first
    // one while it uses a local build.
    let Some(_runtime) = Runtime::try_lock(root)? else {
        return Ok(None);
    };
    let _store = match store_lock(root, FlockOperation::NonBlockingLockShared) {
        Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Ok(None),
        lock => lock?,
    };
    let live = Live::read(root, dead)?;
    let mut builds = Vec::new();
    for entry in fs::read_dir(&local)? {
        let entry = entry?;
        let name = entry.file_name();
        if let Some(name) = name.to_str()
            && is_build(name, &entry.path())?
        {
            builds.push(read(root, name, entry.path(), &live)?);
        }
    }
    let mut old = old(builds, SystemTime::now());
    old.sort();
    Ok(Some(old))
}

/// The prefixes that stay.
struct Live {
    ids: BTreeSet<String>,
    /// The builds of the development shells that they hold.
    shells: BTreeSet<String>,
}

impl Live {
    fn read(root: &Path, dead: &[Garbage]) -> Result<Self> {
        let mut live = Self {
            ids: BTreeSet::new(),
            shells: BTreeSet::new(),
        };
        for (dir, _) in prefixes(root)? {
            if dead.iter().any(|garbage| garbage.dir == dir) {
                continue;
            }
            if let Some(id) = dir.file_name().and_then(|id| id.to_str()) {
                live.ids.insert(id.to_owned());
            }
            let path = dir.join(MARKER);
            let marker = match fs::read(&path) {
                // Another command is still making it.
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                marker => marker.map_err(|err| unreadable(&path, err))?,
            };
            let marker: Marker =
                serde_json::from_slice(&marker).map_err(|err| unreadable(&path, err))?;
            // The marker of a shell has its derivation, which also names its build.
            let digest = hex::encode(Sha256::digest(marker.logical));
            live.shells.insert(format!("{SHELL}{digest}"));
        }
        Ok(live)
    }
}

fn unreadable(path: &Path, err: impl std::fmt::Display) -> Error {
    Error::msg(format!("cannot read {}: {err}", path.display()))
}

/// Whether jdix made `dir`. A root can be a directory that other programs use, too.
fn is_build(name: &str, dir: &Path) -> Result<bool> {
    Ok(
        projects::is_digest(name.strip_prefix(SHELL).unwrap_or(name))
            && is_dir(dir)?
            && is_dir(&dir.join("store"))?,
    )
}

fn is_dir(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(meta) => Ok(meta.is_dir()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(unreadable(path, err)),
    }
}

fn read(root: &Path, name: &str, dir: PathBuf, live: &Live) -> Result<Build> {
    let mut used = modified(&dir)?.unwrap_or(SystemTime::UNIX_EPOCH);
    let mut also = |time: Option<SystemTime>| used = used.max(time.unwrap_or(used));
    let (finished, live) = if name.starts_with(SHELL) {
        let finished = modified(&dir.join(FINISHED))?;
        also(finished);
        (finished.is_some(), live.shells.contains(name))
    } else {
        let receipt = modified(&dir.join(RECEIPT))?;
        also(receipt);
        let record = Runtime::read_in::<Local>(root, &format!("local:{name}"))
            .map_err(|err| Error::msg(format!("cannot read the record of {name}: {err}")))?;
        let prefix = record.as_ref().and_then(|record| record.prefix.as_ref());
        if let Some(id) = prefix {
            // Neither a link to it nor a program in it leaves a note, but jdix does
            // there. A later prefix can have the same name: then this waits for that one.
            if id.bytes().all(|b| b.is_ascii_alphanumeric()) {
                also(modified(&root.join(id).join(MARKER))?);
            }
        }
        let live = prefix.is_some_and(|id| live.ids.contains(id));
        (record.is_some() && receipt.is_some(), live)
    };
    let mut notes = BTreeMap::new();
    for (note, time) in projects::notes(&dir).map_err(|err| unreadable(&dir, err))? {
        also(Some(time));
        if let Some(note) = note {
            notes.insert(note, time);
        }
    }
    Ok(Build {
        dir,
        finished,
        live,
        notes,
        used,
    })
}

fn modified(path: &Path) -> Result<Option<SystemTime>> {
    match path.symlink_metadata() {
        Ok(meta) => Ok(Some(meta.modified()?)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(unreadable(path, err)),
    }
}

fn old(builds: Vec<Build>, now: SystemTime) -> Vec<PathBuf> {
    // A time in the future says nothing about the order. Such a build stays, and no
    // other one goes because of it.
    let (builds, _): (Vec<_>, Vec<_>) = builds.into_iter().partition(|build| build.used <= now);
    // jdix 1.5 and earlier leave no note when they use a build, but one used for
    // another project says nothing about this one. So the last build by either time stays.
    let mut last: BTreeMap<(&str, bool), (SystemTime, SystemTime)> = BTreeMap::new();
    for build in &builds {
        for (note, time) in &build.notes {
            let last = last
                .entry((note, build.finished))
                .or_insert((*time, build.used));
            *last = (last.0.max(*time), last.1.max(build.used));
        }
    }
    let stays = |build: &Build| {
        if build.live {
            return true;
        }
        if build.notes.is_empty() {
            return now.duration_since(build.used).unwrap_or_default() < UNKNOWN_STAYS;
        }
        build.notes.iter().any(|(note, time)| {
            let last = last[&(note.as_str(), build.finished)];
            *time == last.0 || build.used == last.1
        })
    };
    let old = builds.iter().filter(|build| !stays(build));
    old.map(|build| build.dir.clone()).collect()
}

/// The space that deleting some trees frees.
#[derive(Default)]
pub struct Freed {
    bytes: u64,
    /// Files with more than one link, by device and inode: the links that were not
    /// seen yet, and the size.
    linked: HashMap<(u64, u64), (u64, u64)>,
}

impl Freed {
    /// Count what is in `path`, and `path` itself. Leaves out what can't be read.
    pub fn add(&mut self, path: &Path) {
        let Ok(meta) = path.symlink_metadata() else {
            return;
        };
        // Always in units of 512 bytes, whatever the file system's blocks are.
        let size = meta.blocks() * 512;
        if meta.is_dir() {
            self.bytes += size;
            for entry in fs::read_dir(path).into_iter().flatten().flatten() {
                self.add(&entry.path());
            }
        } else if meta.nlink() == 1 {
            self.bytes += size;
        } else {
            let links = meta.nlink();
            let file = self.linked.entry((meta.dev(), meta.ino()));
            let left = &mut file.or_insert((links, size)).0;
            *left = left.saturating_sub(1);
        }
    }

    /// The bytes on disk. A file that also has a link elsewhere frees nothing.
    pub fn bytes(&self) -> u64 {
        let gone = self.linked.values().filter(|(links, _)| *links == 0);
        self.bytes + gone.map(|(_, size)| size).sum::<u64>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store;
    use std::fs::File;
    use std::os::unix::fs::{PermissionsExt, symlink};

    const DAY: u64 = 24 * 60 * 60;

    struct Root {
        _dir: tempfile::TempDir,
        path: PathBuf,
        now: SystemTime,
    }

    fn digest(text: &str) -> String {
        hex::encode(Sha256::digest(text))
    }

    impl Root {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().canonicalize().unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            for name in ["runtime", "local"] {
                crate::fs::private_dir(&path.join(name)).unwrap();
            }
            Self {
                _dir: dir,
                path,
                now: SystemTime::now(),
            }
        }

        fn date(&self, path: &Path, days: u64) {
            let time = self.now - Duration::from_secs(days * DAY);
            File::open(path).unwrap().set_modified(time).unwrap();
        }

        fn write(&self, path: &Path, text: &str, days: u64) {
            fs::write(path, text).unwrap();
            self.date(path, days);
        }

        /// A finished build, made `days` ago, that each of `notes` used so many days ago.
        fn build(&self, name: &str, days: u64, notes: &[(&str, u64)]) -> PathBuf {
            let key = digest(name);
            let dir = self.unfinished(&key, days, notes);
            self.write(&dir.join(RECEIPT), "", days);
            self.date(&dir, days);
            self.record(name, "{\"pin\":\"\"}");
            dir
        }

        fn unfinished(&self, name: &str, days: u64, notes: &[(&str, u64)]) -> PathBuf {
            let dir = self.path.join("local").join(name);
            fs::create_dir_all(dir.join("store")).unwrap();
            for (note, days) in notes {
                let note = format!("used-{}", digest(note));
                self.write(&dir.join(note), "", *days);
            }
            self.date(&dir, days);
            dir
        }

        fn record(&self, name: &str, text: &str) {
            let file = digest(&format!("local:{}", digest(name)));
            let file = self.path.join("runtime").join(format!("{file}.json"));
            fs::write(file, text).unwrap();
        }

        fn prefix(&self, id: &str, logical: &str, days: u64) -> PathBuf {
            let dir = self.path.join(id);
            fs::create_dir_all(dir.join("r/out")).unwrap();
            let marker = serde_json::json!({ "logical": logical, "path": dir.join("r/out") });
            self.write(&dir.join(MARKER), &marker.to_string(), days);
            dir
        }

        fn link(&self, prefix: &Path) {
            let result = self.path.join("result");
            store::link_root(&self.path, &result, &prefix.join("r/out")).unwrap();
        }

        fn result(&self) -> Result<Option<Vec<PathBuf>>> {
            garbage(&self.path, &store::garbage(&self.path).unwrap())
        }

        #[track_caller]
        fn check(&self, old: &[&PathBuf]) {
            let mut old: Vec<_> = old.iter().map(|dir| dir.to_path_buf()).collect();
            old.sort();
            assert_eq!(self.result().unwrap().unwrap(), old);
        }
    }

    #[test]
    fn the_last_build_of_each_output_stays() {
        let root = Root::new();
        let one = root.build("one", 90, &[("a", 90)]);
        let two = root.build("two", 80, &[("a", 80)]);
        // An old one that was used again, one for two outputs, and another output's.
        let three = root.build("three", 95, &[("a", 70)]);
        root.check(&[&one, &two]);
        root.build("four", 85, &[("a", 85), ("b", 85)]);
        root.build("five", 99, &[("c", 99)]);
        root.check(&[&one, &two]);
        root.build("six", 20, &[("a", 20), ("b", 20)]);
        root.check(&[
            &one,
            &two,
            &three,
            &root.path.join("local").join(digest("four")),
        ]);
    }

    #[test]
    fn the_last_unfinished_build_stays_beside_the_last_finished_one() {
        let root = Root::new();
        root.build("done", 30, &[("a", 30)]);
        let old = root.unfinished(&digest("old"), 50, &[("a", 50)]);
        root.unfinished(&digest("new"), 40, &[("a", 40)]);
        root.check(&[&old]);
    }

    #[test]
    fn a_build_with_its_output_stays() {
        let root = Root::new();
        let old = root.build("old", 50, &[("a", 50)]);
        root.build("new", 40, &[("a", 40)]);
        let prefix = root.prefix("abc", "/nix/store/x", 50);
        root.record("old", "{\"pin\":\"\",\"prefix\":\"abc\"}");
        root.check(&[&old]);
        root.link(&prefix);
        root.check(&[]);
        fs::remove_file(root.path.join("result")).unwrap();
        root.check(&[&old]);
        // A program that holds it.
        let held = File::open(&prefix).unwrap();
        rustix::fs::flock(&held, FlockOperation::LockShared).unwrap();
        root.check(&[]);
        drop(held);
        fs::remove_dir_all(&prefix).unwrap();
        root.check(&[&old]);
    }

    #[test]
    fn a_build_that_an_earlier_version_used_last_stays() {
        let root = Root::new();
        root.build("old", 50, &[("a", 50)]);
        root.build("new", 40, &[("a", 40)]);
        root.prefix("abc", "/nix/store/x", 10);
        root.record("old", "{\"pin\":\"\",\"prefix\":\"abc\"}");
        root.check(&[]);
    }

    #[test]
    fn the_use_of_another_project_says_nothing_about_this_one() {
        let root = Root::new();
        root.build("both", 50, &[("a", 50), ("b", 1)]);
        root.build("new", 40, &[("a", 40)]);
        root.check(&[]);
    }

    #[test]
    fn shells_are_like_builds() {
        let root = Root::new();
        let shell = |drv: &str, days| {
            let dir = root.unfinished(&format!("shell-{}", digest(drv)), days, &[("s", days)]);
            root.write(&dir.join(FINISHED), "", days);
            root.date(&dir, days);
            dir
        };
        let old = shell("/nix/store/old.drv", 50);
        shell("/nix/store/new.drv", 40);
        root.check(&[&old]);
        let prefix = root.prefix("abc", "/nix/store/old.drv", 50);
        root.check(&[&old]);
        root.link(&prefix);
        root.check(&[]);
    }

    #[test]
    fn a_build_that_names_no_project_stays_for_a_week() {
        let root = Root::new();
        let old = root.build("old", 8, &[]);
        root.build("new", 6, &[]);
        let remote = root.build("remote", 30, &[]);
        root.check(&[&old, &remote]);
        root.write(&remote.join("used"), "", 6);
        root.date(&remote, 30);
        root.check(&[&old]);
    }

    #[test]
    fn a_note_with_another_link_does_not_count() {
        let root = Root::new();
        let one = root.build("one", 50, &[("a", 1)]);
        let two = root.build("two", 40, &[("a", 40)]);
        let note = one.join(format!("used-{}", digest("a")));
        fs::hard_link(&note, root.path.join("other")).unwrap();
        root.date(&one, 50);
        root.check(&[&one]);
        fs::remove_file(&note).unwrap();
        symlink(root.path.join("other"), &note).unwrap();
        root.date(&one, 50);
        root.check(&[&one]);
        assert!(two.exists());
    }

    #[test]
    fn a_time_in_the_future_is_no_order() {
        let root = Root::new();
        let future = root.build("future", 50, &[("a", 50)]);
        root.build("new", 40, &[("a", 40)]);
        let old = root.build("old", 60, &[("a", 60)]);
        let note = File::open(future.join(format!("used-{}", digest("a")))).unwrap();
        let time = root.now + Duration::from_secs(DAY);
        note.set_modified(time).unwrap();
        root.check(&[&old]);
    }

    #[test]
    fn only_directories_that_jdix_made_count() {
        let root = Root::new();
        let old = root.build("old", 50, &[]);
        let local = root.path.join("local");
        let inside = root.unfinished("inside", 50, &[]);
        root.unfinished(&digest("x").to_uppercase(), 50, &[]);
        root.unfinished(&format!("other-{}", digest("x")), 50, &[]);
        root.unfinished(&digest("x")[1..], 50, &[]);
        symlink(&inside, local.join(digest("link"))).unwrap();
        fs::write(local.join(digest("file")), "").unwrap();
        fs::create_dir(local.join(digest("foreign"))).unwrap();
        root.date(&local.join(digest("foreign")), 50);
        root.check(&[&old]);

        let moved = root.path.join("moved");
        fs::rename(&local, &moved).unwrap();
        symlink(&moved, &local).unwrap();
        root.check(&[]);
        fs::remove_file(&local).unwrap();
        root.check(&[]);
    }

    #[test]
    fn nothing_is_old_if_something_cannot_be_read() {
        let root = Root::new();
        root.build("old", 50, &[]);
        root.build("other", 1, &[]);
        root.record("other", "{");
        let error = root.result().unwrap_err().to_string();
        let name = digest("other");
        let start = format!("cannot read the record of {name}: ");
        assert!(error.starts_with(&start), "{error}");
        root.record("other", "{\"version\":9}");
        assert!(root.result().is_err());
        root.record("other", "{\"pin\":\"\"}");
        assert!(root.result().is_ok());

        let prefix = root.prefix("abc", "/nix/store/x", 1);
        root.link(&prefix);
        fs::write(prefix.join(MARKER), "{").unwrap();
        assert!(root.result().is_err());
        // One that is still being made.
        fs::remove_file(prefix.join(MARKER)).unwrap();
        assert!(root.result().is_ok());
    }

    #[test]
    fn a_running_build_or_collection_is_not_waited_for() {
        let root = Root::new();
        let old = root.build("old", 50, &[]);
        let runtime = Runtime::open(&root.path, "x").unwrap();
        assert!(root.result().unwrap().is_none());
        drop(runtime);
        let lock = store_lock(&root.path, FlockOperation::LockExclusive).unwrap();
        assert!(garbage(&root.path, &[]).unwrap().is_none());
        drop(lock);
        root.check(&[&old]);
    }

    #[test]
    fn space_is_counted_in_blocks_and_once() {
        let dir = tempfile::tempdir().unwrap();
        let (one, two) = (dir.path().join("one"), dir.path().join("two"));
        let freed = |paths: &[&Path]| {
            let mut freed = Freed::default();
            paths.iter().for_each(|path| freed.add(path));
            freed.bytes()
        };
        let blocks = |path: &Path| fs::symlink_metadata(path).unwrap().blocks() * 512;
        for path in [&one, &two] {
            fs::create_dir(path).unwrap();
        }
        let empty = blocks(&one) + blocks(&two);
        assert_eq!(freed(&[&one, &two]), empty);
        fs::write(one.join("file"), [1; 5000]).unwrap();
        File::open(one.join("file")).unwrap().sync_all().unwrap();
        let file = blocks(&one.join("file"));
        assert!(file >= 5000);
        let empty = blocks(&one) + blocks(&two);
        assert_eq!(freed(&[&one, &two]), empty + file);
        // A hole takes no space.
        let sparse = File::create(two.join("sparse")).unwrap();
        sparse.set_len(1 << 30).unwrap();
        assert!(freed(&[&two]) < 1 << 20);
        fs::remove_file(two.join("sparse")).unwrap();

        fs::hard_link(one.join("file"), two.join("file")).unwrap();
        assert_eq!(freed(&[&one]), blocks(&one));
        assert_eq!(freed(&[&one, &two]), blocks(&one) + blocks(&two) + file);
        fs::hard_link(one.join("file"), dir.path().join("kept")).unwrap();
        assert_eq!(freed(&[&one, &two]), blocks(&one) + blocks(&two));
        symlink(dir.path(), two.join("link")).unwrap();
        let link = blocks(&two.join("link"));
        assert_eq!(freed(&[&two]), blocks(&two) + link);
        assert_eq!(freed(&[&dir.path().join("none")]), 0);
    }
}
