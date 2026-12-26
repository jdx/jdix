use super::*;
use crate::nix_config::Applied;
use crate::realise::host_system;
use crate::{Error, Settings, TrustPolicy};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

const LONG: Duration = Duration::from_secs(30);

/// Take every job of `queue` on `threads` threads, running `run` for each.
fn drain<J: std::marker::Send, A: Fn(usize) -> bool + Sync>(
    queue: &Queue<J, A>,
    threads: usize,
    run: impl Fn(J) + Sync,
) {
    thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                while let Some(job) = queue.next() {
                    run(job);
                    queue.done();
                    queue.delivered();
                }
            });
        }
    });
}

#[test]
fn admitted_jobs_overlap() {
    let queue = Queue::new(VecDeque::from([0, 1]), |_| true);
    let (sends, receives): (Vec<_>, Vec<_>) = (0..2).map(|_| mpsc::channel()).unzip();
    let receives: Vec<_> = receives.into_iter().map(Mutex::new).collect();
    // Each job ends only after the other started.
    drain(&queue, 2, |job: usize| {
        sends[1 - job].send(()).unwrap();
        lock(&receives[job]).recv_timeout(LONG).unwrap();
    });
}

#[test]
fn jobs_that_do_not_fit_wait_but_one_always_runs() {
    for limit in [0, 1, 3] {
        let queue = Queue::new((0..12).collect(), |held| held < limit);
        let (running, most, ran) = (
            AtomicUsize::new(0),
            AtomicUsize::new(0),
            AtomicUsize::new(0),
        );
        drain(&queue, 6, |_| {
            most.fetch_max(running.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
            thread::sleep(Duration::from_millis(2));
            ran.fetch_add(1, Ordering::SeqCst);
            running.fetch_sub(1, Ordering::SeqCst);
        });
        assert_eq!(ran.into_inner(), 12);
        assert!(most.into_inner() <= limit.max(1), "limit {limit}");
    }
}

#[test]
fn nothing_runs_during_a_pause() {
    let queue = Queue::new((0..40).collect::<VecDeque<_>>(), |_| true);
    let running = AtomicUsize::new(0);
    let (send, receive) = mpsc::channel();
    thread::scope(|scope| {
        for _ in 0..4 {
            let (send, queue, running) = (send.clone(), &queue, &running);
            scope.spawn(move || {
                while queue.next().is_some() {
                    running.fetch_add(1, Ordering::SeqCst);
                    thread::sleep(Duration::from_millis(1));
                    running.fetch_sub(1, Ordering::SeqCst);
                    queue.done();
                    send.send(()).unwrap();
                }
            });
        }
        for _ in 0..5 {
            receive.recv_timeout(LONG).unwrap();
            queue.pause();
            for _ in 0..3 {
                assert_eq!(running.load(Ordering::SeqCst), 0);
                thread::sleep(Duration::from_millis(1));
            }
            queue.delivered();
        }
    });
    assert!(queue.next().is_none());
}

type Limited = Queue<i32, Box<dyn Fn(usize) -> bool + std::marker::Send + Sync>>;

/// A queue that holds at most `limit` results, and says when it refuses more.
fn limited(
    jobs: impl IntoIterator<Item = i32>,
    limit: usize,
) -> (Arc<Limited>, mpsc::Receiver<()>) {
    let (refuse, refused) = mpsc::channel();
    let admits = move |held| {
        let admitted = held < limit;
        if !admitted {
            refuse.send(()).unwrap();
        }
        admitted
    };
    let queue = Queue::new(jobs.into_iter().collect(), Box::new(admits) as Box<_>);
    (Arc::new(queue), refused)
}

/// Take the next job on another thread. The thread is not joined, so a job
/// that never comes fails the test instead of hanging it.
fn next_elsewhere(queue: &Arc<Limited>) -> mpsc::Receiver<Option<i32>> {
    let (send, receive) = mpsc::channel();
    let queue = queue.clone();
    thread::spawn(move || send.send(queue.next()));
    receive
}

#[test]
fn an_undelivered_result_holds_its_place() {
    let (queue, refused) = limited([0, 1, 2], 2);
    for job in 0..2 {
        assert_eq!(queue.next(), Some(job));
        queue.done();
    }
    let next = next_elsewhere(&queue);
    refused.recv_timeout(LONG).unwrap();
    assert!(next.try_recv().is_err());
    queue.delivered();
    assert_eq!(next.recv_timeout(LONG).unwrap(), Some(2));
}

#[test]
fn a_paused_queue_can_stop() {
    let (queue, _refused) = limited([0], 1);
    queue.pause();
    let next = next_elsewhere(&queue);
    queue.stop();
    assert_eq!(next.recv_timeout(LONG).unwrap(), None);
}

#[test]
fn a_stopped_queue_starts_nothing_more() {
    let (queue, refused) = limited([0, 1, 2], 1);
    assert_eq!(queue.next(), Some(0));
    let next = next_elsewhere(&queue);
    refused.recv_timeout(LONG).unwrap();
    drop(Stop(&queue));
    assert_eq!(next.recv_timeout(LONG).unwrap(), None);
}

#[test]
fn every_running_evaluation_counts_in_full() {
    const GIB: u64 = 1 << 30;
    assert!(!fits(4 * GIB - 1, 1));
    assert!(fits(4 * GIB, 1));
    assert!(!fits(4 * GIB, 2));
    assert!(!fits(u64::MAX - 1, usize::MAX));
}

/// Appends everything said and decided to one log.
#[derive(Clone, Default)]
struct Log(std::rc::Rc<RefCell<Vec<String>>>);

impl Log {
    fn add(&self, line: String) {
        self.0.borrow_mut().push(line);
    }

    fn take(&self) -> Vec<String> {
        self.0.take()
    }
}

impl Reporter for Log {
    fn warn(&self, message: &str) {
        let message = message.rsplit('/').next().unwrap().trim_end_matches('\'');
        self.add(format!("warn {message}"));
    }
}

impl TrustPolicy for Log {
    fn decide(&self, flake: &Flake, settings: &BTreeMap<String, String>) -> Result<Applied> {
        let name = flake.root.file_name().unwrap().to_string_lossy();
        if !settings.is_empty() {
            self.add(format!("decide {name}"));
        }
        let list = |name: &str| settings.get(name).map(|text| vec![text.clone()]);
        Ok(Applied {
            substituters: list("substituters"),
            ..Applied::default()
        })
    }
}

struct Setup {
    _dir: tempfile::TempDir,
    base: PathBuf,
    log: Log,
    session: Session,
}

impl Setup {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let root = base.join("root");
        crate::fs::private_dir(&root).unwrap();
        let log = Log::default();
        let session = Session::new(
            Settings {
                root,
                cache_dir: base.join("cache"),
                substituters: vec!["file:///configured".into()],
                trusted_public_keys: Vec::new(),
                offline: true,
                connect_timeout: 0,
                system: None,
                warn_dirty: true,
                proxy: None,
                home: None,
                cores: None,
                access_tokens: Vec::new(),
                auto_gc: crate::store::AutoGcPolicy::default(),
            },
            Box::new(log.clone()),
            Box::new(log.clone()),
        )
        .unwrap();
        Self {
            _dir: dir,
            base,
            log,
            session,
        }
    }

    /// A flake with packages `a` and `b`, and `bad`, which throws. In a Git
    /// tree without commits when `dirty`.
    fn flake(&self, name: &str, config: &str, dirty: bool) -> PathBuf {
        let dir = self.base.join(name);
        std::fs::create_dir(&dir).unwrap();
        let system = host_system();
        let text = format!(
            r#"{{ {config} outputs = {{ self, ... }}: {{ packages.{system} = let
                mk = name: derivation {{ inherit name; system = "{system}"; builder = "/bin/sh"; }};
            in {{ a = mk "{name}-a"; b = mk "{name}-b"; bad = throw "{name} is bad"; }}; }}; }}"#
        );
        std::fs::write(dir.join("flake.nix"), text).unwrap();
        if dirty {
            let git = |args: &[&str]| {
                let status = std::process::Command::new("git")
                    .args(args)
                    .current_dir(&dir)
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .status()
                    .unwrap();
                assert!(status.success());
            };
            git(&["init", "-q"]);
            git(&["add", "flake.nix"]);
        }
        dir
    }

    fn package(flake: &Path, attr: &str) -> Option<Package> {
        Some(Package {
            flake: crate::flakeref::parse_flake(flake.to_str().unwrap(), None).unwrap(),
            attr: attr.into(),
        })
    }

    /// Log each result, stopping at the first failure unless `keep_going`.
    fn run(&self, packages: &[Option<Package>], keep_going: bool) -> Vec<String> {
        let end = self.session.evaluate_packages(packages, |i, evaluated| {
            let cache = self.session.substituters.borrow().join(" ");
            match evaluated {
                None => self.log.add(format!("{i} nothing")),
                Some(Ok(evaluated)) => {
                    let name = crate::realise::short_name(&evaluated.resolved.closure.drv_path);
                    self.log.add(format!("{i} {name} {cache}"));
                }
                Some(Err(err)) => {
                    let text = err.to_string();
                    let bad = text.contains("is bad");
                    self.log
                        .add(format!("{i} {}", if bad { "bad" } else { "unopened" }));
                    if !keep_going {
                        return Err(err);
                    }
                }
            }
            Ok::<(), Error>(())
        });
        if end.is_err() {
            self.log.add("stopped".into());
        }
        self.log.take()
    }
}

