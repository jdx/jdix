//! Which project a local build belongs to, so that a later build of the same
//! one can take its finished downloads.
//!
//! Whoever knows the hash of a download gets its contents from an earlier
//! build, and a hash is often public where the contents are not. So a build
//! only looks into those of its own project: the canonical directory that trust
//! goes by, too. jdix writes a digest of it beside a new build before anything
//! runs. A build without one, as of jdix 1.5 and earlier, belongs to none.
//!
//! The empty files `used-<digest>` beside it say when which output of which
//! project last used the build: see [Usage].
use crate::Reporter;
use crate::realise::{EARLIER, FINISHED, OPENED};
use crate::source::Flake;
use jdix_nix_build::EarlierBuilds;
use rustix::fs::{AtFlags, CWD, FlockOperation, Mode, OFlags, openat, statat};
use rustix::io::Errno;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const RECORD: &str = "project";
/// The start of the name of a note about the use of a build.
const USED: &str = "used";
/// The name of a collection's own note. See [see].
const SEEN: &str = "seen";
/// The newest builds of a project to look into. An older one costs a download.
const MAX_BUILDS: usize = 64;

/// None for a remote flake, which nobody edits.
fn id(flake: &Flake) -> Option<String> {
    let root = flake.root.as_os_str().as_encoded_bytes();
    (!flake.is_remote()).then(|| hex::encode(Sha256::digest(root)))
}

/// Record in `work`, the new directory of a local build, that it is for the
/// project of `flake`.
pub(crate) fn record(work: &Path, flake: &Flake) -> io::Result<()> {
    if let Some(id) = id(flake) {
        let mut file = File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(work.join(RECORD))?;
        file.write_all(id.as_bytes())?;
    }
    Ok(())
}

/// Who uses a local build, and for what. Two checkouts with the same files
/// share a build, so each leaves a note of its own in its directory: an empty
/// file whose name has only a digest, and whose modification time is that of
/// the last use. Making and dating it are single steps, so the note itself needs
/// no lock and is never half written. But the directory must stay meanwhile. Builds
/// hold the runtime lock, and collections that and the store lock, so whoever makes a
/// note needs one of the two. jdix 1.5 and earlier ignore notes.
pub(crate) struct Usage {
    note: String,
}

impl Usage {
    /// `output` is the output's name, or None for a development shell.
    pub(crate) fn new(flake: &Flake, attribute: &str, output: Option<&str>) -> Self {
        // A remote flake is no project. Its note only has the time.
        if flake.is_remote() {
            return Self { note: USED.into() };
        }
        let mut digest = Sha256::new();
        digest.update("jdix-use-v1");
        let root = flake.root.as_os_str().as_encoded_bytes();
        let kind = if output.is_some() { "output" } else { "shell" };
        let name = output.unwrap_or_default();
        for part in [
            root,
            flake.flake_dir.as_bytes(),
            attribute.as_bytes(),
            kind.as_bytes(),
            name.as_bytes(),
        ] {
            digest.update((part.len() as u64).to_le_bytes());
            digest.update(part);
        }
        Self {
            note: format!("{USED}-{}", hex::encode(digest.finalize())),
        }
    }

    /// Note that the build in `work` is used now, if it is there. A failure,
    /// such as on a full disk, costs only the note.
    pub(crate) fn note(&self, work: &Path, report: &dyn Reporter) {
        log(self.try_note(work), work, report);
    }

    /// Note that the development shell in the opened directory `dir`, at `work`, opened
    /// now. Without [OPENED], a later shell doesn't replace an earlier one: not if this
    /// one's inputs were never all built there, and came from a cache since.
    pub(crate) fn note_opened(&self, dir: &File, work: &Path, report: &dyn Reporter) {
        let now = SystemTime::now();
        let opened = match is_unfinished(dir) {
            Ok(unfinished) => (!unfinished).then_some(OPENED),
            Err(err) => {
                log(Err(err), work, report);
                None
            }
        };
        for note in opened.into_iter().chain([&*self.note]) {
            log(date(dir, Path::new(note), now), work, report);
        }
    }

