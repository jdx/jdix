#![cfg(any(target_os = "linux", target_os = "macos"))]
use jdix_nix_build::activation::{
    ActivationCache, ActivationKey, ActivationLimits, ActivationSource, Lookup, Miss, Reuse,
    Skipped,
};
use jdix_nix_build::{
    ClosureProfile, FetchedArchive, Installable, LocalFlake, LocalGitRevision, LockedFetch,
    LockedFetcher, ResolvedInstallable, SourceCache, TracedResolution,
};
use jdix_nix_eval::verified::{Attribute, AttributeRequest};
use jdix_store::source::{Spool, TarballLimits, nar_from_files, nar_hash};
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

#[path = "activation/random.rs"]
mod random;

const SYSTEM: &str = "x86_64-linux";
const REV: &str = "0123456789abcdef0123456789abcdef01234567";
const OTHER_REV: &str = "89abcdef0123456789abcdef0123456789abcdef";

fn no_network(_: &str) -> std::io::Result<std::io::Empty> {
    panic!("input-free flake attempted a download")
}

// A flake whose outputs read a file, import a module, test for an optional
// file, list a directory and copy a filtered subtree.
const FLAKE: &str = r#"{
  outputs = { self }: let
    mk = system: builtins.derivation {
      name = "probe";
      inherit system;
      builder = "/bin/sh";
      args = [
        (builtins.readFile ./data.txt)
        (import ./lib.nix).value
        (if builtins.pathExists ./optional.nix then "optional" else "none")
        (builtins.concatStringsSep "," (builtins.attrNames (builtins.readDir ./modules)))
        (builtins.getEnv "HOME")
        "${builtins.path {
          path = ./src;
          name = "src";
          filter = path: type: builtins.baseNameOf path != "ignored.txt";
        }}"
      ];
    };
  in {
    packages.x86_64-linux.default = mk "x86_64-linux";
    packages.aarch64-linux.default = mk "aarch64-linux";
    devShells.x86_64-linux.default = mk "x86_64-linux";
    packages.x86_64-linux.rev = builtins.derivation {
      name = "rev-${self.shortRev or "dirty"}";
      system = "x86_64-linux";
      builder = "/bin/sh";
    };
    packages.x86_64-linux.time = builtins.derivation {
      name = "time-${toString (self.lastModified or "none")}";
      system = "x86_64-linux";
      builder = "/bin/sh";
    };
    packages.x86_64-linux.whole = builtins.derivation {
      name = "whole";
      system = "x86_64-linux";
      builder = "/bin/sh";
      args = [ "${self}" ];
    };
  };
}
"#;

const LOCK: &str = r#"{"version":7,"root":"root","nodes":{"root":{"inputs":{}}}}"#;

struct Project {
    _dir: tempfile::TempDir,
    root: PathBuf,
    cache_dir: tempfile::TempDir,
    untracked: BTreeSet<PathBuf>,
    gitlinks: BTreeSet<PathBuf>,
    git: Option<LocalGitRevision>,
    archive: bool,
    last_modified: Option<u64>,
}

impl Project {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for (path, text) in [
            ("flake.nix", FLAKE),
            ("flake.lock", LOCK),
            ("data.txt", "data"),
            ("lib.nix", "{ value = \"lib\"; }"),
            ("README.md", "readme"),
            ("modules/a.nix", "{}"),
            ("src/main.c", "int main;"),
            ("src/ignored.txt", "ignored"),
        ] {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        Self {
            _dir: dir,
            root,
            cache_dir: tempfile::tempdir().unwrap(),
            untracked: BTreeSet::new(),
            gitlinks: BTreeSet::new(),
            git: None,
            archive: false,
            last_modified: None,
        }
    }

    fn cache(&self) -> ActivationCache {
        ActivationCache::open(&self.cache_dir.path().join("activation")).unwrap()
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn key<'a>(&'a self, installable: Installable<'a>, system: &'a str) -> ActivationKey<'a> {
        ActivationKey {
            root: &self.root,
            flake_dir: "",
            system,
            installable,
            profile: ClosureProfile::Standard,
            salt: b"test",
        }
    }

    fn snapshot(&self) -> LocalFlake {
        let untracked = &self.untracked;
        let flake = LocalFlake::snapshot_spooled(
            &self.root,
            "",
            |path| !untracked.contains(path),
            &self.gitlinks,
            Some(&Spool::new(self.cache_dir.path())),
        )
        .unwrap();
        let flake = if self.archive {
            flake.with_archive_source()
        } else {
            flake
        };
        let flake = match self.last_modified {
            Some(time) => flake.with_last_modified(time),
            None => flake,
        };
        match &self.git {
            Some(git) if git.is_dirty() => flake
                .with_dirty_git_revision(git.revision(), git.last_modified())
                .unwrap(),
            Some(git) => flake
                .with_git_revision(git.revision(), git.last_modified(), git.rev_count())
                .unwrap(),
            None => flake,
        }
    }

    fn evaluate(&self, installable: Installable<'_>, system: &str) -> ResolvedInstallable {
        let flake = self.snapshot();
        let traced = traced(&flake, system, installable);
        self.cache()
            .store(&self.key(installable, system), &flake, &traced, b"payload")
            .unwrap()
            .unwrap();
        traced.into_resolved()
    }

    fn lookup(&self, installable: Installable<'_>, system: &str) -> Lookup {
        let untracked = &self.untracked;
        let mut include = |path: &Path| !untracked.contains(path);
        self.cache().lookup(
            &self.key(installable, system),
            ActivationSource {
                include: &mut include,
                gitlinks: &self.gitlinks,
                git: self.git.as_ref(),
                archive: self.archive,
                last_modified: self.last_modified,
            },
        )
    }

    fn hit(&self, installable: Installable<'_>) -> ResolvedInstallable {
        match self.lookup(installable, SYSTEM) {
            Lookup::Hit(hit) => {
                assert_eq!(hit.payload(), b"payload");
                let resolved = hit.resolved().unwrap();
                assert_eq!(hit.drv_path(), resolved.closure.drv_path);
                resolved
            }
            Lookup::Miss(miss) => panic!("expected a hit, got {miss:?}"),
        }
    }

    fn miss(&self, installable: Installable<'_>) -> Miss {
        match self.lookup(installable, SYSTEM) {
            Lookup::Hit(_) => panic!("expected a miss"),
            Lookup::Miss(miss) => miss,
        }
    }
}

const DEFAULT: Installable<'static> = Installable::Package("");

fn traced(flake: &LocalFlake, system: &str, installable: Installable<'_>) -> TracedResolution {
    let inputs = flake.fetch(no_network).unwrap();
    flake
        .resolve_installable_traced(&inputs, system, installable, None)
        .unwrap()
}

fn changed(path: &str) -> Miss {
    Miss::Changed(path.into())
}

#[test]
fn a_hit_returns_the_saved_evaluation_until_a_read_file_changes() {
    let project = Project::new();
    assert_eq!(project.miss(DEFAULT), Miss::Absent);
    let resolved = project.evaluate(DEFAULT, SYSTEM);
    assert_eq!(project.hit(DEFAULT), resolved);
    // Files the evaluation never read do not matter.
    project.write("README.md", "edited");
    project.write("src/ignored.txt", "edited, but filtered out");
    project.write("modules/a.nix", "{ edited = true; }");
    assert_eq!(project.hit(DEFAULT), resolved);

    for (path, text) in [
        ("data.txt", "edited"),
        ("lib.nix", "{ value = \"other\"; }"),
        ("src/main.c", "int main(void);"),
        ("flake.nix", &format!("{FLAKE}\n")),
    ] {
        project.write(path, text);
        assert_eq!(project.miss(DEFAULT), changed(path), "{path}");
        let fresh = project.evaluate(DEFAULT, SYSTEM);
        assert_ne!(fresh.closure.drv_path, resolved.closure.drv_path, "{path}");
        assert_eq!(project.hit(DEFAULT), fresh);
    }
}

#[test]
fn the_lock_system_and_selection_are_part_of_the_entry() {
    let project = Project::new();
    project.evaluate(DEFAULT, SYSTEM);
    assert_eq!(
        project.lookup(DEFAULT, "aarch64-linux").miss(),
        Some(Miss::Absent)
    );
    assert_eq!(project.miss(Installable::DevShell(None)), Miss::Absent);
    let shell = project.evaluate(Installable::DevShell(None), SYSTEM);
    assert_eq!(project.hit(Installable::DevShell(None)), shell);
    let other = project.evaluate(DEFAULT, "aarch64-linux");
    assert!(
        matches!(project.lookup(DEFAULT, "aarch64-linux"), Lookup::Hit(hit) if hit.resolved().unwrap() == other)
    );

    project.write("flake.lock", &format!("{LOCK}\n"));
    assert_eq!(project.miss(DEFAULT), changed("flake.lock"));
    fs::remove_file(project.root.join("flake.lock")).unwrap();
    assert_eq!(project.miss(DEFAULT), changed("flake.lock"));
}

#[test]
fn untracked_files_never_affect_a_lookup() {
    let mut project = Project::new();
    let resolved = project.evaluate(DEFAULT, SYSTEM);
    project.untracked.insert("optional.nix".into());
    project.untracked.insert("modules/b.nix".into());
    project.write("optional.nix", "{}");
    project.write("modules/b.nix", "{}");
    assert_eq!(project.hit(DEFAULT), resolved);
    // Tracking a file the evaluation looked for invalidates the entry.
    project.untracked.remove(Path::new("optional.nix"));
    assert_eq!(project.miss(DEFAULT), changed("optional.nix"));
    project.evaluate(DEFAULT, SYSTEM);
    project.untracked.remove(Path::new("modules/b.nix"));
    assert_eq!(project.miss(DEFAULT), changed("modules"));
    // So does no longer tracking a file it read.
    project.evaluate(DEFAULT, SYSTEM);
    project.untracked.insert("data.txt".into());
    assert_eq!(project.miss(DEFAULT), changed("data.txt"));
}

#[test]
fn a_touched_but_identical_file_revalidates_by_hash() {
    let project = Project::new();
    let resolved = project.evaluate(DEFAULT, SYSTEM);
    let path = project.root.join("data.txt");
    // Replace the file with an identical copy: new inode and times.
    fs::remove_file(&path).unwrap();
    fs::write(&path, "data").unwrap();
    assert_eq!(project.hit(DEFAULT), resolved);
    assert_eq!(project.hit(DEFAULT), resolved);
    // Same size, different contents, same timestamps.
    let times = fs::metadata(&path).unwrap().modified().unwrap();
    fs::write(&path, "atad").unwrap();
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(times)
        .unwrap();
    assert_eq!(project.miss(DEFAULT), changed("data.txt"));
}

#[test]
fn type_and_mode_changes_invalidate() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let project = Project::new();
    project.evaluate(DEFAULT, SYSTEM);
    let path = project.root.join("src/main.c");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(project.miss(DEFAULT), changed("src/main.c"));
    project.evaluate(DEFAULT, SYSTEM);
    fs::rename(
        project.root.join("data.txt"),
        project.root.join("data2.txt"),
    )
    .unwrap();
    symlink("data2.txt", project.root.join("data.txt")).unwrap();
    assert_eq!(project.miss(DEFAULT), changed("data.txt"));
}

