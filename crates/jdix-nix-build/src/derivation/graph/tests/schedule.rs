//! Several builds at once, with simulated builders: each writes its output
//! and the real audit runs. A builder that must overlap another waits for
//! it, so a walk that ran them one after the other would fail, not pass
//! slowly.
use super::*;
use crate::LocalBuild;
use jdix_core::progress::{self, Event, Outcome, Recorder, Sink, Task, outcomes};
use jdix_store::derivation::FixedHash;
use jdix_store::identity::FixedOutput;
use std::cell::RefCell;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const TOOL_DRV: &str = "ffffffffffffffffffffffffffffffff-tool.drv";
const PATIENCE: Duration = Duration::from_secs(20);

fn hash(kind: char, name: &str) -> String {
    // A name is one digit or letter of Nix's alphabet.
    format!("{kind}{}", name.repeat(31))
}

fn drv(name: &str) -> String {
    format!("{}-{name}.drv", hash('d', name))
}

fn out(name: &str) -> String {
    format!("{}-{name}", hash('p', name))
}

/// A derivation that uses the outputs of `needs`.
fn node(name: &str, needs: &[&str]) -> Value {
    let system = format!("{}-linux", std::env::consts::ARCH);
    let builder = format!("{TOOL}/bin/sh");
    let edge = json!({ "outputs": ["out"], "dynamicOutputs": {} });
    let mut drvs = serde_json::Map::from_iter([(TOOL_DRV.to_owned(), edge.clone())]);
    for need in needs {
        drvs.insert(drv(need), edge.clone());
    }
    json!({
        "version": 4,
        "name": name,
        "system": system,
        "builder": builder,
        "args": [],
        "env": {
            "builder": builder,
            "name": name,
            "system": system,
            "out": format!("{STORE}{}", out(name)),
        },
        "inputs": { "srcs": [], "drvs": drvs },
        "outputs": { "out": { "path": out(name) } },
    })
}

fn document(nodes: &[(&str, &[&str])]) -> Value {
    let derivations: serde_json::Map<_, _> = nodes
        .iter()
        .map(|(name, needs)| (drv(name), node(name, needs)))
        .collect();
    json!({ "version": 4, "derivations": derivations })
}

/// `0` to `3` are independent, and `r` uses them all.
const WIDE: &[(&str, &[&str])] = &[
    ("0", &[]),
    ("1", &[]),
    ("2", &[]),
    ("3", &[]),
    ("r", &["0", "1", "2", "3"]),
];

struct Fixture {
    _tmp: tempfile::TempDir,
    graph: BuildGraph,
}

fn fixture(nodes: &[(&str, &[&str])]) -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let (builds, inputs) = super::fixture(&tmp.path().canonicalize().unwrap(), b"not executed");
    let json = serde_json::to_vec(&document(nodes)).unwrap();
    let root = drv(nodes.last().unwrap().0);
    let graph = BuildGraph::from_json(&json, &root, &builds, &inputs).unwrap();
    Fixture { _tmp: tmp, graph }
}

fn limits(jobs: usize) -> Limits {
    Limits {
        jobs,
        cores: 1,
        stack: 8 << 20,
    }
}

/// Limits whose threads the host refuses to start: no address space has
/// room for their stack.
fn refused(jobs: usize) -> Limits {
    Limits {
        stack: 1 << 60,
        ..limits(jobs)
    }
}

fn name(plan: &StorePlan) -> String {
    plan.env["name"].clone()
}

/// Write an output that refers to every output the build uses, then audit.
fn write(plan: StorePlan) -> Result<Built, BuildError> {
    fs::create_dir(&plan.directory)?;
    let path = plan.output_paths()["out"].clone();
    let uses: Vec<_> = plan.closure.keys().map(|n| format!("{STORE}{n}")).collect();
    fs::write(&path, uses.join("\n"))?;
    crate::output::canonicalize(&path)?;
    plan.audit()
}

/// What simulated builders are doing, for others to wait on.
#[derive(Default)]
struct Log {
    events: Mutex<Vec<String>>,
    changed: Condvar,
}

impl Log {
    fn add(&self, event: String) {
        self.events.lock().unwrap().push(event);
        self.changed.notify_all();
    }