    /// [Self::note] without the runtime lock. This waits for a collection that is just
    /// looking for old builds. `root` has the store. A command that builds can have made
    /// `work` anew meanwhile, so this never says that a shell in it opened ([OPENED]).
    pub(crate) fn note_unlocked(&self, root: &Path, work: &Path, report: &dyn Reporter) {
        log(self.try_note_unlocked(root, work), work, report);
    }

    fn try_note_unlocked(&self, root: &Path, work: &Path) -> io::Result<()> {
        let _store = crate::store::store_lock(root, FlockOperation::LockShared)?;
        // Only one that jdix made.
        let Some(dir) = crate::old_builds::build(work) else {
            return Ok(());
        };
        date(&dir, Path::new(&self.note), SystemTime::now())
    }

    fn try_note(&self, work: &Path) -> io::Result<()> {
        date(CWD, &work.join(&self.note), SystemTime::now())
    }
}

/// Whether the opened directory of a shell is of a setup that didn't build everything.
/// jdix 1.5 and earlier don't say so, and have no [RECORD] there either.
fn is_unfinished(dir: &File) -> io::Result<bool> {
    let has = |name: &str| match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => Ok(true),
        Err(Errno::NOENT) => Ok(false),
        Err(err) => Err(io::Error::from(err)),
    };
    Ok(has(RECORD)? && !has(FINISHED)?)
}

/// Say if noting the use of the build in `work` failed, unless it isn't there.
fn log(noted: io::Result<()>, work: &Path, report: &dyn Reporter) {
    match noted {
        Err(err) if err.kind() != io::ErrorKind::NotFound => {
            report.debug(&format!("noting the use of {}: {err}", work.display()));
        }
        _ => {}
    }
}

/// Note in the opened directory `work` that a collection found it in use at `now`, or
/// found it then for the first time without a note of its use, as jdix 1.5 and earlier
/// leave it.
pub(crate) fn see(work: &File, now: SystemTime) -> io::Result<()> {
    date(work, Path::new(SEEN), now)
}

/// Give the empty file `note` in `dir` the time `time`.
fn date(dir: impl AsFd, note: &Path, time: SystemTime) -> io::Result<()> {
    // Neither follow a link nor wait for the reader of a pipe.
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::CLOEXEC;
    let flags = flags | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let file = File::from(openat(dir, note, flags, Mode::RUSR | Mode::WUSR)?);
    let meta = file.metadata()?;
    // The time of a file with another link is not only this note's.
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(io::Error::other("the note is not a file of its own"));
    }
    file.set_modified(time)
}

/// The notes in the directory of a build.
#[derive(Default)]
pub(crate) struct Notes {
    /// When each use was, by the name of its note. That of a remote flake, which says
    /// nothing but the time, has no name here.
    pub(crate) used: Vec<(Option<String>, SystemTime)>,
    /// See [see].
    pub(crate) seen: Option<SystemTime>,
}

pub(crate) fn notes(work: &Path) -> io::Result<Notes> {
    let mut notes = Notes::default();
    for entry in fs::read_dir(work)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let digest = name.strip_prefix(USED);
        let output = digest.and_then(|digest| digest.strip_prefix('-'));
        let output = output.filter(|digest| is_digest(digest));
        if output.is_none() && digest != Some("") && name != SEEN {
            continue;
        }
        let meta = entry.metadata()?;
        // As in [date].
        if !meta.is_file() || meta.nlink() != 1 {
            continue;
        }
        let time = meta.modified()?;
        match digest {
            Some(_) => notes.used.push((output.map(str::to_owned), time)),
            None => notes.seen = Some(time),
        }
    }
    Ok(notes)
}

pub(crate) fn is_digest(text: &str) -> bool {
    let digit = |b| matches!(b, b'0'..=b'9' | b'a'..=b'f');
    text.len() == 64 && text.bytes().all(digit)
}