#[test]
fn git_metadata_matters_only_as_far_as_the_evaluation_can_see_it() {
    let mut project = Project::new();
    project.git = Some(LocalGitRevision::clean(REV, 1_700_000_000, Some(3)).unwrap());
    let resolved = project.evaluate(DEFAULT, SYSTEM);
    // The default package never forces the metadata, only its shape.
    project.git = Some(LocalGitRevision::clean(OTHER_REV, 1_800_000_000, Some(4)).unwrap());
    assert_eq!(project.hit(DEFAULT), resolved);
    project.git = Some(LocalGitRevision::dirty(REV, 1_700_000_000).unwrap());
    assert_eq!(project.miss(DEFAULT), Miss::Git);
    project.git = None;
    assert_eq!(project.miss(DEFAULT), Miss::Git);

    // `self.shortRev or "dirty"` forces the revision when it exists.
    let rev = Installable::Package("rev");
    project.git = Some(LocalGitRevision::clean(REV, 1_700_000_000, Some(3)).unwrap());
    let clean = project.evaluate(rev, SYSTEM);
    assert!(clean.closure.drv_path.ends_with("-rev-0123456.drv"));
    project.write("README.md", "edited");
    assert_eq!(project.hit(rev), clean);
    project.git = Some(LocalGitRevision::clean(OTHER_REV, 1_700_000_000, Some(3)).unwrap());
    assert_eq!(project.miss(rev), Miss::Git);
    // When it is absent, the dirty shape still selects the fallback.
    project.git = Some(LocalGitRevision::dirty(REV, 1_700_000_000).unwrap());
    let dirty = project.evaluate(rev, SYSTEM);
    assert!(dirty.closure.drv_path.ends_with("-rev-dirty.drv"));
    project.git = Some(LocalGitRevision::clean(REV, 1_700_000_000, Some(3)).unwrap());
    assert_eq!(project.miss(rev), Miss::Git);
}

#[test]
fn the_time_of_a_tree_without_git_matters_as_far_as_the_evaluation_can_see_it() {
    let mut project = Project::new();
    let time = Installable::Package("time");
    let without = project.evaluate(time, SYSTEM);
    assert!(without.closure.drv_path.ends_with("-time-none.drv"));
    // The field now exists, so the fallback is no longer selected.
    project.last_modified = Some(1);
    assert_eq!(project.miss(time), Miss::LastModified);
    let first = project.evaluate(time, SYSTEM);
    assert!(first.closure.drv_path.ends_with("-time-1.drv"));
    assert_eq!(project.hit(time), first);
    project.last_modified = Some(2);
    assert_eq!(project.miss(time), Miss::LastModified);
    let second = project.evaluate(time, SYSTEM);
    assert!(second.closure.drv_path.ends_with("-time-2.drv"));
    project.last_modified = None;
    assert_eq!(project.miss(time), Miss::LastModified);

    // The default package never forces the time, only its presence.
    project.last_modified = Some(1);
    let resolved = project.evaluate(DEFAULT, SYSTEM);
    project.last_modified = Some(2);
    assert_eq!(project.hit(DEFAULT), resolved);
    project.last_modified = None;
    assert_eq!(project.miss(DEFAULT), Miss::LastModified);

    // Git metadata replaces the time.
    project.git = Some(LocalGitRevision::clean(REV, 3, None).unwrap());
    let git = project.evaluate(time, SYSTEM);
    assert!(git.closure.drv_path.ends_with("-time-3.drv"));
    project.last_modified = Some(4);
    assert_eq!(project.hit(time), git);
}

/// Sources by NAR hash.
struct Sources(Vec<(String, Vec<u8>)>);

impl Sources {
    fn with_names(names: &[&str]) -> Self {
        let nars = names
            .iter()
            .map(|text| nar_from_files([("name", text.as_bytes(), false)]).unwrap());
        Self(nars.map(|nar| (nar_hash(&nar), nar)).collect())
    }
}

impl SourceCache for Sources {
    fn open(&self, nar_hash: &str) -> io::Result<Option<Box<dyn io::Read + '_>>> {
        let nar = self.0.iter().find(|(hash, _)| hash == nar_hash);
        Ok(nar.map(|(_, nar)| Box::new(nar.as_slice()) as Box<dyn io::Read>))
    }
    fn store(&self, _: &str, _: &[u8]) -> io::Result<()> {
        panic!("every source is cached")
    }
}

#[test]
fn evaluations_with_overridden_inputs_are_not_cached() {
    let sources = Sources::with_names(&["locked", "overridden"]);
    let lock = |index: usize| {
        let hash = &sources.0[index].0;
        format!(
            r#"{{"version":7,"root":"root","nodes":{{"root":{{"inputs":{{"dep":"dep"}}}},
  "dep":{{"flake":false,"original":{{"type":"github","owner":"o","repo":"r"}},
    "locked":{{"type":"github","owner":"o","repo":"r","rev":"{REV}","narHash":"{hash}"}}}}}}}}"#
        )
    };
    let project = Project::new();
    project.write("flake.lock", &lock(0));
    project.write(
        "flake.nix",
        r#"{
  inputs.dep = { url = "github:o/r"; flake = false; };
  outputs = { self, dep }: {
    packages.x86_64-linux.default = builtins.derivation {
      name = builtins.readFile "${dep}/name";
      system = "x86_64-linux";
      builder = "/bin/sh";
    };
  };
}
"#,
    );
    let evaluate = |flake: &LocalFlake| {
        let inputs = flake
            .fetch_with(&sources, |request| no_network(request.url))
            .unwrap();
        flake
            .resolve_installable_traced(&inputs, SYSTEM, DEFAULT, None)
            .unwrap()
    };
    let plain = project.snapshot();
    let mut overridden = project.snapshot();
    overridden.set_lock_override(lock(1), vec!["dep".into()]);
    let plain_result = evaluate(&plain);
    let overridden_result = evaluate(&overridden);
    let drv = |traced: &TracedResolution| traced.resolved().closure.drv_path.clone();
    assert!(drv(&plain_result).ends_with("-locked.drv"));
    assert!(drv(&overridden_result).ends_with("-overridden.drv"));

    // Both have the same files on the host, so an entry for the override
    // would answer for the lock file.
    let cache = project.cache();
    let store = |flake: &LocalFlake, traced: &TracedResolution| {
        cache
            .store(&project.key(DEFAULT, SYSTEM), flake, traced, b"payload")
            .unwrap()
    };
    for (flake, traced) in [
        (&overridden, &overridden_result),
        (&plain, &overridden_result),
        (&overridden, &plain_result),
    ] {
        assert_eq!(store(flake, traced), Err(Skipped::Overrides));
        assert_eq!(project.miss(DEFAULT), Miss::Absent);
    }
    store(&plain, &plain_result).unwrap();
    assert_eq!(project.hit(DEFAULT), plain_result.into_resolved());
}

#[test]
fn exposing_the_whole_snapshot_depends_on_every_tracked_file() {
    let mut project = Project::new();
    let whole = Installable::Package("whole");
    let resolved = project.evaluate(whole, SYSTEM);
    project.untracked.insert("scratch".into());
    project.write("scratch", "untracked");
    assert_eq!(project.hit(whole), resolved);
    project.write("README.md", "edited");
    assert_eq!(project.miss(whole), changed("README.md"));
    project.evaluate(whole, SYSTEM);
    project.write("new.txt", "tracked");
    assert_eq!(project.miss(whole), changed(""));
}

#[test]
fn the_environment_is_never_read() {
    let project = Project::new();
    let resolved = project.evaluate(DEFAULT, SYSTEM);
    let args = &resolved.closure.derivations[&resolved.closure.drv_path].json["args"];
    // builtins.getEnv "HOME" is empty in pure evaluation.
    assert_eq!(args[4], "");
}

#[test]
fn a_damaged_entry_is_a_miss_and_is_replaced() {
    let project = Project::new();
    let resolved = project.evaluate(DEFAULT, SYSTEM);
    let dir = project.cache_dir.path().join("activation");
    let entry = fs::read_dir(&dir)
        .unwrap()
        .map(|item| item.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "entry"))
        .unwrap();
    let good = fs::read(&entry).unwrap();
    for damaged in [
        Vec::new(),
        good[..good.len() / 2].to_vec(),
        {
            let mut bytes = good.clone();
            let middle = bytes.len() / 2;
            bytes[middle] ^= 1;
            bytes
        },
        b"not an entry".to_vec(),
    ] {
        fs::write(&entry, &damaged).unwrap();
        // Damage past the header shows when the result is read.
        match project.lookup(DEFAULT, SYSTEM) {
            Lookup::Miss(miss) => assert_eq!(miss, Miss::Unreadable),
            Lookup::Hit(hit) => assert!(hit.resolved().is_err()),
        }
    }
    // Damage in the header is a miss.
    let mut bytes = good.clone();
    bytes[40] ^= 1;
    fs::write(&entry, &bytes).unwrap();
    assert_eq!(project.miss(DEFAULT), Miss::Unreadable);
    let fresh = project.evaluate(DEFAULT, SYSTEM);
    assert_eq!(fresh, resolved);
    assert_eq!(project.hit(DEFAULT), resolved);
}

#[test]
fn concurrent_writers_and_readers_see_whole_entries() {
    let project = Project::new();
    let flake = project.snapshot();
    let traced = traced(&flake, SYSTEM, DEFAULT);
    let resolved = traced.resolved();
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                let cache = project.cache();
                for _ in 0..20 {
                    cache
                        .store(&project.key(DEFAULT, SYSTEM), &flake, &traced, b"payload")
                        .unwrap()
                        .unwrap();
                }
            });
            scope.spawn(|| {
                for _ in 0..40 {
                    match project.lookup(DEFAULT, SYSTEM) {
                        Lookup::Hit(hit) => assert_eq!(&hit.resolved().unwrap(), resolved),
                        Lookup::Miss(miss) => assert_eq!(miss, Miss::Absent),
                    }
                }
            });
        }
    });
    assert_eq!(&project.hit(DEFAULT), resolved);
    let leftovers = fs::read_dir(project.cache_dir.path().join("activation"))
        .unwrap()
        .filter(|item| {
            let name = item.as_ref().unwrap().file_name();
            let name = name.to_string_lossy();
            !name.ends_with(".entry") && name != ".lock"
        })
        .count();
    assert_eq!(leftovers, 0);
}