    /// Wait until `ready` holds for what happened so far.
    fn wait(&self, ready: impl Fn(&[String]) -> bool) {
        let started = Instant::now();
        let mut events = self.events.lock().unwrap();
        while !ready(&events) {
            assert!(started.elapsed() < PATIENCE, "stuck after {events:?}");
            events = self.changed.wait_timeout(events, PATIENCE).unwrap().0;
        }
    }

    fn has(events: &[String], event: &str) -> bool {
        events.iter().any(|e| e == event)
    }

    fn at(&self, event: &str) -> usize {
        let events = self.events.lock().unwrap();
        events
            .iter()
            .position(|e| e == event)
            .unwrap_or_else(|| panic!("no {event} in {events:?}"))
    }

    fn all(&self) -> Vec<String> {
        self.events.lock().unwrap().clone()
    }
}

/// Runs a function when the graph reports a failed build, which it does
/// once nothing more can start.
struct OnFailure<F>(F);

impl<F: Fn() + Send + Sync> Sink for OnFailure<F> {
    fn event(&self, event: &Event) {
        if matches!(event, Event::Log { line, .. } if line.ends_with("failed to build")) {
            (self.0)();
        }
    }
}

#[test]
fn independent_builds_overlap_up_to_the_limit() {
    for jobs in [2, 4, 9] {
        let f = fixture(WIDE);
        let log = Log::default();
        let running = Mutex::new((0, 0));
        // Each leaf waits until as many leaves started as may run at once.
        let together = jobs.min(4);
        let nodes = f
            .graph
            .run_concurrently(
                BUILDING,
                &mut BuildCache::default(),
                None,
                limits(jobs),
                |plan| {
                    {
                        let mut running = running.lock().unwrap();
                        running.0 += 1;
                        running.1 = running.1.max(running.0);
                    }
                    let name = name(&plan);
                    if name != "r" {
                        log.add(format!("start {name}"));
                        log.wait(|events| events.len() >= together);
                    }
                    let built = write(plan);
                    running.lock().unwrap().0 -= 1;
                    built
                },
            )
            .unwrap();
        assert_eq!(running.into_inner().unwrap(), (0, together), "{jobs} jobs");
        // Results are in graph order, whichever build finished first.
        let paths: Vec<_> = nodes
            .iter()
            .map(|(outputs, _)| outputs["out"].object.store_path.clone())
            .collect();
        let expected: Vec<_> = WIDE
            .iter()
            .map(|(name, _)| format!("{STORE}{}", out(name)))
            .collect();
        assert_eq!(paths, expected);
        assert_eq!(nodes[4].0["out"].runtime_closure.len(), 6);
    }
}

#[test]
fn a_build_waits_for_its_own_inputs_and_sees_no_others() {
    // `1` needs `0`, `2` is unrelated to both, and `r` needs `1` and `2`.
    let f = fixture(&[("0", &[]), ("1", &["0"]), ("2", &[]), ("r", &["1", "2"])]);
    let log = Log::default();
    f.graph
        .run_concurrently(
            BUILDING,
            &mut BuildCache::default(),
            None,
            limits(4),
            |plan| {
                let name = name(&plan);
                let mounted: BTreeSet<_> = plan.closure.keys().cloned().collect();
                let expected: &[&str] = match name.as_str() {
                    "0" | "2" => &[],
                    "1" => &["0"],
                    _ => &["0", "1", "2"],
                };
                let mut expected: BTreeSet<_> = expected.iter().map(|n| out(n)).collect();
                expected.insert(TOOL[STORE.len()..].to_owned());
                assert_eq!(mounted, expected, "{name}");
                log.add(format!("start {name}"));
                // `2` spans the whole of `0` and `1`, which must not wait for it,
                // and by the time `1` starts, `2` is no input it could see.
                if name == "2" {
                    log.wait(|events| Log::has(events, "end 1"));
                }
                let built = write(plan);
                log.add(format!("end {name}"));
                built
            },
        )
        .unwrap();
    assert!(log.at("end 0") < log.at("start 1"));
    assert!(log.at("end 1") < log.at("start r"));
    assert!(log.at("end 2") < log.at("start r"));
}

