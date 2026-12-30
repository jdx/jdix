//! macOS has a daily job that removes old content from `/tmp`: see
//! `tmp_cleaner(8)`, since macOS 14. By test, it goes by the modification time of a
//! directory, also of one inside a build that runs, and removes the empty ones. It
//! doesn't care who made them or holds a lock. Unpacked sources and store objects
//! often have such directories, with the date of an archive or of 1970. Without one, a
//! build can succeed with a wrong output.
//!
//! So each build has a [Marker] that the job would remove, too, and launchd says how
//! often the job has run. Neither is enough alone: the job can have taken a directory of
//! the build, but not the marker yet, so nothing may be concluded before it has ended.
//! And what launchd prints is not a stable interface.

use super::stop;
use rustix::io::Errno;
use rustix::process::{Pid, test_kill_process};
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

const JOB: &str = "system/com.apple.tmp_cleaner";

/// The job's program. It is a shell script, so the name of its process is a shell's.
const PROGRAM: &str = "/usr/libexec/tmp_cleaner";

/// What `launchctl` exits with if there is no such job: before macOS 14, or if an
/// administrator has unloaded it.
const NO_JOB: i32 = 113;

/// The start of the name of the directory with a [Marker]. The number of its process and a
/// random part follow, so that [remove_left] knows whose it is. Up to jdix 1.12 there was
/// no number. The job removes such a one, but only after days.
const PREFIX: &str = "mise-pkg-marker-";

/// How long to wait for the end of the job. It usually takes seconds.
const LIMIT: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 60 });
const RETRY: Duration = Duration::from_millis(100);

/// What a test has instead of launchd, for the build with one private store
/// directory. It gets the path of the marker.
#[cfg(test)]
pub(super) type StandIn = Box<dyn FnMut(&Path) -> io::Result<Job> + Send>;
#[cfg(test)]
pub(super) static STAND_IN: std::sync::Mutex<Option<(PathBuf, StandIn)>> =
    std::sync::Mutex::new(None);

/// How long `launchctl` and `ps` may take.
const ANSWER: Duration = Duration::from_secs(5);

/// The state of the job.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Job {
    pub(super) running: bool,
    /// How often it has started since the system did, if launchd says so. By test, this
    /// goes up before the job removes anything.
    pub(super) runs: Option<u64>,
}

impl Job {
    /// Ask launchd, which any user may. No other user can fake its answer. If a new
    /// macOS answers in another way, builds must still work: look for the process then.
    fn now() -> io::Result<Self> {
        let answer = ask("/bin/launchctl", &["print", JOB]);
        if let Some(job) = answer
            .ok()
            .and_then(|(status, text)| Self::from_launchd(status.code(), &text))
        {
            return Ok(job);
        }
        let (status, text) = ask("/bin/ps", &["-U", "0", "-o", "ruid=,args="])?;
        status
            .success()
            .then(|| Self::from_processes(&text))
            .flatten()
            .ok_or_else(|| io::Error::other("neither launchctl nor ps shows the job"))
    }

    fn from_launchd(code: Option<i32>, text: &str) -> Option<Self> {
        match code? {
            0 => Self::parse(text),
            NO_JOB => Some(Self {
                running: false,
                runs: Some(0),
            }),
            _ => None,
        }
    }

    /// The arguments of root's processes: the interpreter comes first. Any user can start
    /// the program, so only the real user root counts. None if they can't be read, as
    /// `launchd` itself is always there.
    fn from_processes(text: &str) -> Option<Self> {
        let mut readable = false;
        let mut running = false;
        for line in text.lines() {
            let mut words = line.split_whitespace();
            if words.next() == Some("0") {
                let (first, second) = (words.next(), words.next());
                readable |= first == Some("/sbin/launchd");
                running |= [first, second].contains(&Some(PROGRAM));
            }
        }
        readable.then_some(Self {
            running,
            runs: None,
        })
    }

