use super::{Mode, Server, URL, expected_nar, fixture, pack, sri};
use crate::{
    BuildError, Installable, LocalFlake, Request, ShallowGitCache, ShallowGitPolicy,
    ShallowGitResolution,
};
use jdix_nix_eval::locked_inputs::{FetchPin, Location};
use std::cell::{Cell, RefCell};
use std::io::{self, Read};

const REPO: &str = "https://codeberg.org/example/grammar";

#[derive(Default)]
struct Cache {
    opens: Cell<usize>,
    bytes: RefCell<Option<Vec<u8>>>,
}

impl ShallowGitCache for Cache {
    fn open(&self, _: &FetchPin) -> io::Result<Option<Box<dyn Read + '_>>> {
        self.opens.set(self.opens.get() + 1);
        Ok(self
            .bytes
            .borrow()
            .clone()
            .map(|b| Box::new(io::Cursor::new(b)) as _))
    }
    fn store(&self, _: &FetchPin, bytes: &[u8]) -> io::Result<()> {
        assert!(self.bytes.replace(Some(bytes.to_vec())).is_none());
        Ok(())
    }
}

fn grant(url: &str) -> FetchPin {
    let f = fixture();
    FetchPin {
        location: Location::Git {
            url: url.into(),
            rev: hex::encode(f.rev),
            shallow: true,
            submodules: false,
            last_modified: Some(f.time),
            rev_count: None,
        },
        nar_hash: sri(&expected_nar()),
    }
}

fn project(extra: &str) -> LocalFlake {
    let dir = tempfile::tempdir().unwrap();
    let flake = r#"{
        outputs = { self }: let
          get = url: builtins.fetchTree {
            type = "git"; inherit url; ref = "HEAD"; shallow = true;
            rev = "REV"; EXTRA
          };
          tree = get "REPO";
        in { packages.x86_64-linux = {
          unused = get "https://gitlab.com/unused/repo";
          default = derivation {
            name = "parser"; system = "x86_64-linux"; builder = "/never";
            inherit tree;
            modified = tree.lastModifiedDate;
            again = (get "REPO").outPath;
          };
        }; };
    }"#
    .replace("REPO", REPO)
    .replace("REV", &hex::encode(fixture().rev))
    .replace("EXTRA", extra);
    std::fs::write(dir.path().join("flake.nix"), flake).unwrap();
    LocalFlake::snapshot(dir.path(), |_| true).unwrap()
}

fn run(
    root: &LocalFlake,
    hash: &str,
    pins: &[FetchPin],
    cache: &Cache,
    server: Option<&Server>,
) -> Result<ShallowGitResolution, BuildError> {
    let inputs = root.fetch::<io::Empty>(|_| panic!("lock download"))?;
    inputs.resolve_with_shallow_git(
        &root.source()?,
        "x86_64-linux",
        Installable::Package("default"),
        ShallowGitPolicy {
            root_nar_hash: hash,
            grants: pins,
            cache,
        },
        |r| {
            let suffix = r.url.strip_prefix(REPO).unwrap();
            server.expect("unexpected network").respond(&Request {
                url: &format!("{URL}{suffix}"),
                ..*r
            })
        },
    )
}