#[test]
fn everything_comes_in_the_order_of_the_packages() {
    let setup = Setup::new();
    let one = setup.flake("one", "", true);
    let two = setup.flake("two", "", true);
    let asks = setup.flake(
        "asks",
        r#"nixConfig.substituters = "file:///asked";"#,
        false,
    );
    let packages = [
        Setup::package(&one, "a"),
        Setup::package(&two, "a"),
        Setup::package(&one, "bad"),
        None,
        Setup::package(&asks, "b"),
        Setup::package(&asks, "a"),
        Setup::package(&two, "b"),
        Setup::package(&setup.base.join("absent"), "a"),
        Setup::package(&asks, "b"),
    ];
    let expected = [
        "warn one' is dirty",
        "0 one-a.drv file:///configured",
        "warn two' is dirty",
        "1 two-a.drv file:///configured",
        "warn one' is dirty",
        "2 bad",
        "3 nothing",
        "decide asks",
        "4 asks-b.drv file:///asked",
        "decide asks",
        "5 asks-a.drv file:///asked",
        "warn two' is dirty",
        "6 two-b.drv file:///configured",
        "7 unopened",
        "decide asks",
        "8 asks-b.drv file:///asked",
    ];
    assert_eq!(setup.run(&packages, true), expected);
    // One at a time says the same.
    let alone: Vec<String> = packages
        .iter()
        .enumerate()
        .flat_map(|(i, package)| {
            let lines = setup.run(std::slice::from_ref(package), true);
            lines
                .into_iter()
                .map(move |line| match line.strip_prefix("0 ") {
                    Some(rest) => format!("{i} {rest}"),
                    None => line,
                })
        })
        .collect();
    assert_eq!(alone, expected);
}