#[test]
fn store_refuses_results_and_keys_for_other_snapshots() {
    let project = Project::new();
    let flake = project.snapshot();
    let resolved = traced(&flake, SYSTEM, DEFAULT);
    let cache = project.cache();
    // A result traced from another snapshot cannot be bound to this one.
    project.write("extra.txt", "not in the evaluated snapshot");
    let other = project.snapshot();
    fs::remove_file(project.root.join("extra.txt")).unwrap();
    assert_eq!(
        cache
            .store(&project.key(DEFAULT, SYSTEM), &other, &resolved, b"")
            .unwrap(),
        Err(Skipped::Key)
    );
    let traced = flake;
    let mut key = project.key(DEFAULT, SYSTEM);
    key.flake_dir = "sub";
    assert_eq!(
        cache.store(&key, &traced, &resolved, b"").unwrap(),
        Err(Skipped::Key)
    );
    // A cache inside the source root is refused.
    let inside = ActivationCache::open(&project.root.join(".cache")).unwrap();
    assert_eq!(
        inside
            .store(&project.key(DEFAULT, SYSTEM), &traced, &resolved, b"")
            .unwrap(),
        Err(Skipped::Key)
    );
    // Even when the root is spelled so it does not lexically contain it.
    fs::create_dir(project.root.join("sub")).unwrap();
    let spelled = project.root.join("sub/..");
    let mut key = project.key(DEFAULT, SYSTEM);
    key.root = &spelled;
    assert_eq!(
        inside.store(&key, &traced, &resolved, b"").unwrap(),
        Err(Skipped::Key)
    );
    fs::remove_dir(project.root.join("sub")).unwrap();
    // A file edited after the snapshot cannot be bound to it.
    project.write("data.txt", "edited");
    assert_eq!(
        cache
            .store(&project.key(DEFAULT, SYSTEM), &traced, &resolved, b"")
            .unwrap(),
        Err(Skipped::Changed("data.txt".into()))
    );
}

#[test]
fn the_oldest_entries_are_collected() {
    let project = Project::new();
    let flake = project.snapshot();
    let resolved = traced(&flake, SYSTEM, DEFAULT);
    let cache = ActivationCache::with_limits(
        &project.cache_dir.path().join("activation"),
        ActivationLimits {
            entries: 2,
            bytes: u64::MAX,
        },
    )
    .unwrap();
    for salt in [b"1", b"2", b"3"] {
        let mut key = project.key(DEFAULT, SYSTEM);
        key.salt = salt;
        cache.store(&key, &flake, &resolved, b"").unwrap().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let entries = fs::read_dir(project.cache_dir.path().join("activation"))
        .unwrap()
        .filter(|item| item.as_ref().unwrap().file_name() != ".lock")
        .count();
    assert_eq!(entries, 2);
}

trait MissExt {
    fn miss(self) -> Option<Miss>;
}

impl MissExt for Lookup {
    fn miss(self) -> Option<Miss> {
        match self {
            Lookup::Hit(_) => None,
            Lookup::Miss(miss) => Some(miss),
        }
    }
}

// Each expression becomes a derivation argument. `whole` says whether the
// result depends on every tracked file, so editing an unread one misses.
#[test]
fn every_way_to_expose_the_snapshot_identity_is_recorded() {
    for (expr, whole) in [
        ("\"plain\"", false),
        ("toString ./src", true),
        ("toString ./.", true),
        ("\"${./.}\"", true),
        ("\"${./src}\"", false),
        ("self.outPath", true),
        ("self.sourceInfo.outPath", true),
        ("self.narHash", true),
        (
            "builtins.toJSON (builtins.unsafeGetAttrPos \"a\" { a = 1; })",
            true,
        ),
        ("builtins.toJSON __curPos", true),
        (
            "toString (builtins.unsafeGetAttrPos \"a\" { a = 1; }).line",
            false,
        ),
        (
            "toString (builtins.attrNames (builtins.unsafeGetAttrPos \"a\" { a = 1; }))",
            false,
        ),
        (
            "\"${builtins.path { path = ./.; filter = p: t: baseNameOf p != \"README.md\"; }}\"",
            true,
        ),
        (
            "\"${builtins.path { path = ./.; name = \"x\"; filter = p: t: baseNameOf p != \"README.md\"; }}\"",
            false,
        ),
        // A filter is given the tree's store path, hash included.
        (
            "\"${builtins.path { path = ./src; name = \"x\"; filter = p: t: builtins.stringLength p > 0; }}\"",
            true,
        ),
        (
            "\"${builtins.filterSource (p: t: baseNameOf (toString p) != \"x\") ./src}\"",
            true,
        ),
        (
            "\"${builtins.filterSource (p: t: baseNameOf p != \"x\") ./src}\"",
            false,
        ),
        (
            "\"${builtins.filterSource (p: t: t != \"symlink\") ./src}\"",
            false,
        ),
        ("builtins.readFile (./. + \"/data.txt\")", false),
        ("builtins.hashFile \"sha256\" ./data.txt", false),
        (
            "toString (builtins.length (builtins.attrNames (builtins.readDir ./src)))",
            false,
        ),
        ("toString (self ? rev)", false),
    ] {
        let project = Project::new();
        project.write(
            "flake.nix",
            &format!(
                r#"{{
  outputs = {{ self }}: {{
    packages.x86_64-linux.default = builtins.derivation {{
      name = "probe";
      system = "x86_64-linux";
      builder = "/bin/sh";
      args = [ ({expr}) ];
    }};
  }};
}}
"#
            ),
        );
        let resolved = project.evaluate(DEFAULT, SYSTEM);
        assert_eq!(project.hit(DEFAULT), resolved, "{expr}");
        project.write("README.md", "edited");
        match project.lookup(DEFAULT, SYSTEM) {
            Lookup::Hit(_) if !whole => {}
            Lookup::Miss(Miss::Changed(path)) if whole => assert_eq!(path, "README.md", "{expr}"),
            other => panic!(
                "{expr}: {}",
                if whole {
                    "expected a miss"
                } else {
                    "expected a hit"
                }
                .to_owned()
                    + &format!(" got {:?}", other.miss())
            ),
        }
    }
}

#[test]
fn git_metadata_values_are_recorded_separately_from_the_tree() {
    let mut project = Project::new();
    project.write(
        "flake.nix",
        r#"{
  outputs = { self }: {
    packages.x86_64-linux.default = builtins.derivation {
      name = "probe-${toString self.lastModified}";
      system = "x86_64-linux";
      builder = "/bin/sh";
    };
  };
}
"#,
    );
    project.git = Some(LocalGitRevision::clean(REV, 1_700_000_000, Some(3)).unwrap());
    let resolved = project.evaluate(DEFAULT, SYSTEM);
    project.write("README.md", "edited");
    assert_eq!(project.hit(DEFAULT), resolved);
    project.git = Some(LocalGitRevision::clean(REV, 1_700_000_001, Some(3)).unwrap());
    assert_eq!(project.miss(DEFAULT), Miss::Git);
}

/// What the public trace says about the metadata when the default package is
/// evaluated with `expr` as an argument, and the derivation it gives.
fn metadata_read(expr: &str, git: Option<LocalGitRevision>) -> (bool, String) {
    let mut project = Project::new();
    project.write(
        "flake.nix",
        &format!(
            r#"{{
  outputs = {{ self }}: let yes = b: if b then "yes" else "no"; in {{
    packages.x86_64-linux.default = builtins.derivation {{
      name = "probe";
      system = "x86_64-linux";
      builder = "/bin/sh";
      args = [ ({expr}) ];
    }};
  }};
}}
"#
        ),
    );
    project.write("scoped.nix", "rev");
    project.git = git;
    project.last_modified = Some(1_700_000_000);
    let traced = traced(&project.snapshot(), SYSTEM, DEFAULT);
    let reads = traced.reads();
    assert!(!reads.identity, "{expr}");
    (reads.metadata, traced.into_resolved().closure.drv_path)
}

fn git_states() -> [Option<LocalGitRevision>; 4] {
    [
        None,
        Some(LocalGitRevision::dirty(REV, 1_700_000_000).unwrap()),
        Some(LocalGitRevision::clean(REV, 1_700_000_000, None).unwrap()),
        Some(LocalGitRevision::clean(REV, 1_700_000_000, Some(3)).unwrap()),
    ]
}

#[test]
fn every_way_to_see_whether_git_metadata_exists_is_recorded() {
    for expr in [
        "self.rev or \"none\"",
        "self.shortRev or \"none\"",
        "self.dirtyRev or \"none\"",
        "self.dirtyShortRev or \"none\"",
        "toString (self.revCount or \"none\")",
        "self.sourceInfo.rev or \"none\"",
        "yes (self ? rev)",
        "yes (self ? dirtyRev)",
        "yes (self ? submodules)",
        "yes (self.sourceInfo ? rev)",
        "yes (self ? sourceInfo.revCount)",
        "yes (builtins.hasAttr \"rev\" self)",
        "yes (builtins.tryEval (self.rev or (throw \"none\"))).success",
        "yes (builtins.unsafeGetAttrPos \"rev\" self == null && self ? rev)",
        "({ rev ? \"none\", ... }: rev) self",
        "({ rev ? \"none\", ... }@args: yes (args ? rev)) self.sourceInfo",
        "with { rev = \"none\"; }; with self; rev",
        "builtins.concatStringsSep \",\" (builtins.attrNames self)",
        "builtins.concatStringsSep \",\" (builtins.attrNames self.sourceInfo)",
        "toString (builtins.length (builtins.attrValues self))",
        "toString (builtins.length (builtins.catAttrs \"rev\" [ self ]))",
        // A set made from it still shows what it lacks.
        "(self // { a = 1; }).rev or \"none\"",
        "({ rev = \"none\"; } // self).rev",
        "(self // { narHash = 1; }).rev or \"none\"",
        "(self // { lastModified = 1; }).rev or \"none\"",
        "yes ((builtins.mapAttrs (n: v: 1) self) ? rev)",
        "yes ((removeAttrs self [ \"narHash\" ]) ? rev)",
        "yes ((removeAttrs self [ \"lastModified\" \"outPath\" ]) ? rev)",
        "yes ((builtins.intersectAttrs { rev = 1; } self) == { })",
        "yes ((builtins.intersectAttrs self { rev = 1; }) == { })",
        "yes ((builtins.intersectAttrs self (builtins.listToAttrs (builtins.genList (i: { name = if i == 0 then \"rev\" else toString i; value = i; }) 40))) == { })",
        "yes ((builtins.zipAttrsWith (n: v: 1) [ self ]) ? rev)",
        "yes ((builtins.derivation (self.sourceInfo // { name = \"inner\"; system = \"x86_64-linux\"; builder = \"/bin/sh\"; outputs = [ \"narHash\" ]; })) ? rev)",
        "yes (self.sourceInfo == { })",
        "yes ({ } == self.sourceInfo)",
        "builtins.scopedImport ({ rev = \"none\"; } // self.sourceInfo) ./scoped.nix",
        "yes (let x = builtins.listToAttrs (map (name: { inherit name; value = 1; }) (builtins.attrNames self)); in x ? rev)",
    ] {
        for git in git_states() {
            assert!(metadata_read(expr, git.clone()).0, "{expr}: {git:?}");
        }
    }
}