/// What the builds in `<root>/local` for the project of `flake` left, the
/// newest first. `read` are the build directories of what this session's evaluations of
/// it read. They come before, and are all there is for a remote flake. The caller holds
/// the runtime lock, as every build does.
pub(crate) fn earlier(root: &Path, flake: &Flake, read: &[PathBuf]) -> io::Result<EarlierBuilds> {
    let mut dirs = read.to_vec();
    if let Some(id) = id(flake) {
        let mut builds: Vec<(SystemTime, PathBuf)> = Vec::new();
        let entries = match fs::read_dir(root.join("local")) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            entries => Some(entries?),
        };
        for entry in entries.into_iter().flatten() {
            let work = entry?.path();
            if let Ok(Some(modified)) = recorded(&work, &id) {
                builds.push((modified, work));
            }
        }
        builds.sort_by(|a, b| b.cmp(a));
        builds.truncate(MAX_BUILDS);
        let new = builds.into_iter().map(|(_, work)| work);
        let new = new.flat_map(|work| [work.join("builds"), work.join(EARLIER)]);
        dirs.extend(new.filter(|path| !read.contains(path)));
    }
    let finished = dirs.iter().filter(|dir| crate::realise::has_finished(dir));
    let finished: Vec<_> = finished.cloned().collect();
    Ok(EarlierBuilds::new(dirs).with_finished(finished))
}

/// Whether the build in `work` was recorded for the project of `flake`.
pub(crate) fn is_for(work: &Path, flake: &Flake) -> bool {
    id(flake).is_some_and(|id| matches!(recorded(work, &id), Ok(Some(_))))
}

/// Whether the file `path` in the directory of a build says what that is for or when it was
/// used, and nothing about what is in it.
pub(crate) fn is_note(path: &Path) -> bool {
    let name = path.file_name().and_then(|name| name.to_str());
    name.is_some_and(|name| name == RECORD || name == SEEN || name.starts_with(USED))
}

/// Make the build in `work`, which [is_for] a project, its newest one.
pub(crate) fn renew(work: &Path) -> io::Result<()> {
    date(CWD, &work.join(RECORD), SystemTime::now())
}