#[test]
fn a_flake_waits_for_its_turn_when_files_are_scarce() {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
    const CHILD: &str = "JDIX_TEST_FILE_LIMIT_CHILD";
    const NAME: &str = "batch::tests::a_flake_waits_for_its_turn_when_files_are_scarce";
    // The limit is for a whole process.
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--test-threads=1"])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let setup = Setup::new();
    // The second flake changes when the first package is finished, so its
    // package says when it was opened.
    let second = |name: &str| {
        let one = setup.flake(&format!("{name}-one"), "", false);
        let two = setup.flake(name, "", false);
        let packages = [Setup::package(&one, "a"), Setup::package(&two, "a")];
        let mut found = String::new();
        setup
            .session
            .evaluate_packages(&packages, |i, evaluated| {
                let drv = evaluated.unwrap().unwrap().resolved.closure.drv_path;
                found = crate::realise::short_name(&drv).to_owned();
                if i == 0 {
                    let file = two.join("flake.nix");
                    let text = std::fs::read_to_string(&file).unwrap();
                    let text = text.replace(&format!("{name}-a"), "changed");
                    std::fs::write(&file, text).unwrap();
                }
                Ok::<(), Error>(())
            })
            .unwrap();
        found
    };
    let open = std::fs::read_dir("/dev/fd").unwrap().count();
    let limit = |files: usize| {
        let maximum = getrlimit(Resource::Nofile).maximum;
        let files = u64::try_from(files).unwrap();
        let current = Some(maximum.map_or(files, |maximum| files.min(maximum)));
        setrlimit(Resource::Nofile, Rlimit { current, maximum }).unwrap();
    };
    limit(open * 16);
    assert_eq!(second("early"), "early-a.drv");
    limit(open * 3);
    assert_eq!(second("late"), "changed.drv");
}