/// `narHash` is the only field that every tree has and that stays in `left`, so
/// forcing each of its fields forces metadata only if there is a revision.
#[test]
fn the_first_commit_of_the_same_files_is_seen() {
    let left = "removeAttrs self.sourceInfo [ \"outPath\" \"lastModified\" \"lastModifiedDate\" \"submodules\" ]";
    let drv = "name = \"inner\"; system = \"x86_64-linux\"; builder = \"/bin/sh\";";
    for (expr, differs) in [
        ("builtins.toJSON left".to_owned(), true),
        ("builtins.toJSON [ { a = left; } ]".to_owned(), true),
        ("builtins.toXML left".to_owned(), true),
        (
            format!("(builtins.derivation (left // {{ {drv} }})).drvPath"),
            true,
        ),
        (
            format!(
                "(builtins.derivation (left // {{ {drv} __structuredAttrs = true; }})).drvPath"
            ),
            true,
        ),
        (
            format!(
                "(builtins.derivation {{ {drv} __structuredAttrs = true; inherit left; }}).drvPath"
            ),
            true,
        ),
        ("yes (left == { inherit (left) narHash; })".to_owned(), true),
        (
            "builtins.concatStringsSep \",\" (map toString (builtins.attrValues left))".to_owned(),
            true,
        ),
        // The result is the same, but every field was forced.
        ("builtins.deepSeq left \"x\"".to_owned(), false),
    ] {
        let evaluate = |git: Option<LocalGitRevision>| {
            let mut project = Project::new();
            project.write(
                "flake.nix",
                &format!(
                    r#"{{
  outputs = {{ self }}: let
    yes = b: if b then "yes" else "no";
    left = {left};
  in {{
    packages.x86_64-linux.default = builtins.derivation {{
      name = "probe";
      system = "x86_64-linux";
      builder = "/bin/sh";
      args = [ ({expr}) ];
    }};
  }};
}}
"#
                ),
            );
            project.git = git;
            project.last_modified = Some(1_700_000_000);
            let traced = traced(&project.snapshot(), SYSTEM, DEFAULT);
            let reads = traced.reads();
            assert!(reads.metadata, "{expr}: {reads:?}");
            let drv = project.evaluate(DEFAULT, SYSTEM).closure.drv_path;
            (project, drv)
        };
        let commit = LocalGitRevision::clean(REV, 1_700_000_000, Some(3)).unwrap();
        let (mut project, before) = evaluate(None);
        project.git = Some(commit.clone());
        assert_eq!(project.miss(DEFAULT), Miss::Git, "{expr}");
        let (mut project, after) = evaluate(Some(commit));
        project.git = None;
        assert_eq!(project.miss(DEFAULT), Miss::Git, "{expr}");
        assert_eq!(before != after, differs, "{expr}");
    }
}

/// The outputs of a flake can be another flake of the same tree. Its own metadata takes
/// the place of that one's, so nothing is learned until code asks for it. In a flake of
/// another tree, a name that only the local one has stays.
#[test]
fn a_flake_that_passes_on_another_one_records_what_that_shows() {
    let wrap = r#"{ inputs.sub.url = "github:o/sub"; outputs = { self, sub }: sub; }"#;
    let nar = nar_from_files([("flake.nix", wrap.as_bytes(), false)]).unwrap();
    let hash = nar_hash(&nar);
    let sources = Sources(vec![(hash.clone(), nar)]);
    for (outputs, asked, metadata) in [
        ("sub", "", false),
        ("sub", "yes (self ? packages)", false),
        ("sub", "yes (self ? rev)", true),
        ("{ }", "yes (wrap ? packages)", true),
        ("{ }", "yes (wrap ? dirtyRev)", true),
    ] {
        let mut project = Project::new();
        project.write(
            "flake.nix",
            &format!(
                r#"{{
  inputs.sub.url = "path:./sub";
  inputs.wrap = {{ url = "github:o/wrap"; inputs.sub.follows = "sub"; }};
  outputs = {{ self, sub, wrap }}: let yes = b: if b then "yes" else "no"; in {outputs} // {{
    packages.x86_64-linux.default = builtins.derivation {{
      name = "probe";
      system = "x86_64-linux";
      builder = "/bin/sh";
      args = [ ({asked}) ];
    }};
  }};
}}
"#,
                asked = if asked.is_empty() { "sub.text" } else { asked },
            ),
        );
        project.write(
            "sub/flake.nix",
            r#"{ outputs = { self }: { text = "sub"; }; }"#,
        );
        project.write(
            "flake.lock",
            &format!(
                r#"{{"version":7,"root":"root","nodes":{{"root":{{"inputs":{{"sub":"sub","wrap":"wrap"}}}},
  "sub":{{"original":{{"type":"path","path":"./sub"}},"locked":{{"type":"path","path":"./sub"}},"parent":[]}},
  "wrap":{{"inputs":{{"sub":["sub"]}},"original":{{"type":"github","owner":"o","repo":"wrap"}},
    "locked":{{"type":"github","owner":"o","repo":"wrap","rev":"{REV}","narHash":"{hash}"}}}}}}}}"#
            ),
        );
        for git in git_states() {
            project.git = git;
            let flake = project.snapshot();
            let inputs = flake
                .fetch_with(&sources, |request| no_network(request.url))
                .unwrap();
            let traced = flake
                .resolve_installable_traced(&inputs, SYSTEM, DEFAULT, None)
                .unwrap();
            let case = (outputs, asked, &project.git);
            assert_eq!(traced.reads().metadata, metadata, "{case:?}");
        }
    }
}

#[test]
fn sets_that_do_not_show_git_metadata_do_not_record_it() {
    for expr in [
        "\"plain\"",
        "yes (self ? packages)",
        "yes (self ? missing)",
        "yes (self.outputs ? rev)",
        "toString (builtins.length (builtins.attrNames self.outputs))",
        "yes ({ a = 1; } ? rev)",
        "{ a = \"none\"; }.rev or \"none\"",
        "({ rev ? \"none\", ... }: rev) { a = 1; }",
        "yes ((self // { a = 1; }) ? a)",
        "yes ((removeAttrs self [ \"rev\" ]) ? packages)",
        "yes ((builtins.mapAttrs (n: v: 1) self.inputs) ? rev)",
        "yes ({ inherit self; } ? rev)",
        "yes ((builtins.intersectAttrs { packages = 1; } self) == { })",
    ] {
        let [first, rest @ ..] = git_states().map(|git| {
            let (read, drv) = metadata_read(expr, git.clone());
            assert!(!read, "{expr}: {git:?}");
            drv
        });
        assert!(rest.iter().all(|drv| *drv == first), "{expr}");
    }
}

#[test]
fn nested_flakes_and_gitlinks_follow_the_snapshot_rules() {
    let mut project = Project::new();
    project.write(
        "sub/flake.nix",
        r#"{
  outputs = { self }: {
    packages.x86_64-linux.default = builtins.derivation {
      name = "nested";
      system = "x86_64-linux";
      builder = "/bin/sh";
      args = [ (builtins.toJSON (builtins.readDir ../vendor/lib)) (builtins.readFile ../data.txt) ];
    };
  };
}
"#,
    );
    project.write("vendor/lib/file", "submodule contents");
    project.gitlinks.insert("vendor/lib".into());
    fn key(p: &Project) -> ActivationKey<'_> {
        ActivationKey {
            flake_dir: "sub",
            ..p.key(DEFAULT, SYSTEM)
        }
    }
    let flake =
        LocalFlake::snapshot_at_with_gitlinks(&project.root, "sub", |_| true, &project.gitlinks)
            .unwrap();
    let traced = traced(&flake, SYSTEM, DEFAULT);
    let cache = project.cache();
    cache
        .store(&key(&project), &flake, &traced, b"")
        .unwrap()
        .unwrap();
    let resolved = traced.into_resolved();
    let lookup = |p: &Project| {
        let mut include = |_: &Path| true;
        cache.lookup(
            &key(p),
            ActivationSource {
                include: &mut include,
                gitlinks: &p.gitlinks,
                git: None,
                archive: false,
                last_modified: None,
            },
        )
    };
    assert!(matches!(lookup(&project), Lookup::Hit(hit) if hit.resolved().unwrap() == resolved));
    // A gitlink is an empty directory whatever its checkout holds.
    project.write("vendor/lib/other", "more");
    assert!(matches!(lookup(&project), Lookup::Hit(_)));
    project.write("data.txt", "edited");
    assert_eq!(lookup(&project).miss(), Some(changed("data.txt")));
    project.write("data.txt", "data");
    project.gitlinks.clear();
    assert_eq!(lookup(&project).miss(), Some(changed("vendor/lib")));
}

// As in Nix, only `self` of a Git tree has a `submodules` attribute.
#[test]
fn an_archive_and_a_git_tree_of_the_same_files_do_not_share_an_entry() {
    let mut project = Project::new();
    let kind = r#"{ outputs = { self }: { packages.x86_64-linux.default = derivation { name = if self ? submodules then "git" else "archive"; system = "x86_64-linux"; builder = "/never"; }; }; }"#;
    project.write("flake.nix", kind);
    project.git = Some(LocalGitRevision::clean(REV, 1, None).unwrap());
    for (archive, name) in [(false, "-git.drv"), (true, "-archive.drv")] {
        project.archive = archive;
        let resolved = project.evaluate(DEFAULT, SYSTEM);
        assert!(resolved.closure.drv_path.ends_with(name));
        assert_eq!(project.hit(DEFAULT), resolved);
        project.archive = !archive;
        assert_eq!(project.miss(DEFAULT), Miss::Git);
        // Nor can the evaluation of one be stored for the other.
        project.archive = archive;
        let traced = traced(&project.snapshot(), SYSTEM, DEFAULT);
        project.archive = !archive;
        let stored = project.cache().store(
            &project.key(DEFAULT, SYSTEM),
            &project.snapshot(),
            &traced,
            b"",
        );
        assert_eq!(stored.unwrap(), Err(Skipped::Key));
    }
}

#[test]
fn an_archive_that_ignores_its_submodule_option_is_kept() {
    let mut project = Project::new();
    project.archive = true;
    project.write(
        "flake.nix",
        &FLAKE.replacen('{', "{ inputs.self.submodules = true;", 1),
    );
    let resolved = project.evaluate(DEFAULT, SYSTEM);
    assert_eq!(project.hit(DEFAULT), resolved);
    project.archive = false;
    assert_eq!(project.miss(DEFAULT), Miss::Git);
}

#[test]
fn entries_that_cannot_fit_the_limits_are_not_kept() {
    let project = Project::new();
    let flake = project.snapshot();
    let resolved = traced(&flake, SYSTEM, DEFAULT);
    let dir = project.cache_dir.path().join("activation");
    for limits in [
        ActivationLimits {
            entries: 0,
            bytes: u64::MAX,
        },
        ActivationLimits {
            entries: 8,
            bytes: 16,
        },
    ] {
        let cache = ActivationCache::with_limits(&dir, limits).unwrap();
        assert_eq!(
            cache
                .store(&project.key(DEFAULT, SYSTEM), &flake, &resolved, b"")
                .unwrap(),
            Err(Skipped::Size),
            "{limits:?}"
        );
        assert!(matches!(project.miss(DEFAULT), Miss::Absent));
    }
}