/// When the build in `work` was recorded, if that was for the project `id`.
fn recorded(work: &Path, id: &str) -> io::Result<Option<SystemTime>> {
    if !work.symlink_metadata()?.is_dir() {
        return Ok(None);
    }
    let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
    let file = File::options()
        .read(true)
        .custom_flags(flags.bits() as i32)
        .open(work.join(RECORD))?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() != id.len() as u64 {
        return Ok(None);
    }
    let mut text = Vec::new();
    file.take(meta.len()).read_to_end(&mut text)?;
    Ok((text == id.as_bytes()).then_some(meta.modified()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn flake(dir: &Path) -> Flake {
        fs::write(dir.join("flake.nix"), "{ outputs = _: { }; }").unwrap();
        Flake {
            snapshot: jdix_nix_build::LocalFlake::snapshot(dir, |_| true).unwrap(),
            root: dir.to_owned(),
            flake_dir: String::new(),
            git: None,
            last_modified: 0,
            remote: None,
        }
    }

    #[test]
    fn every_project_and_output_has_its_own_note() {
        let (one, two) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mut flake_one = flake(one.path());
        let note = |flake: &Flake, attribute, output| Usage::new(flake, attribute, output).note;
        let mut notes = vec![
            note(&flake_one, "packages.x.a", Some("out")),
            note(&flake_one, "packages.x.a", Some("dev")),
            note(&flake_one, "packages.x.a", Some("")),
            note(&flake_one, "packages.x.a", None),
            note(&flake_one, "packages.x.b", Some("out")),
            note(&flake(two.path()), "packages.x.a", Some("out")),
        ];
        assert_eq!(notes[0], note(&flake_one, "packages.x.a", Some("out")));
        flake_one.flake_dir = "sub".into();
        notes.push(note(&flake_one, "packages.x.a", Some("out")));
        for note in &notes {
            let digest = note.strip_prefix("used-").unwrap();
            assert!(digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()));
        }
        let count = notes.len();
        notes.sort();
        notes.dedup();
        assert_eq!(notes.len(), count);

        flake_one.remote = Some(crate::source::RemoteInfo {
            original: serde_json::json!({}),
            resolved: serde_json::json!({}),
            locked: serde_json::json!({}),
        });
        assert_eq!(note(&flake_one, "packages.x.a", Some("out")), "used");
    }

    #[test]
    fn a_note_touches_nothing_but_itself() {
        let dir = tempfile::tempdir().unwrap();
        let usage = Usage {
            note: "used-x".into(),
        };
        // No build there, and none is made.
        let work = dir.path().join("work");
        assert!(usage.try_note(&work).is_err());
        assert!(!work.exists());
        fs::create_dir(&work).unwrap();
        let note = work.join("used-x");

        let other = dir.path().join("other");
        fs::write(&other, "text").unwrap();
        let old = SystemTime::UNIX_EPOCH;
        let file = File::options().write(true).open(&other).unwrap();
        file.set_modified(old).unwrap();
        for hard in [false, true] {
            if hard {
                fs::hard_link(&other, &note).unwrap();
            } else {
                symlink(&other, &note).unwrap();
            }
            assert!(usage.try_note(&work).is_err());
            assert_eq!(fs::metadata(&other).unwrap().modified().unwrap(), old);
            assert_eq!(fs::read_to_string(&other).unwrap(), "text");
            fs::remove_file(&note).unwrap();
        }

        // Many at once.
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| (0..50).for_each(|_| usage.try_note(&work).unwrap()));
            }
        });
        let meta = fs::metadata(&note).unwrap();
        assert_eq!(meta.len(), 0);
        assert!(meta.modified().unwrap() > old);
        assert_eq!(fs::read_dir(&work).unwrap().count(), 1);
    }

    #[test]
    fn a_shell_is_noted_only_in_the_directory_that_was_checked() {
        let dir = tempfile::tempdir().unwrap();
        let usage = Usage {
            note: "used-x".into(),
        };
        let work = dir.path().join("work");
        let moved = dir.path().join("moved");
        fs::create_dir(&work).unwrap();
        let opened = File::open(&work).unwrap();

        // Another program puts its own directory there after the check.
        fs::rename(&work, &moved).unwrap();
        fs::create_dir(&work).unwrap();
        fs::write(work.join(OPENED), "text").unwrap();
        usage.note_opened(&opened, &work, &crate::Quiet);
        assert_eq!(fs::read_to_string(work.join(OPENED)).unwrap(), "text");
        assert_eq!(fs::read_dir(&work).unwrap().count(), 1);
        assert!(moved.join(OPENED).is_file() && moved.join("used-x").is_file());

        // Without the runtime lock, nobody knows whose directory it is.
        let sign = jdix_store::state_directory(&moved.join("store")).unwrap();
        fs::create_dir(sign).unwrap();
        fs::remove_file(moved.join(OPENED)).unwrap();
        fs::remove_file(moved.join("used-x")).unwrap();
        usage.note_unlocked(dir.path(), &moved, &crate::Quiet);
        assert!(!moved.join(OPENED).exists() && moved.join("used-x").is_file());
        usage.note_opened(&opened, &moved, &crate::Quiet);

        // No link is followed, and the use is still noted.
        fs::remove_file(moved.join(OPENED)).unwrap();
        fs::remove_file(moved.join("used-x")).unwrap();
        symlink(work.join(OPENED), moved.join(OPENED)).unwrap();
        usage.note_opened(&opened, &moved, &crate::Quiet);
        assert_eq!(fs::read_to_string(work.join(OPENED)).unwrap(), "text");
        assert!(moved.join("used-x").is_file());
    }

    /// A setup that stopped left its directory, and a cache has the inputs since.
    #[test]
    fn a_shell_whose_inputs_were_not_built_there_is_only_noted_as_used() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path();
        let usage = Usage {
            note: "used-x".into(),
        };
        let opened = File::open(work).unwrap();
        let note = || {
            usage.note_opened(&opened, work, &crate::Quiet);
            assert!(work.join("used-x").is_file());
            work.join(OPENED).exists()
        };
        fs::write(work.join(RECORD), "id").unwrap();
        assert!(!note());
        fs::write(work.join(FINISHED), "").unwrap();
        assert!(note());
        // jdix 1.5 left neither file.
        for name in [RECORD, FINISHED, OPENED] {
            fs::remove_file(work.join(name)).unwrap();
        }
        assert!(note());
    }
}