#[test]
fn fetch_only_demanded_pins_once_then_replay_the_checked_pack_offline() {
    let pin = grant(REPO);
    let root = project(&format!(r#"narHash = "{}";"#, pin.nar_hash));
    let pins = [grant("https://gitlab.com/unused/repo"), pin.clone()];
    let cache = Cache::default();
    let server = Server::new(fixture().repo);
    let first = run(&root, root.nar_hash(), &pins, &cache, Some(&server)).unwrap();
    assert_eq!(first.pins().collect::<Vec<_>>(), [&pin]);
    assert_eq!(cache.opens.get(), 1);
    assert_eq!(server.log.borrow().len(), 2);
    assert!(server.log.borrow()[1].contains("deepen 1,want "));
    let second = run(&root, root.nar_hash(), &pins, &cache, None).unwrap();
    assert_eq!(
        second.resolved.closure.drv_path,
        first.resolved.closure.drv_path
    );
    let trees = second.sources().unwrap();
    let sources = trees.plan_sources(&root, &second.resolved.closure).unwrap();
    assert!(sources.values().any(|nar| *nar == expected_nar()));
    assert_eq!(cache.opens.get(), 2);
}

#[test]
fn reject_before_cache_or_transport() {
    let cache = Cache::default();
    let root = project("");
    let pins = [grant(REPO)];
    assert!(run(&root, &sri(b"other root"), &pins, &cache, None).is_err());
    let mut malformed = grant(REPO);
    malformed.nar_hash = "not a hash".into();
    let mut stale = grant(REPO);
    if let Location::Git { rev, .. } = &mut stale.location {
        *rev = "1".repeat(40);
    }
    for wrong in [
        vec![stale],
        vec![],
        vec![grant("https://codeberg.org/example/other")],
        vec![grant("https://example.org/example/grammar")],
        vec![grant("https://token@codeberg.org/example/grammar")],
        vec![malformed],
        vec![grant(REPO); 2],
        vec![grant(REPO); 33],
    ] {
        assert!(run(&root, root.nar_hash(), &wrong, &cache, None).is_err());
    }
    for extra in [
        "submodules = true;".into(),
        format!(r#"narHash = "{}";"#, sri(b"other")),
    ] {
        let root = project(&extra);
        assert!(run(&root, root.nar_hash(), &pins, &cache, None).is_err());
    }
    let mut wrong_lock = root
        .fetch::<io::Empty>(|_| panic!("lock download"))
        .unwrap();
    wrong_lock.lock =
        r#"{"version":7,"root":"root","nodes":{"root":{"inputs":{"src":"missing"}}}}"#.into();
    let result = wrong_lock.resolve_with_shallow_git(
        &root.source().unwrap(),
        "x86_64-linux",
        Installable::Package("default"),
        ShallowGitPolicy {
            root_nar_hash: root.nar_hash(),
            grants: &pins,
            cache: &cache,
        },
        |_| -> io::Result<io::Empty> { panic!("transport") },
    );
    assert!(result.is_err());
    assert_eq!(cache.opens.get(), 0);
}

#[test]
fn cached_objects_must_prove_the_entire_pin_or_fail_without_refetching() {
    let f = fixture();
    let cache = Cache::default();
    let root = project("");
    let bytes = pack(&f.repo, &f.repo.snapshot(f.rev), true);
    cache.bytes.replace(Some(bytes));
    let reject = |pin| {
        let err = run(&root, root.nar_hash(), &[pin], &cache, None)
            .err()
            .unwrap();
        err.to_string()
    };
    let mut pin = grant(REPO);
    if let Location::Git { last_modified, .. } = &mut pin.location {
        *last_modified = Some(f.time + 1);
    }
    assert!(reject(pin).contains("lastModified mismatch"));
    assert!(
        reject(FetchPin {
            nar_hash: sri(b"other"),
            ..grant(REPO)
        })
        .contains("locked to")
    );
    cache.bytes.borrow_mut().as_mut().unwrap()[10] ^= 1;
    assert!(reject(grant(REPO)).contains("checksum"));
    cache.bytes.replace(Some(pack(&f.repo, &[], false)));
    assert!(reject(grant(REPO)).contains("locked rev"));
    cache.bytes.replace(Some(expected_nar()));
    assert!(reject(grant(REPO)).contains("checksum"));
}

#[test]
fn failed_downloads_never_publish_or_fall_back_to_history() {
    let root = project("");
    let cache = Cache::default();
    for mode in [Mode::Plain, Mode::CorruptPack, Mode::OmitRev] {
        let mut server = Server::new(fixture().repo);
        server.mode = mode;
        assert!(
            run(
                &root,
                root.nar_hash(),
                &[grant(REPO)],
                &cache,
                Some(&server)
            )
            .is_err()
        );
        assert!(cache.bytes.borrow().is_none());
        assert_eq!(
            server.log.borrow().len(),
            if matches!(mode, Mode::Plain) { 1 } else { 2 }
        );
    }
}
mod imports;