#[test]
fn the_cache_directory_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let project = Project::new();
    let dir = project.cache_dir.path().join("activation");
    ActivationCache::open(&dir).unwrap();
    assert_eq!(
        fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    // Another user could have planted entries in a directory they can write.
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o770)).unwrap();
    assert!(ActivationCache::open(&dir).is_err());
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    let cache = ActivationCache::open(&dir).unwrap();
    // The cache keeps the directory it opened, wherever its path leads now,
    // so a parent another user can write cannot redirect it.
    let moved = project.cache_dir.path().join("moved");
    fs::rename(&dir, &moved).unwrap();
    fs::create_dir(&dir).unwrap();
    let flake = project.snapshot();
    let resolved = traced(&flake, SYSTEM, DEFAULT);
    cache
        .store(&project.key(DEFAULT, SYSTEM), &flake, &resolved, b"")
        .unwrap()
        .unwrap();
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
    let entries = fs::read_dir(&moved)
        .unwrap()
        .filter(|item| {
            item.as_ref()
                .unwrap()
                .path()
                .extension()
                .is_some_and(|ext| ext == "entry")
        })
        .count();
    assert_eq!(entries, 1);
}

#[test]
fn an_entry_that_is_not_a_regular_file_is_a_miss() {
    let project = Project::new();
    project.evaluate(DEFAULT, SYSTEM);
    let dir = project.cache_dir.path().join("activation");
    let entry = fs::read_dir(&dir)
        .unwrap()
        .map(|item| item.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "entry"))
        .unwrap();
    fs::remove_file(&entry).unwrap();
    // A FIFO without a writer must not block the lookup.
    let status = std::process::Command::new("mkfifo")
        .arg(&entry)
        .status()
        .unwrap();
    assert!(status.success());
    assert_eq!(project.miss(DEFAULT), Miss::Unreadable);
}

#[test]
fn names_that_path_resolution_rejects_are_recorded_from_the_index() {
    let project = Project::new();
    project.write("note:old", "kept");
    project.write(
        "flake.nix",
        r#"{
  outputs = { self }: {
    packages.x86_64-linux.default = builtins.derivation {
      name = "probe";
      system = "x86_64-linux";
      builder = "/bin/sh";
      args = [ self.narHash ];
    };
  };
}
"#,
    );
    let resolved = project.evaluate(DEFAULT, SYSTEM);
    assert_eq!(project.hit(DEFAULT), resolved);
    project.write("note:old", "edited");
    assert_eq!(project.miss(DEFAULT), changed("note:old"));
}

const FETCHED: &str = "https://example.com/tree-sitter.json";
const FETCHED_HASH: &str = "sha256-QMeo4s//veIq3I4siKqBWPU617n+nsMXGUwDX6LNG28=";

// Answers every request alike, or refuses it, and counts them.
struct Source {
    nar: Option<Vec<u8>>,
    last_modified: u64,
    requests: std::sync::atomic::AtomicUsize,
}

impl Source {
    fn new() -> Self {
        let nar = jdix_store::source::TarballLimits::default()
            .pin_file(br#"{"metadata":{"version":"4.2.0"}}"#, FETCHED_HASH)
            .unwrap()
            .resident_nar()
            .unwrap()
            .to_vec();
        Self {
            nar: Some(nar),
            last_modified: 7,
            requests: Default::default(),
        }
    }

    fn requests(&self) -> usize {
        self.requests.load(std::sync::atomic::Ordering::Relaxed)
    }
}

impl LockedFetcher for Source {
    fn fetch(&self, request: &LockedFetch) -> Result<FetchedArchive<'_>, String> {
        self.requests
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(request.nar_hash(), Some(FETCHED_HASH));
        Ok(FetchedArchive {
            nar: self.nar.as_deref().ok_or("offline")?,
            nar_hash: FETCHED_HASH,
            last_modified: self.last_modified,
        })
    }
}

fn fetching(url: &str) -> Project {
    let project = Project::new();
    project.write(
        "flake.nix",
        &format!(
            r#"{{
  outputs = {{ self }}: {{
    packages.x86_64-linux.default = builtins.derivation {{
      name = "probe";
      system = "x86_64-linux";
      builder = "/bin/sh";
      args = [
        (builtins.readFile ./data.txt)
        "${{builtins.fetchTree {{ type = "file"; url = "{url}"; narHash = "{FETCHED_HASH}"; }}}}"
      ];
    }};
  }};
}}
"#
        ),
    );
    project
}

// Save an evaluation that fetched, and return its result.
fn save_fetching(project: &Project) -> Result<ResolvedInstallable, Skipped> {
    let flake = project.snapshot();
    let inputs = flake.fetch(no_network).unwrap();
    let traced = flake
        .resolve_installable_traced(&inputs, SYSTEM, DEFAULT, Some(&Source::new()))
        .unwrap();
    let key = project.key(DEFAULT, SYSTEM);
    // Without a fetcher no lookup returns it, so it is not saved either.
    let cache = project.cache();
    let stored = cache.store(&key, &flake, &traced, b"").unwrap();
    assert_eq!(stored, Err(Skipped::Fetches));
    let found = cache
        .resolve_missed_with_fetches(&key, &flake, Miss::Absent, || {
            Ok::<_, std::convert::Infallible>(traced)
        })
        .unwrap();
    match found.reuse {
        Reuse::Stored(_) => Ok(found.resolved),
        Reuse::Skipped(_, skipped) => Err(skipped),
        other => panic!("{other:?}"),
    }
}

fn saved_with(project: &Project, source: &Source) -> Result<ResolvedInstallable, Miss> {
    let key = project.key(DEFAULT, SYSTEM);
    project
        .cache()
        .saved_with_fetches(&key, &project.snapshot(), source)
}

#[test]
fn a_fetched_source_is_asked_for_again_before_reuse() {
    let project = fetching(FETCHED);
    let resolved = save_fetching(&project).unwrap();
    let source = Source::new();
    assert_eq!(saved_with(&project, &source), Ok(resolved));
    assert_eq!(source.requests(), 1);

    // Without a fetcher nothing can be checked.
    let miss = Miss::Fetch(format!("file+{FETCHED}"));
    assert_eq!(project.miss(DEFAULT), miss);
    let flake = project.snapshot();
    let key = project.key(DEFAULT, SYSTEM);
    assert_eq!(project.cache().saved(&key, &flake), Err(miss.clone()));
    match project.cache().lookup_snapshot(&key, &flake) {
        Lookup::Miss(found) => assert_eq!(found, miss),
        hit => panic!("{hit:?}"),
    }
}

/// A caller without a fetcher gets what it always got: no entry of its own.
/// It also leaves the one that is there.
#[test]
fn a_caller_without_a_fetcher_neither_saves_nor_replaces_a_fetching_evaluation() {
    let project = fetching(FETCHED);
    let flake = project.snapshot();
    let key = project.key(DEFAULT, SYSTEM);
    let run = || {
        let evaluate = || {
            let inputs = flake.fetch(no_network).unwrap();
            flake.resolve_installable_traced(&inputs, SYSTEM, DEFAULT, Some(&Source::new()))
        };
        project
            .cache()
            .resolve(&key, &flake, evaluate)
            .unwrap()
            .reuse
    };
    for _ in 0..2 {
        assert_eq!(run(), Reuse::Skipped(Miss::Absent, Skipped::Fetches));
    }
    let resolved = save_fetching(&project).unwrap();
    let miss = Miss::Fetch(format!("file+{FETCHED}"));
    assert_eq!(run(), Reuse::Skipped(miss, Skipped::Fetches));
    assert_eq!(saved_with(&project, &Source::new()), Ok(resolved));
}

#[test]
fn a_fetched_source_that_is_not_the_same_evaluates_again() {
    let project = fetching(FETCHED);
    save_fetching(&project).unwrap();
    let miss = Err(Miss::Fetch(format!("file+{FETCHED}")));
    // No hash covers the time.
    let mut later = Source::new();
    later.last_modified += 1;
    assert_eq!(saved_with(&project, &later), miss);
    // Other bytes, whatever hash the fetcher claims for them.
    let mut other = Source::new();
    other.nar.as_mut().unwrap()[100] ^= 1;
    assert_eq!(saved_with(&project, &other), miss);
    let mut gone = Source::new();
    gone.nar = None;
    assert_eq!(saved_with(&project, &gone), miss);
    assert!(saved_with(&project, &Source::new()).is_ok());
}

/// A request that the fresh evaluation might not make is never sent.
#[test]
fn nothing_is_fetched_for_an_entry_that_misses_anyway() {
    let source = Source::new();
    let project = fetching(FETCHED);
    save_fetching(&project).unwrap();
    project.write("data.txt", "edited");
    assert_eq!(saved_with(&project, &source), Err(changed("data.txt")));
    save_fetching(&project).unwrap();
    project.write("flake.lock", &format!("{LOCK}\n"));
    assert_eq!(saved_with(&project, &source), Err(changed("flake.lock")));

    // Damage the last byte, which is part of the result.
    save_fetching(&project).unwrap();
    let dir = project.cache_dir.path().join("activation");
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|ext| ext == "entry") {
            let mut bytes = fs::read(&path).unwrap();
            *bytes.last_mut().unwrap() ^= 1;
            fs::write(&path, bytes).unwrap();
        }
    }
    assert_eq!(saved_with(&project, &source), Err(Miss::Unreadable));
    assert_eq!(source.requests(), 0);
}

#[test]
fn a_url_with_a_secret_is_not_saved() {
    let project = fetching("https://example.com/a?token=hunter2");
    assert_eq!(save_fetching(&project), Err(Skipped::Fetches));
}

/// The evaluator reports the settings that it ignores, and a saved result
/// has to hold every one of them.
#[test]
fn an_evaluation_with_ignored_settings_is_reused() {
    let project = Project::new();
    let settings = r#"{
  nixConfig = {
    extra-substituters = [ "https://example.invalid" ];
    substituters = [ "https://example.invalid" ];
    trusted-public-keys = [ ];
    bash-prompt = "shell> ";
    max-jobs = 4;
    warn-dirty = false;
  };"#;
    project.write("flake.nix", &FLAKE.replacen('{', settings, 1));
    let flake = project.snapshot();
    let (first, reuse) = resolve(&project, &flake, SELECTED);
    assert_eq!(reuse, Reuse::Stored(Miss::Absent));
    assert_eq!(first.ignored_nix_config.len(), 6);
    assert_eq!(resolve(&project, &flake, SELECTED), (first, Reuse::Hit));
}

#[test]
fn a_new_entry_keeps_its_place_even_if_older_ones_look_newer() {
    let project = Project::new();
    let flake = project.snapshot();
    let resolved = traced(&flake, SYSTEM, DEFAULT);
    let dir = project.cache_dir.path().join("activation");
    let cache = ActivationCache::with_limits(
        &dir,
        ActivationLimits {
            entries: 1,
            bytes: u64::MAX,
        },
    )
    .unwrap();
    let mut old = project.key(DEFAULT, SYSTEM);
    old.salt = b"old";
    cache.store(&old, &flake, &resolved, b"").unwrap().unwrap();
    // As after the clock moved back: the older entry was used "later".
    for item in fs::read_dir(&dir).unwrap() {
        let path = item.unwrap().path();
        if path.extension().is_some_and(|ext| ext == "entry") {
            let future = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(future)
                .unwrap();
        }
    }
    cache
        .store(&project.key(DEFAULT, SYSTEM), &flake, &resolved, b"payload")
        .unwrap()
        .unwrap();
    let entries = fs::read_dir(&dir)
        .unwrap()
        .filter(|item| {
            item.as_ref()
                .unwrap()
                .path()
                .extension()
                .is_some_and(|ext| ext == "entry")
        })
        .count();
    assert_eq!(entries, 1);
    project.hit(DEFAULT);
}