#[test]
fn a_failure_starts_nothing_more_and_keeps_what_finished() {
    let f = fixture(WIDE);
    let log = Arc::new(Log::default());
    let mut cache = BuildCache::default();
    let reports = log.clone();
    let sink = Arc::new(OnFailure(move || reports.add("report 0".into())));
    let error = progress::scoped(sink, || {
        f.graph
            .run_concurrently(BUILDING, &mut cache, None, limits(2), |plan| {
                let name = name(&plan);
                log.add(format!("start {name}"));
                match name.as_str() {
                    "0" => {
                        log.wait(|events| Log::has(events, "start 1"));
                        Err(Invalid("first".into()))
                    }
                    // Still running when the graph learns that `0` failed.
                    "1" => {
                        log.wait(|events| Log::has(events, "report 0"));
                        let built = write(plan);
                        log.add("end 1".into());
                        built
                    }
                    name => panic!("{name} started after a failure"),
                }
            })
    })
    .unwrap_err();
    assert!(matches!(error, Invalid(reason) if reason == "first"));
    let mut events = log.all();
    events.sort();
    assert_eq!(events, ["end 1", "report 0", "start 0", "start 1"]);

    // A retry reuses the build that was allowed to finish.
    let again = Log::default();
    f.graph
        .run_concurrently(BUILDING, &mut cache, None, limits(2), |plan| {
            again.add(name(&plan));
            write(plan)
        })
        .unwrap();
    let mut rebuilt = again.all();
    rebuilt.sort();
    assert_eq!(rebuilt, ["0", "2", "3", "r"]);
}

/// Reporting a failure can take time. A thread whose build ends meanwhile
/// must find the graph stopped already.
#[test]
fn nothing_starts_while_a_failure_is_reported() {
    /// Logs the end of the thread that holds it.
    struct Leave(Arc<Log>);
    impl Drop for Leave {
        fn drop(&mut self) {
            self.0.add("leave 1".into());
        }
    }
    thread_local! {
        static LEAVE: RefCell<Option<Leave>> = const { RefCell::new(None) };
    }
    let f = fixture(WIDE);
    let log = Arc::new(Log::default());
    let reports = log.clone();
    let slow = OnFailure(move || {
        reports.add("report 0".into());
        // The thread that ran `1` looks for more, and ends if it finds none.
        reports.wait(|events| Log::has(events, "leave 1") || Log::has(events, "start 2"));
    });
    let error = progress::scoped(Arc::new(slow), || {
        f.graph.run_concurrently(
            BUILDING,
            &mut BuildCache::default(),
            None,
            limits(2),
            |plan| {
                let name = name(&plan);
                log.add(format!("start {name}"));
                if name == "0" {
                    log.wait(|events| Log::has(events, "start 1"));
                    return Err(Invalid("first".into()));
                }
                if name == "1" {
                    LEAVE.set(Some(Leave(log.clone())));
                    log.wait(|events| Log::has(events, "report 0"));
                }
                let built = write(plan);
                log.add(format!("end {name}"));
                built
            },
        )
    })
    .unwrap_err();
    assert!(matches!(error, Invalid(reason) if reason == "first"));
    let mut events = log.all();
    events.sort();
    assert_eq!(
        events,
        ["end 1", "leave 1", "report 0", "start 0", "start 1"]
    );
}

#[test]
fn the_first_failure_in_graph_order_is_reported() {
    let f = fixture(WIDE);
    let log = Arc::new(Log::default());
    let reports = log.clone();
    let sink = Arc::new(OnFailure(move || reports.add("report".into())));
    let error = progress::scoped(sink, || {
        f.graph.run_concurrently(
            BUILDING,
            &mut BuildCache::default(),
            None,
            limits(2),
            |plan| {
                let name = name(&plan);
                log.add(format!("start {name}"));
                if name == "0" {
                    // The graph has the failure of `1` before that of `0`.
                    log.wait(|events| Log::has(events, "report"));
                } else {
                    log.wait(|events| Log::has(events, "start 0"));
                }
                Err(Invalid(name))
            },
        )
    })
    .unwrap_err();
    assert!(matches!(error, Invalid(name) if name == "0"));
}