/// Two flakes. The second has an input that is not in the cache, and its hash.
fn with_input(setup: &Setup) -> ([Option<Package>; 3], Vec<u8>, String) {
    let one = setup.flake("one", "", false);
    let two = setup.flake("two", r#"inputs.dep.url = "github:o/r";"#, true);
    // `a` does not need the input, and `b` does.
    let file = two.join("flake.nix");
    let text = std::fs::read_to_string(&file).unwrap();
    let text = text
        .replace("{ self, ... }", "{ self, dep }")
        .replace("b = mk", "b = builtins.seq dep.outPath mk");
    std::fs::write(&file, text).unwrap();
    let files = [("flake.nix", b"{ outputs = _: { }; }".as_slice(), false)];
    let nar = jdix_store::source::nar_from_files(files).unwrap();
    let hash = jdix_store::source::nar_hash(&nar);
    let lock = serde_json::json!({"version": 7, "root": "root", "nodes": {
        "root": {"inputs": {"dep": "dep"}},
        "dep": {
            "locked": {"type": "github", "owner": "o", "repo": "r", "rev": "0".repeat(40),
                "narHash": hash, "lastModified": 1},
            "original": {"type": "github", "owner": "o", "repo": "r"}
        }
    }});
    std::fs::write(two.join("flake.lock"), lock.to_string()).unwrap();
    let mut git = std::process::Command::new("git");
    let git = git.args(["add", "flake.lock"]).current_dir(&two);
    assert!(git.status().unwrap().success());
    let packages = [
        Setup::package(&one, "a"),
        Setup::package(&two, "a"),
        Setup::package(&one, "b"),
    ];
    (packages, nar, hash)
}

#[test]
fn an_input_that_does_not_verify_early_is_not_tried_again() {
    use jdix_nix_build::SourceCache;
    let setup = Setup::new();
    let (mut packages, nar, hash) = with_input(&setup);
    let config = r#"nixConfig.substituters = "file:///asked";"#;
    packages[0] = Setup::package(&setup.flake("asks", config, false), "a");
    let mut bad = nar.clone();
    let text = bad.windows(7).position(|w| w == b"outputs").unwrap();
    bad[text] = b'O';
    setup.session.cache.store(&hash, &bad).unwrap();
    let mut errors = Vec::new();
    setup
        .session
        .evaluate_packages(&packages, |i, evaluated| {
            // A second attempt would find the right source.
            setup.session.cache.store(&hash, &nar).unwrap();
            // The failure comes with its own flake applied, not the first.
            let cache = setup.session.substituters.borrow().join(" ");
            let expected = ["file:///asked", "file:///configured"][i.min(1)];
            assert_eq!(cache, expected);
            if let Err(err) = evaluated.unwrap() {
                errors.push((i, err.to_string()));
            }
            Ok::<(), Error>(())
        })
        .unwrap();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].0, 1);
    assert!(errors[0].1.contains("is damaged"), "{errors:?}");
    assert_eq!(setup.log.take(), ["decide asks", "warn two' is dirty"]);
}

/// Remove every fetched input.
fn forget_inputs(setup: &Setup) {
    let inputs = setup.base.join("cache/inputs");
    std::fs::remove_dir_all(&inputs).unwrap();
    crate::fs::private_dir(&inputs).unwrap();
}