#[test]
fn the_evaluation_must_match_the_key_and_flake_it_is_stored_for() {
    let mut project = Project::new();
    let flake = project.snapshot();
    let resolved = traced(&flake, SYSTEM, DEFAULT);
    let cache = project.cache();
    assert_eq!(
        cache
            .store(
                &project.key(DEFAULT, "aarch64-linux"),
                &flake,
                &resolved,
                b""
            )
            .unwrap(),
        Err(Skipped::Key)
    );
    assert_eq!(
        cache
            .store(
                &project.key(Installable::Package("other"), SYSTEM),
                &flake,
                &resolved,
                b""
            )
            .unwrap(),
        Err(Skipped::Key)
    );
    // The same bytes with another time or revision can evaluate differently.
    project.last_modified = Some(1);
    assert_eq!(
        cache
            .store(
                &project.key(DEFAULT, SYSTEM),
                &project.snapshot(),
                &resolved,
                b""
            )
            .unwrap(),
        Err(Skipped::Key)
    );
    project.git = Some(LocalGitRevision::clean(REV, 1, None).unwrap());
    let revised = project.snapshot();
    assert_eq!(
        cache
            .store(&project.key(DEFAULT, SYSTEM), &revised, &resolved, b"")
            .unwrap(),
        Err(Skipped::Key)
    );
}

#[test]
fn wide_trees_are_checked_without_keeping_every_directory_open() {
    let project = Project::new();
    for n in 0..200 {
        project.write(&format!("wide/d{n}/f"), &n.to_string());
    }
    project.write(
        "flake.nix",
        r#"{
  outputs = { self }: {
    packages.x86_64-linux.default = builtins.derivation {
      name = "probe";
      system = "x86_64-linux";
      builder = "/bin/sh";
      args = [ self.narHash ];
    };
  };
}
"#,
    );
    let resolved = project.evaluate(DEFAULT, SYSTEM);
    assert_eq!(project.hit(DEFAULT), resolved);
    project.write("wide/d150/f", "edited");
    assert_eq!(project.miss(DEFAULT), changed("wide/d150/f"));
}

#[test]
fn opening_the_cache_reclaims_what_interrupted_writers_left() {
    let project = Project::new();
    let dir = project.cache_dir.path().join("activation");
    ActivationCache::open(&dir).unwrap();
    let stale = dir.join(".tmp-1-dead");
    let fresh = dir.join(".tmp-2-writing");
    fs::write(&stale, "partial").unwrap();
    fs::write(&fresh, "partial").unwrap();
    let past = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 3600);
    fs::File::options()
        .write(true)
        .open(&stale)
        .unwrap()
        .set_modified(past)
        .unwrap();
    // Collection takes the lock that publication holds and skips while
    // another process has it.
    let lock = fs::File::open(dir.join(".lock")).unwrap();
    rustix::fs::flock(&lock, rustix::fs::FlockOperation::LockExclusive).unwrap();
    ActivationCache::open(&dir).unwrap();
    assert!(stale.exists());
    // Unlocked explicitly, not by closing: a child another test forks
    // meanwhile holds a copy of the descriptor, and with it the lock,
    // until it execs, longer than collection's few tries wait.
    rustix::fs::flock(&lock, rustix::fs::FlockOperation::Unlock).unwrap();
    drop(lock);
    ActivationCache::open(&dir).unwrap();
    assert!(!stale.exists());
    // A writer may still be working on a recent one.
    assert!(fresh.exists());
}

#[test]
fn round_trips_and_verifies_builtins_to_file_generated_texts() {
    let project = Project::new();
    project.write(
        "flake.nix",
        r##"{
  outputs = { self }: let
    inner = builtins.toFile "inner.tsv" "ref=${./data.txt}\n";
    outer = builtins.toFile "builder.sh" "#!/bin/sh\ncat ${inner} > $out\n";
  in {
    packages.x86_64-linux.default = builtins.derivation {
      name = "tofile-probe";
      system = "x86_64-linux";
      builder = "/bin/sh";
      args = [ outer ];
    };
  };
}
"##,
    );
    let resolved = project.evaluate(DEFAULT, SYSTEM);
    assert_eq!(resolved.closure.generated_texts.len(), 2);
    let hit = project.hit(DEFAULT);
    assert_eq!(hit, resolved);
    assert_eq!(
        hit.closure.generated_texts,
        resolved.closure.generated_texts
    );
}