/// The graph has the missing one first, so its failure is the one that is returned.
#[test]
fn a_wrong_output_is_noted_behind_a_missing_one() {
    let failed = |of_0: fn() -> BuildError, of_1: fn() -> BuildError| {
        let f = fixture(WIDE);
        let log = Log::default();
        jdix_core::checks::watch(|| {
            let run = |plan: StorePlan| {
                let name = name(&plan);
                log.add(format!("start {name}"));
                // Both have started before one fails.
                log.wait(|events| ["start 0", "start 1"].iter().all(|e| Log::has(events, e)));
                Err(if name == "0" { of_0() } else { of_1() })
            };
            let cache = &mut BuildCache::default();
            (f.graph
                .run_concurrently(BUILDING, cache, None, limits(2), run))
            .unwrap_err()
        })
    };
    let missing = || BuildError::fetch("url", std::io::ErrorKind::NotFound.into());
    let wrong = || BuildError::Fixed {
        drv: "1".into(),
        reason: "hash mismatch".into(),
    };
    let (error, noted) = failed(missing, wrong);
    assert!(matches!(error, BuildError::Fetch { .. }), "{error}");
    assert!(noted.unwrap().contains("hash mismatch"));
    let received = || BuildError::Io(std::io::ErrorKind::InvalidData.into());
    assert!(failed(missing, received).1.is_some());
    let full = || BuildError::Io(std::io::ErrorKind::StorageFull.into());
    use std::io::ErrorKind::UnexpectedEof;
    let short = || BuildError::fetch("url", UnexpectedEof.into());
    assert!(failed(missing, short).1.is_some());
    let closed = || {
        BuildError::fetch(
            "url",
            jdix_core::unavailable::error(UnexpectedEof, "closed"),
        )
    };
    for harmless in [missing, full, closed, || Unsupported("new".into())] {
        assert_eq!(failed(missing, harmless).1, None);
    }
}

#[test]
fn a_wrong_pinned_hash_stops_the_graph() {
    let mut f = fixture(WIDE);
    let wrong = nix32(&Sha256::digest(b"another").into());
    f.graph.pinned_outputs = BTreeMap::from([(format!("{STORE}{}", out("0")), wrong)]);
    let log = Log::default();
    let error = f
        .graph
        .run_concurrently(
            BUILDING,
            &mut BuildCache::default(),
            None,
            limits(4),
            |plan| {
                log.add(name(&plan));
                write(plan)
            },
        )
        .unwrap_err();
    assert!(
        matches!(&error, Invalid(e) if e.contains("from evaluation")),
        "{error}"
    );
    assert!(!Log::has(&log.all(), "r"));
}

#[test]
#[should_panic(expected = "builder panicked")]
fn a_panic_ends_the_walk_with_its_own_message() {
    let f = fixture(WIDE);
    let _ = f.graph.run_concurrently(
        BUILDING,
        &mut BuildCache::default(),
        None,
        limits(3),
        |plan| {
            if name(&plan) == "1" {
                panic!("builder panicked");
            }
            write(plan)
        },
    );
}

/// Everything a receipt keeps, without the private build directory.
fn summary(
    nodes: &[(StoreOutputs, Option<FixedSource>)],
) -> Vec<(String, String, String, Vec<String>)> {
    nodes
        .iter()
        .flat_map(|(outputs, _)| outputs.values())
        .map(|output| {
            let closure = output.runtime_closure.iter();
            (
                output.object.store_path.clone(),
                output.object.nar_hash.clone(),
                output.recipe_id.clone(),
                closure.map(|o| o.store_path.clone()).collect(),
            )
        })
        .collect()
}