#[test]
fn saved_evaluations_need_no_inputs_and_keep_the_order() {
    use jdix_nix_build::SourceCache;
    let setup = Setup::new();
    let ([one, two, last], nar, hash) = with_input(&setup);
    // `b` of the second flake needs the input.
    let needs = two.clone().map(|two| Package {
        attr: "b".into(),
        ..two
    });
    let packages = [one, two, needs, last];
    let expected = [
        "0 one-a.drv file:///configured",
        "warn two' is dirty",
        "1 two-a.drv file:///configured",
        "warn two' is dirty",
        "2 two-b.drv file:///configured",
        "3 one-b.drv file:///configured",
    ];
    // Save the first two only. The next run then finds one package of the
    // second flake saved and has to evaluate the other.
    setup.session.cache.store(&hash, &nar).unwrap();
    assert_eq!(setup.run(&packages[..2], true), expected[..3]);
    assert_eq!(setup.run(&packages, true), expected);
    forget_inputs(&setup);
    assert_eq!(setup.run(&packages, true), expected);
    // Without the saved evaluations it does need the input.
    std::fs::remove_dir_all(setup.base.join("cache/evaluations")).unwrap();
    let again = setup.run(&packages, true);
    assert!(again.contains(&"2 unopened".to_owned()), "{again:?}");
}

#[test]
fn an_input_that_does_not_verify_after_a_saved_evaluation_is_not_tried_again() {
    use jdix_nix_build::SourceCache;
    let setup = Setup::new();
    let ([_, saved, _], nar, hash) = with_input(&setup);
    setup.session.cache.store(&hash, &nar).unwrap();
    assert_eq!(setup.run(std::slice::from_ref(&saved), true).len(), 2);
    forget_inputs(&setup);
    let mut bad = nar.clone();
    let text = bad.windows(7).position(|w| w == b"outputs").unwrap();
    bad[text] = b'O';
    setup.session.cache.store(&hash, &bad).unwrap();
    let needs = saved.clone().map(|package| Package {
        attr: "b".into(),
        ..package
    });
    let mut seen = Vec::new();
    setup
        .session
        .evaluate_packages(&[saved, needs], |_, evaluated| {
            // A second attempt would find the right source.
            setup.session.cache.store(&hash, &nar).unwrap();
            seen.push(evaluated.unwrap().err().map(|err| err.to_string()));
            Ok::<(), Error>(())
        })
        .unwrap();
    let [None, Some(err)] = seen.as_slice() else {
        panic!("{seen:?}");
    };
    assert!(err.contains("is damaged"), "{err}");
    let twice = ["warn two' is dirty", "warn two' is dirty"];
    assert_eq!(setup.log.take(), twice);
}

#[test]
fn a_saved_evaluation_holds_no_place_in_the_queue() {
    let setup = Setup::new();
    let one = setup.flake("one", "", false);
    let package = |attr| Setup::package(&one, attr);
    setup.run(&[package("a")], true);
    // One job, between two saved evaluations and with no other thread to run.
    for threads in [0, 4] {
        let mut seen = Vec::new();
        setup
            .session
            .evaluate_on(
                threads,
                &["a", "bad", "a", "bad", "a"].map(package),
                |i, evaluated| {
                    seen.push((i, evaluated.unwrap().is_ok()));
                    Ok::<(), Error>(())
                },
            )
            .unwrap();
        let expected = [(0, true), (1, false), (2, true), (3, false), (4, true)];
        assert_eq!(seen, expected);
    }
}

#[test]
fn only_so_many_saved_evaluations_are_held_at_once() {
    let setup = Setup::new();
    let one = setup.flake("one", "", false);
    let packages = vec![Setup::package(&one, "a"); MAX_SAVED + 2];
    setup.run(&packages[..1], true);
    // The flake changes when the first package is finished, so each package
    // says whether it was looked up before that.
    let mut names = Vec::new();
    setup
        .session
        .evaluate_packages(&packages, |i, evaluated| {
            let drv = evaluated.unwrap()?.resolved.closure.drv_path;
            names.push(crate::realise::short_name(&drv).to_owned());
            if i == 0 {
                let file = one.join("flake.nix");
                let text = std::fs::read_to_string(&file).unwrap();
                std::fs::write(&file, text.replace("one-a", "changed")).unwrap();
            }
            Ok::<(), Error>(())
        })
        .unwrap();
    let mut expected = vec!["one-a.drv"; MAX_SAVED];
    expected.extend(["changed.drv"; 2]);
    assert_eq!(names, expected);
}