    /// Only the job's own lines, with one tab, count: parts of it have a state, too.
    /// Every state but `not running` counts as running.
    fn parse(text: &str) -> Option<Self> {
        let value = |name: &str| {
            let mut values = text.lines().filter_map(|line| {
                let (key, value) = line.strip_prefix('\t')?.split_once(" = ")?;
                (key == name).then_some(value)
            });
            values.next().filter(|_| values.next().is_none())
        };
        Some(Self {
            running: value("state")? != "not running",
            runs: Some(value("runs")?.parse().ok()?),
        })
    }
}

/// Run a program of the system with a time limit.
fn ask(program: &str, args: &[&str]) -> io::Result<(ExitStatus, String)> {
    let mut child = Command::new(program)
        .env_clear()
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let stdout = child.stdout.take();
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut text = Vec::new();
        let read = stdout.map(|mut stdout| stdout.read_to_end(&mut text));
        let _ = sender.send(read.unwrap_or(Ok(0)).map(|_| text));
    });
    let text = receiver.recv_timeout(ANSWER);
    if text.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    let text = text.map_err(io::Error::other)??;
    Ok((status, String::from_utf8_lossy(&text).into_owned()))
}

/// Remove the markers in `tmp` whose process is gone. It was killed, or a second signal
/// ended it before its builds. Best effort: a process with the same number only delays it.
fn remove_left(tmp: &Path) {
    let uid = rustix::process::getuid().as_raw();
    for entry in fs::read_dir(tmp).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let pid = (name.to_str())
            .and_then(|name| name.strip_prefix(PREFIX)?.split_once('-')?.0.parse().ok())
            .and_then(Pid::from_raw);
        let Some(pid) = pid else {
            continue;
        };
        // Nobody else can replace this user's directory in a sticky one.
        let own = (entry.metadata()).is_ok_and(|found| found.is_dir() && found.uid() == uid);
        if own && test_kill_process(pid) == Err(Errno::SRCH) {
            // They have to be empty, as all that jdix makes there is.
            let _ = fs::remove_dir(entry.path().join(OLD));
            let _ = fs::remove_dir(entry.path());
        }
    }
}

/// The name of the marker itself.
const OLD: &str = "old";

/// An empty directory with the oldest date, in a private one beside the store directory.
/// The builder can't write there.
pub(super) struct Marker {
    path: PathBuf,
    _parent: tempfile::TempDir,
    /// [Job::runs] when the build started, or why the marker proves nothing: the job may
    /// have passed it before.
    runs: Result<Option<u64>, &'static str>,
    #[cfg(test)]
    physical: PathBuf,
}

const TOO_LONG: &str = "macOS has been removing old files from /tmp for too long";
const UNKNOWN: &str = "jdix can't tell whether macOS removes old files from /tmp";
const TOUCHED: &str = "macOS removed old files from /tmp during this build";