#[test]
fn receipts_match_a_serial_run() {
    let shape: &[(&str, &[&str])] = &[
        ("0", &[]),
        ("1", &[]),
        ("2", &["0"]),
        ("3", &["1"]),
        ("4", &["0", "3"]),
        ("5", &[]),
        ("r", &["2", "4", "5"]),
    ];
    let serial = fixture(shape);
    let mut cache = BuildCache::recording();
    let nodes = serial
        .graph
        .run_each("test", &mut cache, None, true, write)
        .unwrap();
    let expected: (_, Vec<LocalBuild>) = (summary(&nodes), cache.recording.take().unwrap());
    assert_eq!(expected.1.len(), shape.len());

    for jobs in [2, 3, 8] {
        let f = fixture(shape);
        let mut cache = BuildCache::recording();
        // Later nodes finish first where they can. Neither that nor the
        // cores a builder gets shows in a receipt.
        let limits = Limits {
            cores: 7,
            ..limits(jobs)
        };
        let slowly = |plan: StorePlan| {
            assert_eq!(plan.env["NIX_BUILD_CORES"], "7");
            let at = shape.iter().position(|(n, _)| *n == name(&plan)).unwrap();
            std::thread::sleep(Duration::from_millis(10 * (shape.len() - at) as u64));
            write(plan)
        };
        let nodes = f
            .graph
            .run_concurrently(BUILDING, &mut cache, None, limits, slowly)
            .unwrap();
        let records = cache.recording.replace(Vec::new()).unwrap();
        assert_eq!((summary(&nodes), records.clone()), expected, "{jobs} jobs");

        // Its receipt replays, and a second recorded run that reuses every
        // build records the same again.
        let (replayed, effective) = f.graph.replay_each(&records, &[]).unwrap();
        assert_eq!(replayed.len(), shape.len());
        assert_eq!(effective, records);
        f.graph
            .run_concurrently(BUILDING, &mut cache, None, limits, |_| panic!("cache miss"))
            .unwrap();
        assert_eq!(cache.recording.take().unwrap(), records);
    }
}

/// The outputs and receipt of a graph whose builders [write].
fn recorded(f: &Fixture) -> (Vec<PathBuf>, Vec<LocalBuild>) {
    let mut cache = BuildCache::recording();
    let nodes = f
        .graph
        .run_each("test", &mut cache, None, true, write)
        .unwrap();
    let paths = nodes
        .iter()
        .map(|(outputs, _)| outputs["out"].object.path.clone())
        .collect();
    (paths, cache.recording.take().unwrap())
}

#[test]
fn a_replay_audits_independent_outputs_at_the_same_time() {
    let f = fixture(WIDE);
    let (_, records) = recorded(&f);
    let log = Log::default();
    let (nodes, effective) = f
        .graph
        .replay_with(&records, &[], limits(4), |plan| {
            let name = name(plan);
            if name == "r" {
                // Its inputs were audited before it was planned.
                assert_eq!(log.all().len(), 4);
            } else {
                log.add(name);
                log.wait(|events| events.len() == 4);
            }
            plan.audit()
        })
        .unwrap();
    assert_eq!(nodes.len(), WIDE.len());
    assert_eq!(effective, records);
}

#[test]
fn a_replay_refuses_a_changed_output_at_any_place_in_the_graph() {
    for jobs in [1, 4] {
        for at in 0..WIDE.len() {
            let f = fixture(WIDE);
            let (paths, records) = recorded(&f);
            let replay = || {
                f.graph
                    .replay_with(&records, &[], limits(jobs), StorePlan::audit)
            };
            replay().unwrap();
            let path = &paths[at];
            fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
            let mut text = fs::read(path).unwrap();
            text.push(b'\n');
            fs::write(path, text).unwrap();
            crate::output::canonicalize(path).unwrap();
            let error = replay().unwrap_err();
            assert!(
                matches!(&error, BuildError::Output(changed) if changed == path),
                "{jobs} jobs, node {at}: {error}"
            );
        }
    }
}

#[test]
fn only_checks_that_ran_one_at_a_time_reject_a_receipt() {
    let f = fixture(WIDE);
    let (_, records) = recorded(&f);
    let caller = std::thread::current().id();
    let alone = || std::thread::current().id() == caller;
    let replay = |audit: &(dyn Fn(&StorePlan) -> Result<Built, BuildError> + Sync)| {
        f.graph.replay_with(&records, &[], limits(4), audit)
    };
    // What running out of files looks like depends on where it happens.
    let failures: [fn(&StorePlan) -> BuildError; 3] = [
        |_| BuildError::Io(rustix::io::Errno::MFILE.into()),
        |_| Invalid("path is not canonical".into()),
        |plan| BuildError::Output(plan.directory.clone()),
    ];
    for failure in failures {
        let (nodes, effective) = replay(&|plan| {
            if alone() {
                plan.audit()
            } else {
                Err(failure(plan))
            }
        })
        .unwrap();
        assert_eq!(nodes.len(), WIDE.len());
        assert_eq!(effective, records);
    }

    let error = replay(&|_| Err(Invalid(format!("alone: {}", alone())))).unwrap_err();
    assert!(
        matches!(&error, Invalid(e) if e == "alone: true"),
        "{error}"
    );
}