// Resolve through the cache as a command does.
fn resolve(
    project: &Project,
    flake: &LocalFlake,
    (installable, system, salt): (Installable<'_>, &str, &[u8]),
) -> (ResolvedInstallable, Reuse) {
    let key = flake.activation_key(&project.root, system, installable, salt);
    let found = project
        .cache()
        .resolve(&key, flake, || {
            Ok::<_, std::convert::Infallible>(traced(flake, system, installable))
        })
        .unwrap();
    (found.resolved, found.reuse)
}

const SELECTED: (Installable<'static>, &str, &[u8]) = (DEFAULT, SYSTEM, b"salt");

#[test]
fn an_unchanged_snapshot_is_never_evaluated_again() {
    let project = Project::new();
    let flake = project.snapshot();
    let (first, reuse) = resolve(&project, &flake, SELECTED);
    assert_eq!(reuse, Reuse::Stored(Miss::Absent));

    // Edits to files the evaluation never read change the snapshot, not the
    // result.
    for edit in [None, Some("README.md"), Some("src/ignored.txt")] {
        if let Some(path) = edit {
            project.write(path, "edited");
        }
        let flake = project.snapshot();
        let key = flake.activation_key(&project.root, SYSTEM, DEFAULT, b"salt");
        let found = project
            .cache()
            .resolve(&key, &flake, || -> Result<_, String> {
                panic!("evaluated again after editing {edit:?}")
            })
            .unwrap();
        assert_eq!(found.reuse, Reuse::Hit);
        assert_eq!(found.resolved, first);
        assert_eq!(
            found.resolved,
            traced(&flake, SYSTEM, DEFAULT).into_resolved()
        );
    }
}

#[test]
fn every_change_an_evaluation_could_see_evaluates_again() {
    type Edit = fn(&Project);
    let edits: [(Edit, &str); 8] = [
        (|p| p.write("data.txt", "DATA"), "data.txt"),
        (|p| p.write("lib.nix", "{ value = \"bil\"; }"), "lib.nix"),
        (|p| p.write("optional.nix", "{}"), "optional.nix"),
        (|p| p.write("modules/b.nix", "{}"), "modules"),
        (|p| p.write("src/main.c", "int niam;"), "src/main.c"),
        (|p| p.write("flake.nix", &format!("{FLAKE}\n")), "flake.nix"),
        (
            |p| p.write("flake.lock", &format!("{LOCK}\n")),
            "flake.lock",
        ),
        (
            |p| {
                fs::remove_file(p.root.join("modules/a.nix")).unwrap();
                fs::create_dir(p.root.join("modules/a.nix")).unwrap();
            },
            "modules",
        ),
    ];
    for (edit, path) in edits {
        let project = Project::new();
        resolve(&project, &project.snapshot(), SELECTED);
        edit(&project);
        let flake = project.snapshot();
        let (resolved, reuse) = resolve(&project, &flake, SELECTED);
        assert_eq!(reuse, Reuse::Stored(changed(path)));
        assert_eq!(resolved, traced(&flake, SYSTEM, DEFAULT).into_resolved());
        assert_eq!(resolve(&project, &flake, SELECTED).1, Reuse::Hit);
    }
}

#[test]
fn a_snapshot_lookup_compares_the_selection_policy_and_metadata() {
    let mut project = Project::new();
    project.git = Some(LocalGitRevision::clean(REV, 1, Some(1)).unwrap());
    let flake = project.snapshot();
    resolve(&project, &flake, SELECTED);
    for other in [
        (DEFAULT, "aarch64-linux", &b"salt"[..]),
        (Installable::DevShell(None), SYSTEM, b"salt"),
        (Installable::Package("default"), SYSTEM, b"salt"),
        (DEFAULT, SYSTEM, b"another policy"),
    ] {
        assert_eq!(
            resolve(&project, &flake, other).1,
            Reuse::Stored(Miss::Absent),
            "{other:?}"
        );
    }
    let larger = project
        .snapshot()
        .with_closure_profile(ClosureProfile::Nixpkgs);
    assert_eq!(
        resolve(&project, &larger, SELECTED).1,
        Reuse::Stored(Miss::Absent)
    );
    // A key made for another profile or directory never answers.
    let key = larger.activation_key(&project.root, SYSTEM, DEFAULT, b"salt");
    assert!(matches!(
        project.cache().lookup_snapshot(&key, &flake),
        Lookup::Miss(Miss::Key)
    ));

    // Another commit of the same files matters only if the evaluation used
    // the revision. A dirty tree always does.
    let rev = (Installable::Package("rev"), SYSTEM, &b"salt"[..]);
    resolve(&project, &flake, rev);
    project.git = Some(LocalGitRevision::clean(OTHER_REV, 2, Some(2)).unwrap());
    let flake = project.snapshot();
    assert_eq!(resolve(&project, &flake, SELECTED).1, Reuse::Hit);
    let (resolved, reuse) = resolve(&project, &flake, rev);
    assert_eq!(reuse, Reuse::Stored(Miss::Git));
    assert!(resolved.closure.drv_path.ends_with("-rev-89abcde.drv"));
    project.git = Some(LocalGitRevision::dirty(OTHER_REV, 2).unwrap());
    let flake = project.snapshot();
    assert_eq!(
        resolve(&project, &flake, SELECTED).1,
        Reuse::Stored(Miss::Git)
    );
}

/// The files of `project` as a downloaded archive, which is still in a file.
fn archived(project: &Project) -> LocalFlake {
    let captured = project.snapshot();
    let mut file = tempfile::tempfile().unwrap();
    io::Write::write_all(&mut file, captured.try_nar().unwrap()).unwrap();
    let archive = TarballLimits::default()
        .read_large_nar_file(file, captured.nar_hash())
        .unwrap();
    LocalFlake::from_archive(archive, "")
        .unwrap()
        .with_archive_source()
        .with_last_modified(project.last_modified.unwrap_or(1))
}

fn resolve_archive(
    project: &Project,
    flake: &LocalFlake,
    installable: Installable<'_>,
) -> (ResolvedInstallable, Reuse) {
    // No directory of this name exists.
    let key = ActivationKey {
        root: Path::new("remote-1"),
        ..project.key(installable, SYSTEM)
    };
    let evaluate = || Ok::<_, std::convert::Infallible>(traced(flake, SYSTEM, installable));
    let found = project.cache().resolve(&key, flake, evaluate).unwrap();
    assert_eq!(
        found.resolved,
        traced(flake, SYSTEM, installable).into_resolved()
    );
    (found.resolved, found.reuse)
}

#[test]
fn an_archive_is_only_compared_with_what_the_evaluation_saw_of_it() {
    let mut project = Project::new();
    let whole = Installable::Package("whole");
    let time = Installable::Package("time");
    for installable in [DEFAULT, whole, time] {
        let flake = archived(&project);
        let (_, reuse) = resolve_archive(&project, &flake, installable);
        assert_eq!(reuse, Reuse::Stored(Miss::Absent));
        let (_, reuse) = resolve_archive(&project, &archived(&project), installable);
        assert_eq!(reuse, Reuse::Hit);
    }

    // Another commit, with a change that only one of them can see.
    project.write("README.md", "edited");
    let flake = archived(&project);
    assert_eq!(resolve_archive(&project, &flake, DEFAULT).1, Reuse::Hit);
    assert_eq!(resolve_archive(&project, &flake, time).1, Reuse::Hit);
    let (_, reuse) = resolve_archive(&project, &flake, whole);
    assert_eq!(reuse, Reuse::Stored(changed("")));
    assert_eq!(resolve_archive(&project, &flake, whole).1, Reuse::Hit);

    project.last_modified = Some(2);
    let flake = archived(&project);
    assert_eq!(resolve_archive(&project, &flake, DEFAULT).1, Reuse::Hit);
    let (_, reuse) = resolve_archive(&project, &flake, time);
    assert_eq!(reuse, Reuse::Stored(Miss::LastModified));

    for (path, text) in [
        ("data.txt", "DATA"),
        ("modules/b.nix", "{}"),
        ("flake.lock", &format!("{LOCK}\n")),
    ] {
        project.write(path, text);
        let flake = archived(&project);
        let (_, reuse) = resolve_archive(&project, &flake, DEFAULT);
        let seen = path.replace("/b.nix", "");
        assert_eq!(reuse, Reuse::Stored(changed(&seen)));
    }
}

/// A caller can change the file afterwards.
#[test]
fn an_archive_that_a_caller_gave_does_not_need_its_file() {
    let project = Project::new();
    let captured = project.snapshot();
    let mut file = tempfile::tempfile().unwrap();
    io::Write::write_all(&mut file, captured.try_nar().unwrap()).unwrap();
    let archive = TarballLimits::default()
        .read_large_nar_file(file.try_clone().unwrap(), captured.nar_hash())
        .unwrap();
    let flake = LocalFlake::from_archive(archive, "").unwrap();
    file.set_len(0).unwrap();
    assert_eq!(flake.try_nar().unwrap(), captured.try_nar().unwrap());
    let source = flake.source().unwrap();
    let lock = source.file_contents("flake.lock").unwrap();
    assert_eq!(lock.bytes().unwrap(), LOCK.as_bytes());
    let evaluated = |flake| traced(flake, SYSTEM, DEFAULT).into_resolved();
    assert_eq!(evaluated(&flake), evaluated(&captured));
}

/// Its files are read one by one, and not from memory.
#[test]
fn a_large_project_is_saved_and_compared_like_a_small_one() {
    let project = Project::new();
    let whole = Installable::Package("whole");
    let whole = (whole, SYSTEM, project.key(whole, SYSTEM).salt);
    let reuse = || resolve(&project, &project.snapshot(), whole).1;
    project.write("large", &"x".repeat(9 << 20));
    assert_eq!(reuse(), Reuse::Stored(Miss::Absent));
    assert!(matches!(project.lookup(whole.0, SYSTEM), Lookup::Hit(_)));
    assert_eq!(reuse(), Reuse::Hit);
    project.write("large", &format!("{}y", "x".repeat((9 << 20) - 1)));
    assert_eq!(reuse(), Reuse::Stored(changed("large")));
    assert_eq!(reuse(), Reuse::Hit);
}

/// Even if a caller names a directory with the same files.
#[test]
fn an_archive_that_was_seen_as_a_whole_never_matches_a_directory() {
    let mut project = Project::new();
    project.archive = true;
    project.last_modified = Some(1);
    let whole = Installable::Package("whole");
    for (installable, hit) in [(DEFAULT, true), (whole, false)] {
        let flake = archived(&project);
        let key = project.key(installable, SYSTEM);
        let evaluation = traced(&flake, SYSTEM, installable);
        let stored = project.cache().store(&key, &flake, &evaluation, b"payload");
        stored.unwrap().unwrap();
        match project.lookup(installable, SYSTEM) {
            Lookup::Hit(_) => assert!(hit),
            Lookup::Miss(miss) => assert_eq!((hit, miss), (false, changed(""))),
        }
    }
}

#[test]
fn a_snapshot_lookup_ignores_later_edits_on_the_host() {
    let project = Project::new();
    let before = project.snapshot();
    let (first, _) = resolve(&project, &before, SELECTED);
    project.write("data.txt", "DATA");
    // The host moved on, but this snapshot is what the caller goes on to use.
    let (resolved, reuse) = resolve(&project, &before, SELECTED);
    assert_eq!((resolved, reuse), (first, Reuse::Hit));
    assert_eq!(project.miss(DEFAULT), Miss::Absent);
    // An evaluation of a snapshot the host no longer matches is not saved.
    let system = "aarch64-linux";
    assert_eq!(
        resolve(&project, &before, (DEFAULT, system, b"salt")).1,
        Reuse::Skipped(Miss::Absent, Skipped::Changed("data.txt".into()))
    );
}

#[test]
fn a_damaged_result_is_evaluated_again_and_replaced() {
    let project = Project::new();
    let flake = project.snapshot();
    let (first, _) = resolve(&project, &flake, SELECTED);
    let entry = fs::read_dir(project.cache_dir.path().join("activation"))
        .unwrap()
        .map(|item| item.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "entry"))
        .unwrap();
    // The header still verifies; only the result does not.
    let mut bytes = fs::read(&entry).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(&entry, bytes).unwrap();
    let (resolved, reuse) = resolve(&project, &flake, SELECTED);
    assert_eq!(resolved, first);
    assert_eq!(reuse, Reuse::Stored(Miss::Unreadable));
    assert_eq!(resolve(&project, &flake, SELECTED).1, Reuse::Hit);
}

#[test]
fn a_failed_evaluation_is_reported_and_not_saved() {
    let project = Project::new();
    let flake = project.snapshot();
    let key = flake.activation_key(&project.root, SYSTEM, DEFAULT, b"salt");
    let failed = project.cache().resolve(&key, &flake, || Err("failed"));
    assert_eq!(failed.unwrap_err(), "failed");
    assert_eq!(
        resolve(&project, &flake, SELECTED).1,
        Reuse::Stored(Miss::Absent)
    );
}

#[test]
fn an_overridden_lock_neither_finds_nor_leaves_an_entry() {
    let project = Project::new();
    resolve(&project, &project.snapshot(), SELECTED);
    let mut overridden = project.snapshot();
    overridden.set_lock_override(LOCK.into(), Vec::new());
    assert_eq!(
        resolve(&project, &overridden, SELECTED).1,
        Reuse::Skipped(Miss::Key, Skipped::Overrides)
    );
}

#[test]
fn an_evaluation_that_reads_a_build_output_is_not_cached() {
    struct Refuse;
    impl LockedFetcher for Refuse {
        fn fetch(&self, _: &LockedFetch) -> Result<FetchedArchive<'_>, String> {
            panic!("nothing is fetched")
        }
    }
    let project = Project::new();
    project.write(
        "flake.nix",
        r#"{ outputs = { self }: let
  mk = name: derivation { inherit name; system = "x86_64-linux"; builder = "/never"; };
in {
  packages.x86_64-linux.default = mk (import (mk "generator"));
  packages.x86_64-linux.plain = mk "plain";
}; }"#,
    );
    let flake = project.snapshot();
    let inputs = flake.fetch(no_network).unwrap();
    let run = |name: &'static str| {
        let installable = Installable::Package(name);
        let key = flake.activation_key(&project.root, SYSTEM, installable, b"salt");
        project.cache().resolve(&key, &flake, || {
            flake.resolve_with_imports_traced(&inputs, SYSTEM, installable, &Refuse, |producer| {
                let dir = tempfile::tempdir().unwrap();
                fs::write(dir.path().join("default.nix"), "\"generated\"").unwrap();
                let output = jdix_store::source::SourceSnapshot::capture(
                    dir.path(),
                    |_| true,
                    &BTreeSet::new(),
                )
                .unwrap();
                Ok((producer.outputs()["out"].clone(), output))
            })
        })
    };
    for _ in 0..2 {
        let found = run("").unwrap();
        assert!(found.resolved.closure.drv_path.ends_with("-generated.drv"));
        assert_eq!(found.reuse, Reuse::Skipped(Miss::Absent, Skipped::Imports));
    }
    // The same entry point caches what needs no build.
    let fresh = run("plain").unwrap();
    assert_eq!(fresh.reuse, Reuse::Stored(Miss::Absent));
    let again = run("plain").unwrap();
    assert_eq!((again.resolved, again.reuse), (fresh.resolved, Reuse::Hit));
}