#[test]
fn a_remote_flake_that_fails_early_is_not_tried_again() {
    let setup = Setup::new();
    let remote = crate::flakeref::parse_flake("github:o/r", None).unwrap();
    // Offline, and its reference could have pinned a hash.
    let opened = setup.session.open_ahead(&remote);
    assert!(matches!(opened, Ahead::Failed(refused) if refused.opened.is_none()));
    let absent = Setup::package(&setup.base.join("absent"), "a").unwrap();
    assert!(matches!(
        setup.session.open_ahead(&absent.flake),
        Ahead::Later
    ));
}

#[test]
fn without_workers_each_evaluation_runs_on_its_turn() {
    let setup = Setup::new();
    let one = setup.flake("one", "", false);
    let packages = ["a", "bad", "b"].map(|attr| Setup::package(&one, attr));
    let mut seen = Vec::new();
    setup
        .session
        .evaluate_on(0, &packages, |i, evaluated| {
            seen.push((i, evaluated.unwrap().is_ok()));
            Ok::<(), Error>(())
        })
        .unwrap();
    assert_eq!(seen, [(0, true), (1, false), (2, true)]);
}

#[test]
fn only_an_absent_input_is_tried_again() {
    use crate::realise::InputError;
    use jdix_nix_build::BuildError;
    let unavailable = |err: BuildError| InputError::from(err).unavailable;
    let fetch = |kind: std::io::ErrorKind| BuildError::Fetch {
        url: "https://example.com".into(),
        source: kind.into(),
    };
    assert!(unavailable(fetch(std::io::ErrorKind::ConnectionRefused)));
    assert!(!unavailable(fetch(std::io::ErrorKind::InvalidData)));
    assert!(!unavailable(BuildError::Invalid("hash mismatch".into())));
    assert!(!unavailable(BuildError::Unsupported("a symlink".into())));
}

#[test]
fn an_input_that_is_missing_early_is_opened_on_its_turn() {
    use jdix_nix_build::SourceCache;
    let setup = Setup::new();
    let (packages, nar, hash) = with_input(&setup);
    let [one, two, last] = packages;
    let needs = two.clone().map(|two| Package {
        attr: "b".into(),
        ..two
    });
    let packages = [one, two, needs, last];
    assert_eq!(
        setup.run(&packages, true),
        [
            "0 one-a.drv file:///configured",
            "warn two' is dirty",
            "1 two-a.drv file:///configured",
            "warn two' is dirty",
            "2 unopened",
            "3 one-b.drv file:///configured",
        ]
    );
    // Finishing the first package provides it.
    setup
        .session
        .evaluate_packages(&packages, |_, evaluated| {
            setup.session.cache.store(&hash, &nar).unwrap();
            evaluated.unwrap().map(|_| ())
        })
        .unwrap();
}

#[test]
fn nothing_after_a_failure_is_reported() {
    let setup = Setup::new();
    let one = setup.flake("one", "", true);
    let two = setup.flake("two", "", true);
    let packages = [
        Setup::package(&one, "b"),
        Setup::package(&one, "bad"),
        Setup::package(&two, "a"),
        Setup::package(&two, "bad"),
    ];
    assert_eq!(
        setup.run(&packages, false),
        [
            "warn one' is dirty",
            "0 one-b.drv file:///configured",
            "warn one' is dirty",
            "1 bad",
            "stopped",
        ]
    );
}