impl Marker {
    /// Make the marker of the build with the store directory `physical`, before anything
    /// else is in that. If the job runs now, it may have passed the marker already, so
    /// wait for its end. After [LIMIT], or if nobody can tell, go on, but
    /// [Self::touched] says so at the end, whatever became of the marker.
    pub(super) fn place(physical: &Path) -> io::Result<Self> {
        let tmp = physical.parent().unwrap_or(physical);
        remove_left(tmp);
        let parent = tempfile::Builder::new()
            .prefix(&format!("{PREFIX}{}-", std::process::id()))
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(tmp)?;
        let mut marker = Self {
            path: parent.path().join(OLD),
            _parent: parent,
            runs: Err(UNKNOWN),
            #[cfg(test)]
            physical: physical.to_owned(),
        };
        let started = Instant::now();
        loop {
            match fs::DirBuilder::new().mode(0o700).create(&marker.path) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
                Err(e) => return Err(e),
                Ok(()) => fs::File::open(&marker.path)?
                    .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1))?,
            }
            match marker.job() {
                Ok(job) if !job.running && marker.is_there() => {
                    marker.runs = Ok(job.runs);
                    return Ok(marker);
                }
                Ok(_) if started.elapsed() < LIMIT && !stop::requested() => thread::sleep(RETRY),
                job => {
                    marker.runs = Err(if job.is_ok() { TOO_LONG } else { UNKNOWN });
                    return Ok(marker);
                }
            }
        }
    }

    /// Why the build can lack something that the job removed, once nothing in `/tmp` is
    /// needed any more. None only if it certainly lacks nothing.
    pub(super) fn touched(&self) -> Option<&'static str> {
        let before = match self.runs {
            Ok(runs) => runs,
            Err(why) => return Some(why),
        };
        let started = Instant::now();
        loop {
            // First, so that a job which ends in between has left its trace.
            let job = self.job();
            if !self.is_there() {
                return Some(TOUCHED);
            }
            match job {
                Ok(job) if !job.running => {
                    return match (before, job.runs) {
                        (before, now) if before == now => None,
                        (Some(_), Some(_)) => Some(TOUCHED),
                        // Only one of the two answers has a number.
                        _ => Some(UNKNOWN),
                    };
                }
                Ok(_) if started.elapsed() < LIMIT && !stop::requested() => thread::sleep(RETRY),
                Ok(_) => return Some(TOO_LONG),
                Err(_) => return Some(UNKNOWN),
            }
        }
    }

    fn is_there(&self) -> bool {
        self.path.symlink_metadata().is_ok()
    }

    fn job(&self) -> io::Result<Job> {
        #[cfg(test)]
        if let Some((physical, stand_in)) = &mut *STAND_IN.lock().unwrap_or_else(|e| e.into_inner())
            && *physical == self.physical
        {
            return stand_in(&self.path);
        }
        Job::now()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::temp_dir;

    /// Let `answers` say in turn what launchd knows, the last one again and again.
    fn stand_in(physical: &Path, answers: Vec<Option<Job>>) {
        let mut answers = answers.into_iter();
        let mut last = None;
        let answer = move |_: &Path| {
            last = answers.next().unwrap_or(last);
            last.ok_or_else(|| io::Error::other("unknown"))
        };
        set(Some((physical.to_owned(), Box::new(answer))));
    }

    fn job(running: bool, runs: u64) -> Option<Job> {
        Some(Job {
            running,
            runs: Some(runs),
        })
    }

    fn set(stand_in: Option<(PathBuf, StandIn)>) {
        *STAND_IN.lock().unwrap_or_else(|e| e.into_inner()) = stand_in;
    }

    #[test]
    fn launchd_is_read_strictly() {
        let text = |state: &str, runs: &str| {
            format!(
                "{JOB} = {{\n\tactive count = 0\n{state}\n\tprogram = /x\n{runs}\n\
                 \tresource coalition = {{\n\t\tstate = active\n\t\truns = 9\n\t}}\n}}\n"
            )
        };
        let read = |state, runs| Job::parse(&text(state, runs));
        assert_eq!(read("\tstate = not running", "\truns = 16"), job(false, 16));
        // Seen during, before and between two runs.
        for state in [
            "\tstate = running",
            "\tstate = xpcproxy",
            "\tstate = spawn scheduled",
        ] {
            assert_eq!(read(state, "\truns = 17"), job(true, 17));
        }
        for (state, runs) in [
            ("", "\truns = 16"),
            ("\tstate = not running", ""),
            ("\tstate = not running", "\truns = many"),
            ("\tstate = not running\n\tstate = running", "\truns = 16"),
        ] {
            assert_eq!(read(state, runs), None, "{state} {runs}");
        }
        // Answers of macOS: 27.3 before the first run, with `(never exited)`, and 27.2.1.
        let first = include_str!("tmp_cleaner_27_3.txt");
        assert_eq!(Job::from_launchd(Some(0), first), job(false, 0));
        let real = include_str!("tmp_cleaner_27_2_1.txt");
        assert_eq!(Job::from_launchd(Some(0), real), job(false, 16));
        // The lines that changed on 27.3 during a run, and when it was stopped halfway.
        for (lines, expected) in [
            ("\tstate = xpcproxy\n\truns = 1\n\tpid = 2131", job(true, 1)),
            ("\tstate = running\n\truns = 1\n\tpid = 2131", job(true, 1)),
            (
                "\tstate = not running\n\truns = 1\n\tlast exit code = 0",
                job(false, 1),
            ),
            (
                "\tstate = spawn scheduled\n\truns = 3\n\tlast terminating signal = Terminated: 15",
                job(true, 3),
            ),
        ] {
            assert_eq!(Job::from_launchd(Some(0), lines), expected);
        }
        assert_eq!(Job::from_launchd(Some(NO_JOB), ""), job(false, 0));
        for (code, text) in [
            (Some(0), ""),
            (Some(0), &*real.replace("runs = ", "run count: ")),
            (Some(0), &*real.replace("\tstate = not", "\tstatus = not")),
            (Some(1), real),
            (None, real),
        ] {
            assert_eq!(Job::from_launchd(code, text), None);
        }
        // This system's own answer can be read.
        assert!(Job::now().unwrap().runs.is_some());
    }

    #[test]
    fn only_roots_process_counts_without_launchd() {
        let read = |lines: &str| {
            Job::from_processes(&format!("    0 /sbin/launchd\n{lines}\n")).map(|job| {
                assert_eq!(job.runs, None);
                job.running
            })
        };
        for running in [
            "    0 /bin/sh /usr/libexec/tmp_cleaner",
            "    0 /usr/libexec/tmp_cleaner",
        ] {
            assert_eq!(read(running), Some(true), "{running}");
        }
        for other in [
            "  501 /bin/sh /usr/libexec/tmp_cleaner",
            "    0 /bin/sh /usr/libexec/tmp_cleaner2",
            "    0 /bin/sh",
            "",
        ] {
            assert_eq!(read(other), Some(false), "{other}");
        }
        for unreadable in ["", "    0 (launchd)\n    0 (sh)\n", "  501 /sbin/launchd\n"] {
            assert_eq!(Job::from_processes(unreadable), None);
        }
        let (status, text) = ask("/bin/ps", &["-U", "0", "-o", "ruid=,args="]).unwrap();
        assert!(status.success() && Job::from_processes(&text).is_some());
    }

    #[test]
    fn an_answer_has_a_time_limit() {
        let started = Instant::now();
        assert!(ask("/bin/sleep", &["60"]).is_err());
        assert!(started.elapsed() < Duration::from_secs(30));
        let (status, text) = ask("/bin/echo", &["x"]).unwrap();
        assert_eq!((status.code(), &*text), (Some(0), "x\n"));
    }

    #[test]
    fn a_marker_goes_once_its_process_is_gone() {
        let _serial = super::super::tests::serial();
        let dir = temp_dir();
        let tmp = dir.path();
        let store = &tmp.join("store");
        stand_in(store, vec![job(false, 4)]);
        let mut ended = Command::new("/usr/bin/true").spawn().unwrap();
        ended.wait().unwrap();
        let ended = ended.id();
        let make = |name: String| {
            let path = tmp.join(name);
            fs::create_dir_all(path.join(OLD)).unwrap();
            path
        };
        let left = make(format!("{PREFIX}{ended}-abcdef"));
        // The job has already been there.
        let emptied = make(format!("{PREFIX}{ended}-ghijkl"));
        fs::remove_dir(emptied.join(OLD)).unwrap();
        // Of a process that runs, of an earlier jdix, and what jdix didn't make.
        let mut others = vec![
            make(format!("{PREFIX}{}-abcdef", std::process::id())),
            make(format!("{PREFIX}abcdef")),
            make(format!("other-{ended}-abcdef")),
        ];
        let more = make(format!("{PREFIX}{ended}-mnopqr"));
        fs::write(more.join("file"), "").unwrap();
        others.push(more.join("file"));
        let elsewhere = make("elsewhere".into());
        let link = tmp.join(format!("{PREFIX}{ended}-stuvwx"));
        std::os::unix::fs::symlink(&elsewhere, &link).unwrap();
        others.extend([link, elsewhere.join(OLD)]);

        let first = Marker::place(store).unwrap();
        let second = Marker::place(store).unwrap();
        assert!(first.is_there() && second.is_there());
        assert!(!left.exists() && !emptied.exists());
        for other in others {
            assert!(other.symlink_metadata().is_ok(), "{}", other.display());
        }
        set(None);
    }

    #[test]
    fn a_build_counts_only_if_the_job_has_not_run() {
        let _serial = super::super::tests::serial();
        let dir = temp_dir();
        let store = &dir.path().join("store");
        let old = |marker: &Marker| marker.path.metadata().unwrap().mtime() == 1;
        let place = |answers| {
            stand_in(store, answers);
            let marker = Marker::place(store).unwrap();
            assert!(old(&marker));
            marker
        };
        let touched = |marker: &Marker, answers| {
            stand_in(store, answers);
            marker.touched()
        };

        // It waits for the end of the job at the start.
        let marker = place(vec![job(true, 4), job(true, 4), job(false, 4)]);
        assert_eq!(touched(&marker, vec![job(false, 4)]), None);
        // At the end, too, and then the job has run, even if it left the marker.
        assert_eq!(
            touched(&marker, vec![job(true, 5), job(false, 5)]),
            Some(TOUCHED)
        );
        // The number starts again with the system.
        for runs in [5, 3, 0] {
            assert_eq!(touched(&marker, vec![job(false, runs)]), Some(TOUCHED));
        }
        // The marker counts whatever launchd says.
        fs::remove_dir(&marker.path).unwrap();
        assert_eq!(touched(&marker, vec![job(false, 4)]), Some(TOUCHED));
        drop(marker);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);

        // Neither an endless job nor an unknown answer stops a build, but they are no
        // proof either, at the end or at the start. In the latter case, the job can have
        // taken something and ended, and the marker is still there.
        for (answer, why) in [(job(true, 4), TOO_LONG), (None, UNKNOWN)] {
            let marker = place(vec![job(false, 4)]);
            assert_eq!(touched(&marker, vec![answer]), Some(why));
            let marker = place(vec![answer]);
            assert_eq!(touched(&marker, vec![job(false, 4)]), Some(why));
        }

        // Without launchd's number, the marker and the end of the job have to do. An
        // answer with a number and one without can't be compared.
        let process = |running| {
            Some(Job {
                running,
                runs: None,
            })
        };
        let marker = place(vec![process(true), process(false)]);
        assert_eq!(touched(&marker, vec![process(true), process(false)]), None);
        assert_eq!(touched(&marker, vec![process(true)]), Some(TOO_LONG));
        assert_eq!(touched(&marker, vec![job(false, 4)]), Some(UNKNOWN));
        fs::remove_dir(&marker.path).unwrap();
        assert_eq!(touched(&marker, vec![process(false)]), Some(TOUCHED));

        // A job that runs at the start, or right after it, can take the first ones.
        let mut calls = 0;
        let answer = move |marker: &Path| {
            calls += 1;
            if calls <= 2 {
                fs::remove_dir(marker)?;
            }
            Ok(Job {
                running: calls == 1,
                runs: Some(4),
            })
        };
        set(Some((store.clone(), Box::new(answer))));
        let marker = Marker::place(store).unwrap();
        assert!(old(&marker));
        assert_eq!(marker.touched(), None);
        set(None);
    }
}