/// The user can delete one build, and another one can be damaged at the same time.
#[test]
fn a_replay_tells_a_build_that_is_gone_from_a_damaged_one() {
    let replay = |jobs: usize, damage: &dyn Fn(&[PathBuf])| {
        let f = fixture(WIDE);
        let (paths, records) = recorded(&f);
        damage(&paths);
        jdix_core::checks::watch_all(|| {
            f.graph
                .replay_with(&records, &[], limits(jobs), StorePlan::audit)
        })
    };
    let delete = |path: &PathBuf| fs::remove_dir_all(path.parent().unwrap()).unwrap();
    let empty = |path: &PathBuf| fs::remove_file(path).unwrap();
    let is_missing = |error: &std::io::Error| error.kind() == std::io::ErrorKind::NotFound;

    for jobs in [1, 2, 4] {
        for at in 0..WIDE.len() {
            let (result, reports) = replay(jobs, &|paths| delete(&paths[at]));
            assert!(matches!(result, Err(BuildError::Io(error)) if is_missing(&error)));
            assert!(reports.first_failed().is_none(), "{reports:?}");
            let gone = reports.iter().next().unwrap();
            let text = std::io::Error::from_raw_os_error(2).to_string();
            assert!(gone.is_missing() && gone.text().ends_with(&format!(": {text}")));

            // A directory without its output is not what jdix left there.
            let (_, reports) = replay(jobs, &|paths| empty(&paths[at]));
            assert!(reports.first_failed().is_some());
        }
        // The one that is gone starts first, so it can't stop the other.
        for at in 1..4 {
            let (result, reports) = replay(jobs, &|paths| {
                delete(&paths[0]);
                empty(&paths[at]);
            });
            assert!(matches!(result, Err(BuildError::Io(error)) if is_missing(&error)));
            assert!(reports.iter().any(|report| report.is_missing()));
            assert!(reports.first_failed().is_some(), "{jobs} jobs, {at}");
        }
        // Several can be gone. What needs them can't be checked.
        let (result, reports) = replay(jobs, &|paths| paths[1..].iter().for_each(delete));
        assert!(result.is_err());
        let gone: BTreeSet<_> = reports.iter().map(|report| report.text()).collect();
        assert_eq!(gone.len(), 3);
    }
}

/// Nothing is read twice if builds are only gone.
#[test]
fn builds_that_are_gone_need_no_second_round() {
    for (jobs, damaged) in [(1, false), (4, false), (4, true)] {
        let f = fixture(WIDE);
        let (paths, records) = recorded(&f);
        fs::remove_dir_all(paths[0].parent().unwrap()).unwrap();
        if damaged {
            fs::remove_file(&paths[3]).unwrap();
        }
        let log = Log::default();
        let result = f.graph.replay_with(&records, &[], limits(jobs), |plan| {
            log.add(name(plan));
            plan.audit()
        });
        assert!(matches!(result, Err(BuildError::Io(_))));
        let mut read = log.all();
        read.sort();
        match damaged {
            false => assert_eq!(read, ["1", "2", "3"], "{jobs} jobs"),
            true => assert!(read.iter().filter(|name| *name == "3").count() == 2),
        }
    }
}

/// The first round stopped for a reason of the host before it got to the damaged one.
#[test]
fn the_checks_one_at_a_time_go_on_after_a_build_that_is_gone() {
    let f = fixture(WIDE);
    let (paths, records) = recorded(&f);
    fs::remove_dir_all(paths[0].parent().unwrap()).unwrap();
    let caller = std::thread::current().id();
    let (result, reports) = jdix_core::checks::watch_all(|| {
        f.graph.replay_with(&records, &[], limits(4), |plan| {
            Err(match std::thread::current().id() == caller {
                true => BuildError::Output(plan.directory.clone()),
                false => Unsupported("busy".into()),
            })
        })
    });
    assert!(matches!(result, Err(BuildError::Io(_))));
    assert!(reports.first_failed().is_some(), "{reports:?}");
}