/// Nothing else tells the user that an input is from another source than declared, so a
/// caller has to accept that, and gets the list.
#[test]
fn a_replaced_input_is_refused_until_the_caller_accepts_it() {
    let sources = Sources::with_names(&["other"]);
    let hash = &sources.0[0].0;
    let lock = format!(
        r#"{{"version":7,"root":"root","nodes":{{"root":{{"inputs":{{"dep":"dep"}}}},
  "dep":{{"flake":false,"original":{{"type":"github","owner":"o","repo":"r"}},
    "locked":{{"type":"github","owner":"x","repo":"y","rev":"{REV}","narHash":"{hash}"}}}}}}}}"#
    );
    let project = Project::new();
    project.write("flake.lock", &lock);
    project.write(
        "flake.nix",
        r#"{
  inputs.dep = { url = "github:o/r"; flake = false; };
  outputs = { self, dep }: {
    packages.x86_64-linux.default = builtins.derivation {
      name = builtins.readFile "${dep}/name";
      system = "x86_64-linux";
      builder = "/bin/sh";
    };
  };
}
"#,
    );
    let send = |request: &jdix_nix_build::Request<'_>| no_network(request.url);
    let line = format!("input 'dep' is locked to 'github:x/y/{REV}', but declared as 'github:o/r'");
    let outputs = AttributeRequest::new(Attribute::Outputs);
    let refused = |flake: &LocalFlake| {
        let inputs = flake.fetch_with(&sources, send).unwrap();
        let available = flake.fetch_available(&sources, send).unwrap();
        for inputs in [&inputs, &available] {
            let errors = [
                flake.resolve_installable(inputs, SYSTEM, DEFAULT).map(drop),
                flake
                    .resolve_installable_traced(inputs, SYSTEM, DEFAULT, None)
                    .map(drop),
                flake
                    .evaluate_attribute(inputs, SYSTEM, outputs, None)
                    .map(drop),
            ];
            for error in errors {
                let text = error.unwrap_err().to_string();
                assert!(text.contains(&line), "{text}");
            }
        }
        let error = flake.check_cached_declarations(&sources).unwrap_err();
        assert!(error.to_string().contains(&line), "{error}");
    };
    let evaluate = |flake: &LocalFlake| {
        let inputs = flake.fetch_with(&sources, send).unwrap();
        let traced = flake
            .resolve_installable_traced(&inputs, SYSTEM, DEFAULT, None)
            .unwrap();
        let drv = &traced.resolved().closure.drv_path;
        assert!(drv.ends_with("-other.drv"), "{drv}");
        flake.fetch_available(&sources, send).unwrap();
        traced
    };
    let mut flake = project.snapshot();
    refused(&flake);
    let accepted = flake.accept_replaced_inputs();
    assert_eq!(accepted.len(), 1);
    assert_eq!(accepted[0].to_string(), line);
    let traced = evaluate(&flake);
    flake.check_cached_declarations(&sources).unwrap();

    // A saved evaluation doesn't let another caller past it.
    let cache = project.cache();
    let key = project.key(DEFAULT, SYSTEM);
    cache
        .store(&key, &flake, &traced, b"payload")
        .unwrap()
        .unwrap();
    assert!(matches!(
        cache.lookup_snapshot(&key, &flake),
        Lookup::Hit(_)
    ));
    assert!(matches!(
        cache.lookup_snapshot(&key, &project.snapshot()),
        Lookup::Miss(Miss::Key)
    ));

    // A new lock needs a new answer. The user has named the source of an override.
    flake.set_lock_override(lock.clone(), Vec::new());
    refused(&flake);
    flake.set_lock_override(lock, vec!["dep".into()]);
    evaluate(&flake);
    assert!(flake.accept_replaced_inputs().is_empty());
}

/// As for every input that evaluation cannot use, only a package that needs it fails.
#[test]
fn a_refused_replaced_input_can_stay_unused() {
    let sources = Sources::with_names(&["other"]);
    let hash = &sources.0[0].0;
    let project = Project::new();
    project.write(
        "flake.lock",
        &format!(
            r#"{{"version":7,"root":"root","nodes":{{"root":{{"inputs":{{"dep":"dep"}}}},
  "dep":{{"flake":false,"original":{{"type":"tarball","url":"https://a.example/r.tar.gz"}},
    "locked":{{"type":"github","owner":"x","repo":"y","rev":"{REV}","narHash":"{hash}"}}}}}}}}"#
        ),
    );
    project.write(
        "flake.nix",
        r#"{
  inputs.dep = { url = "https://a.example/r.tar.gz"; flake = false; };
  outputs = { self, dep }: {
    packages.x86_64-linux = let
      mk = name: builtins.derivation { inherit name; system = "x86_64-linux"; builder = "/x"; };
    in { default = mk "plain"; needs = mk (builtins.readFile "${dep}/name"); };
  };
}
"#,
    );
    let send = |request: &jdix_nix_build::Request<'_>| no_network(request.url);
    let evaluate = |flake: &LocalFlake, name| {
        let inputs = flake.fetch_available(&sources, send).unwrap();
        let resolved = flake.resolve_installable(&inputs, SYSTEM, Installable::Package(name));
        resolved
            .map(|resolved| resolved.closure.drv_path)
            .map_err(|err| err.to_string())
    };
    let mut flake = project.snapshot();
    assert!(evaluate(&flake, "").unwrap().ends_with("-plain.drv"));
    let error = evaluate(&flake, "needs").unwrap_err();
    let line = format!(
        "input 'dep' is locked to 'github:x/y/{REV}', but declared as 'https://a.example/r.tar.gz'"
    );
    assert!(error.contains(&line), "{error}");
    assert_eq!(flake.accept_replaced_inputs()[0].to_string(), line);
    assert!(evaluate(&flake, "needs").unwrap().ends_with("-other.drv"));
}

/// Nor does a saved evaluation that fetched sources, and nothing is asked for.
#[test]
fn a_fetching_evaluation_with_a_replaced_input_is_a_miss_until_accepted() {
    let sources = Sources::with_names(&["other"]);
    let hash = &sources.0[0].0;
    let project = fetching(FETCHED);
    let flake = fs::read_to_string(project.root.join("flake.nix")).unwrap();
    let input = r#"{ inputs.dep = { url = "github:o/r"; flake = false; };"#;
    let flake = flake
        .replacen('{', input, 1)
        .replacen("{ self }:", "{ self, dep }:", 1);
    project.write("flake.nix", &flake);
    project.write(
        "flake.lock",
        &format!(
            r#"{{"version":7,"root":"root","nodes":{{"root":{{"inputs":{{"dep":"dep"}}}},
  "dep":{{"flake":false,"original":{{"type":"github","owner":"o","repo":"r"}},
    "locked":{{"type":"github","owner":"x","repo":"y","rev":"{REV}","narHash":"{hash}"}}}}}}}}"#
        ),
    );
    let mut flake = project.snapshot();
    assert_eq!(flake.accept_replaced_inputs().len(), 1);
    let inputs = flake
        .fetch_with(&sources, |request| no_network(request.url))
        .unwrap();
    let traced = flake
        .resolve_installable_traced(&inputs, SYSTEM, DEFAULT, Some(&Source::new()))
        .unwrap();
    let key = project.key(DEFAULT, SYSTEM);
    let cache = project.cache();
    let found = cache
        .resolve_missed_with_fetches(&key, &flake, Miss::Absent, || {
            Ok::<_, std::convert::Infallible>(traced)
        })
        .unwrap();
    assert!(matches!(found.reuse, Reuse::Stored(_)), "{:?}", found.reuse);

    let source = Source::new();
    assert_eq!(saved_with(&project, &source), Err(Miss::Key));
    assert_eq!(source.requests(), 0);
    let saved = cache.saved_with_fetches(&key, &flake, &source);
    assert_eq!(saved, Ok(found.resolved));
    assert_eq!(source.requests(), 1);
}

/// `mid` has the `lib` of `parent` follow its own, but the lock pins one. Clones of a
/// flake share what evaluation accepted. One that cannot have `mid` finds nothing, and
/// must not hide what another one uses, also if it runs in the middle of that.
#[test]
fn an_accepted_separate_pin_outlives_an_evaluation_without_it() {
    struct During<F>(Source, F);
    impl<F: Fn() + Send + Sync> LockedFetcher for During<F> {
        fn fetch(&self, request: &LockedFetch) -> Result<FetchedArchive<'_>, String> {
            (self.1)();
            self.0.fetch(request)
        }
    }
    let flakes = [
        ("old", r#"{ outputs = _: { name = "old"; }; }"#),
        ("new", r#"{ outputs = _: { name = "new"; }; }"#),
        (
            "parent",
            r#"{ inputs.lib.url = "github:o/old"; outputs = { self, lib }: { inherit (lib) name; }; }"#,
        ),
        (
            "mid",
            r#"{
  inputs.lib.url = "github:o/new";
  inputs.parent = { url = "github:o/parent"; inputs.lib.follows = "lib"; };
  outputs = { self, lib, parent }: { inherit (parent) name; };
}"#,
        ),
    ];
    let nars = flakes.map(|(_, text)| {
        let nar = nar_from_files([("flake.nix", text.as_bytes(), false)]).unwrap();
        (nar_hash(&nar), nar)
    });
    let node = |index: usize, inputs: &str| {
        let (name, hash) = (flakes[index].0, &nars[index].0);
        format!(
            r#""{name}":{{"inputs":{{{inputs}}},"original":{{"type":"github","owner":"o","repo":"{name}"}},
  "locked":{{"type":"github","owner":"o","repo":"{name}","rev":"{REV}","narHash":"{hash}"}}}}"#
        )
    };
    let nodes = [
        node(0, ""),
        node(1, ""),
        node(2, r#""lib":"old""#),
        node(3, r#""lib":"new","parent":"parent""#),
    ];
    let project = Project::new();
    project.write(
        "flake.lock",
        &format!(
            r#"{{"version":7,"root":"root","nodes":{{"root":{{"inputs":{{"mid":"mid"}}}},{}}}}}"#,
            nodes.join(",")
        ),
    );
    project.write(
        "flake.nix",
        &format!(
            r#"{{
  inputs.mid.url = "github:o/mid";
  outputs = {{ self, mid }}: {{
    packages.x86_64-linux = let
      mk = name: args: builtins.derivation {{
        inherit name args; system = "x86_64-linux"; builder = "/bin/sh";
      }};
    in {{
      plain = mk "plain" [ ];
      default = mk mid.name [
        "${{builtins.fetchTree {{ type = "file"; url = "{FETCHED}"; narHash = "{FETCHED_HASH}"; }}}}"
      ];
    }};
  }};
}}
"#
        ),
    );
    let mut flake = project.snapshot();
    flake.accept_separate_inputs();
    let all = Sources(nars.to_vec());
    let inputs = flake
        .fetch_with(&all, |request| no_network(request.url))
        .unwrap();
    let without_mid = Sources(nars[..3].to_vec());
    let plain = |flake: &LocalFlake| {
        let refuse = |_: &jdix_nix_build::Request<'_>| -> io::Result<io::Empty> {
            Err(io::Error::other("offline"))
        };
        let inputs = flake.fetch_available(&without_mid, refuse).unwrap();
        let installable = Installable::Package("plain");
        flake
            .resolve_installable_traced(&inputs, SYSTEM, installable, None)
            .unwrap()
    };

    // Alone, it finds nothing.
    let mut alone = project.snapshot();
    alone.accept_separate_inputs();
    plain(&alone);
    assert!(alone.separate_inputs().is_empty());

    let clone = flake.clone();
    let fetcher = During(Source::new(), || {
        plain(&clone);
    });
    let traced = flake
        .resolve_installable_traced(&inputs, SYSTEM, DEFAULT, Some(&fetcher))
        .unwrap();
    assert_eq!(fetcher.0.requests(), 1);
    let drv = &traced.resolved().closure.drv_path;
    assert!(drv.ends_with("-old.drv"), "{drv}");
    let accepted = flake.separate_inputs();
    assert_eq!(accepted.len(), 1);
    assert_eq!(accepted[0].input, ["mid", "parent", "lib"]);
    let key = project.key(DEFAULT, SYSTEM);
    let stored = project.cache().store(&key, &flake, &traced, b"").unwrap();
    assert_eq!(stored, Err(Skipped::SeparateInputs));

    // Nor does one afterwards, a repetition or a repeated permission change the list.
    plain(&clone);
    flake
        .resolve_installable_traced(&inputs, SYSTEM, DEFAULT, Some(&fetcher))
        .unwrap();
    flake.accept_separate_inputs();
    for flake in [&flake, &clone] {
        assert_eq!(flake.separate_inputs(), accepted);
    }

    // The permission and the list are for one lock.
    flake.set_lock_override(flake.lock().to_owned(), Vec::new());
    assert!(flake.separate_inputs().is_empty());
}