#[test]
fn one_source_is_fetched_by_one_evaluation_at_a_time() {
    struct Counting(AtomicUsize);
    impl LockedFetcher for Counting {
        fn fetch(&self, _: &LockedFetch) -> std::result::Result<FetchedArchive<'_>, String> {
            assert_eq!(self.0.fetch_add(1, Ordering::SeqCst), 0);
            thread::sleep(Duration::from_millis(5));
            self.0.fetch_sub(1, Ordering::SeqCst);
            Err("offline".into())
        }
    }
    let fetches = Counting(AtomicUsize::new(0));
    let downloads = Downloads::default();
    let request = LockedFetch::Tarball {
        url: "https://example.invalid/x.tar.gz".into(),
        nar_hash: "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into(),
    };
    thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                let shared = Shared {
                    fetches: &fetches,
                    downloads: &downloads,
                };
                assert!(shared.fetch(&request).is_err());
            });
        }
    });
}

/// A [Log] whose user gets to see them.
struct Shown(Log);

impl Reporter for Shown {
    fn shows_replaced_inputs(&self) -> bool {
        true
    }
    fn replaced_input(&self, message: &str) {
        let (_, sources) = message.split_once(" is locked to ").unwrap();
        self.0.add(format!("replaced {sources}"));
    }
}

/// A reporter has to say that the user sees such an input. Else the flake is refused.
#[test]
fn a_replaced_input_needs_a_reporter_that_shows_it() {
    use jdix_nix_build::SourceCache;
    let mut setup = Setup::new();
    let (packages, nar, hash) = with_input(&setup);
    setup.session.cache.store(&hash, &nar).unwrap();
    let file = setup.base.join("two/flake.lock");
    let rev = "1".repeat(40);
    let text = std::fs::read_to_string(&file).unwrap();
    let mut lock: serde_json::Value = serde_json::from_str(&text).unwrap();
    lock["nodes"]["dep"]["locked"]["owner"] = "other".into();
    lock["nodes"]["dep"]["locked"]["rev"] = rev.as_str().into();
    std::fs::write(&file, lock.to_string()).unwrap();
    let line = format!("'github:other/r/{rev}', but declared as 'github:o/r'");
    let run = |setup: &Setup| {
        let mut errors = Vec::new();
        let result = setup.session.evaluate_packages(&packages, |i, evaluated| {
            setup.log.add(i.to_string());
            if let Err(err) = evaluated.unwrap() {
                errors.push((i, err.to_string()));
            }
            Ok::<(), Error>(())
        });
        result.unwrap();
        (setup.log.take(), errors)
    };
    let (log, errors) = run(&setup);
    assert_eq!(log, ["0", "warn two' is dirty", "1", "2"]);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        errors[0].0 == 1 && errors[0].1.contains(&line),
        "{errors:?}"
    );

    setup.session.report = Box::new(Shown(setup.log.clone()));
    let (log, errors) = run(&setup);
    assert!(errors.is_empty(), "{errors:?}");
    // On its turn, although the flake was opened earlier.
    assert_eq!(log, ["0", &format!("replaced {line}"), "1", "2"]);
}

/// A program that uses the crate has to allow builds during evaluation.
#[test]
fn evaluation_reads_no_output_by_default() {
    let setup = Setup::new();
    let dir = setup.flake("one", "", false);
    let path = dir.join("flake.nix");
    let text = std::fs::read_to_string(&path).unwrap();
    let text = text.replace(r#"a = mk "one-a";"#, r#"a = mk (import (mk "made"));"#);
    std::fs::write(&path, text).unwrap();
    assert!(!setup.session.import_from_derivation);
    for packages in [
        &[Setup::package(&dir, "a")][..],
        &[Setup::package(&dir, "a"), Setup::package(&dir, "a")],
    ] {
        let mut errors = Vec::new();
        let end = setup.session.evaluate_packages(packages, |_, evaluated| {
            errors.extend(evaluated.unwrap().err());
            Ok::<(), Error>(())
        });
        end.unwrap();
        assert_eq!(errors.len(), packages.len());
        for err in errors {
            let text = err.to_string();
            assert!(
                text.contains("'allow-import-from-derivation' is disabled"),
                "{text}"
            );
        }
    }
    assert!(!setup.base.join("root/local").exists());
}