/// A file that isn't there is no harmless report while the directory of the build is.
#[test]
fn a_build_with_a_missing_file_is_not_gone() {
    for jobs in [1, 4] {
        let f = fixture(WIDE);
        let (_, records) = recorded(&f);
        let (result, reports) = jdix_core::checks::watch_all(|| {
            f.graph.replay_with(&records, &[], limits(jobs), |_| {
                Err(BuildError::Io(std::io::ErrorKind::NotFound.into()))
            })
        });
        assert!(result.is_err());
        assert!(reports.first_failed().is_some());
        assert!(!reports.iter().any(|report| report.is_missing()));
    }
}

#[test]
fn a_failed_replay_does_not_report_a_failed_build() {
    let f = fixture(WIDE);
    let (paths, records) = recorded(&f);
    fs::remove_file(&paths[1]).unwrap();
    let reported = Arc::new(Mutex::new(false));
    let seen = reported.clone();
    let sink = Arc::new(OnFailure(move || *seen.lock().unwrap() = true));
    let result = progress::scoped(sink, || {
        f.graph
            .replay_with(&records, &[], limits(4), StorePlan::audit)
    });
    assert!(result.is_err());
    assert!(!*reported.lock().unwrap());
}

#[test]
fn a_reused_build_from_an_unrecorded_run_cannot_be_recorded() {
    let f = fixture(WIDE);
    let mut cache = BuildCache::default();
    f.graph
        .run_concurrently(BUILDING, &mut cache, None, limits(4), write)
        .unwrap();
    cache.recording = Some(Vec::new());
    let error = f
        .graph
        .run_concurrently(BUILDING, &mut cache, None, limits(4), |_| {
            panic!("cache miss")
        })
        .unwrap_err();
    assert!(
        matches!(&error, Invalid(e) if e.contains("unrecorded run")),
        "{error}"
    );
}

#[test]
fn progress_nests_every_build_and_names_the_one_that_failed() {
    let f = fixture(WIDE);
    let log = Log::default();
    let (result, events) = Recorder::record(|| {
        f.graph.run_concurrently(
            BUILDING,
            &mut BuildCache::default(),
            None,
            limits(2),
            |plan| {
                let name = name(&plan);
                let task = Task::start(format!("building {name}"));
                log.add(format!("start {name}"));
                log.wait(|events| events.len() >= 2);
                if name == "0" {
                    log.wait(|events| Log::has(events, "end 1"));
                    return Err(Invalid("no".into()));
                }
                let built = write(plan);
                task.finish();
                log.add(format!("end {name}"));
                // Leaves `0` as the only one running until it fails.
                built
            },
        )
    });
    result.unwrap_err();
    let Event::Start {
        id: graph, total, ..
    } = &events[0]
    else {
        panic!("{events:?}")
    };
    assert_eq!(*total, Some(5));
    for event in &events[1..] {
        if let Event::Start { parent, .. } = event {
            assert_eq!(parent.as_ref(), Some(graph));
        }
    }
    let failed = format!("{STORE}{} failed to build", drv("0"));
    assert!(
        events.iter().any(
            |event| matches!(event, Event::Log { id, line } if id == graph && *line == failed)
        )
    );
    let ended = outcomes(&events);
    assert!(ended.contains(&("building 1".into(), Outcome::Done)));
    assert!(ended.contains(&("building 0".into(), Outcome::Failed)));
    assert_eq!(
        ended.last(),
        Some(&("building derivations".into(), Outcome::Failed))
    );
}

const SRC: &str = "qslzqxg2ylsz9qpv3r65qzw85v1sz7jr-hello-2.12.3.tar.gz.drv";
const TARBALL: &[u8] = b"synthetic tarball\n";

/// A build beside a fixed output, [SRC], and a root that needs both. Also
/// returns the fixed output's path.
fn sourced() -> (tempfile::TempDir, BuildGraph, String) {
    const MIRRORS: &str = "/nix/store/808pz59rm1qby6rnhg8jkgiwqjc1bl7a-mirrors-list";
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let (builds, mut inputs) = super::fixture(&dir, b"not executed");

    let hello = include_str!("../../../../tests/fixtures/fixed/hello-src.json");
    let mut src = serde_json::from_str::<Value>(hello).unwrap()["derivations"][SRC].take();
    let hash = FixedHash::Flat(Sha256::digest(TARBALL).into());
    let path = FixedOutput::from_hash(src["name"].as_str().unwrap(), hash)
        .unwrap()
        .path;
    src["outputs"]["out"] = json!({ "hash": hash.sri(), "method": hash.method() });
    src["env"]["out"] = json!(path);
    for key in ["outputHash", "hash"] {
        src["structuredAttrs"][key] = json!(hash.sri());
    }
    src["structuredAttrs"]["urls"] = json!(["https://example.invalid/hello.tar.gz"]);
    let list = dir.join("objects/mirrors-list");
    fs::write(&list, "").unwrap();
    inputs.objects.push(LocalObject {
        store_path: MIRRORS.into(),
        nar_hash: nix32(&Sha256::digest(b"").into()),
        path: list,
        references: Default::default(),
    });
    let mirrors = Input::Source(MIRRORS[STORE.len()..].into());
    inputs.bindings.insert(mirrors, MIRRORS.into());

    let mut doc = document(&[("0", &[]), ("r", &["0"])]);
    doc["derivations"][SRC] = src;
    doc["derivations"][drv("r")]["inputs"]["drvs"][SRC] =
        json!({ "outputs": ["out"], "dynamicOutputs": {} });
    let json = serde_json::to_vec(&doc).unwrap();
    let graph = BuildGraph::from_json(&json, &drv("r"), &builds, &inputs).unwrap();
    (tmp, graph, path)
}

#[test]
fn a_fixed_output_is_fetched_on_the_calling_thread_beside_the_builds() {
    let (_tmp, graph, path) = sourced();
    let log = Log::default();
    let caller = std::thread::current().id();
    let mut fetcher = Fetcher::new(|url: &str| {
        assert_eq!(url, "https://example.invalid/hello.tar.gz");
        assert_eq!(std::thread::current().id(), caller);
        log.add("fetching".into());
        log.wait(|events| Log::has(events, "building"));
        Ok(TARBALL)
    });
    let nodes = graph
        .run_concurrently(
            BUILDING,
            &mut BuildCache::default(),
            Some(&mut fetcher),
            limits(2),
            |plan| {
                assert_ne!(std::thread::current().id(), caller);
                match name(&plan).as_str() {
                    "0" => {
                        log.add("building".into());
                        log.wait(|events| Log::has(events, "fetching"));
                    }
                    _ => assert!(plan.closure.contains_key(&path[STORE.len()..])),
                }
                write(plan)
            },
        )
        .unwrap();
    let sources: Vec<_> = graph
        .order()
        .zip(&nodes)
        .map(|(name, (_, source))| (name.to_owned(), source.is_some()))
        .collect();
    assert_eq!(sources.iter().filter(|(_, fixed)| *fixed).count(), 1);
    assert!(sources.contains(&(SRC.to_owned(), true)));
}

#[test]
fn a_graph_finishes_on_the_calling_thread_when_the_host_refuses_others() {
    let caller = std::thread::current().id();
    let (_tmp, graph, path) = sourced();
    let mut fetcher = Fetcher::new(|_: &str| Ok(TARBALL));
    let nodes = graph
        .run_concurrently(
            BUILDING,
            &mut BuildCache::default(),
            Some(&mut fetcher),
            refused(4),
            |plan| {
                assert_eq!(std::thread::current().id(), caller);
                if name(&plan) == "r" {
                    assert!(plan.closure.contains_key(&path[STORE.len()..]));
                }
                write(plan)
            },
        )
        .unwrap();
    assert_eq!(nodes.len(), 3);

    // A failure is still that of the node, and nothing starts after it.
    let f = fixture(WIDE);
    let mut started = 0;
    let runs = Mutex::new(&mut started);
    let result = f.graph.run_concurrently(
        BUILDING,
        &mut BuildCache::default(),
        None,
        refused(4),
        |_| {
            **runs.lock().unwrap() += 1;
            Err(Invalid("broken".into()))
        },
    );
    assert!(matches!(result, Err(Invalid(e)) if e == "broken"));
    assert_eq!(started, 1);
}
