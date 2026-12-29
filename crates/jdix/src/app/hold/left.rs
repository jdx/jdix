//! What a program leaves running, such as a server that a development shell started. It
//! still needs the prefixes after the program has ended.
//!
//! This finds most of them, not all. It misses a process that only has a file of a prefix
//! open. On Linux it can miss one that starts to use a prefix after the first two looks,
//! and one that hides what it runs, as ssh-agent does. On macOS it misses a program of Apple
//! that has the prefix only in its environment, which the system doesn't show, and what that
//! program starts.
use rustix::process::{Pid, getppid, test_kill_process};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::Duration;

/// The directory beside the prefixes with the files that they share.
const SHARED: &str = "jdixs";

const PAUSE: Duration = Duration::from_secs(10);

/// How often in a row the system may fail to list its processes.
const MAX_FAILURES: u32 = 3;

/// A process, without those that have ended.
struct Process {
    pid: u32,
    parent: u32,
    /// Its session. On macOS its own pid, as `ps` doesn't show it.
    session: u32,
    /// Tells it from an earlier process with the same pid.
    start: String,
    /// Whether it started after this one.
    later: bool,
    /// What `ps` says about it.
    #[cfg(target_os = "macos")]
    text: String,
}

/// Wait for the processes that the program left. They are no longer below it, so this takes
/// all that started after this process, which is older than the program's first one, and
/// use one of the prefixes. Later ones count only if one of these started them, or may have.
pub fn wait(prefixes: &[PathBuf]) {
    let places = Places::new(prefixes);
    let mut left = BTreeMap::new();
    let mut failures = 0;
    // A process can be missed while another takes its place, so look twice.
    let mut looks = 0;
    loop {
        let first = looks < 2;
        match processes() {
            Ok(found) => {
                failures = 0;
                // Whoever started this helper has ended, so it has the parent that takes over
                // such processes.
                let orphans = getppid().map_or(0, |pid| pid.as_raw_nonzero().get().unsigned_abs());
                left = remaining(&left, &found, first, orphans, |process| {
                    places.used_by(process)
                });
                looks += u32::from(first);
                if left.is_empty() && looks == 2 {
                    return;
                }
            }
            Err(_) => {
                failures += 1;
                // Without a list, a reused pid only keeps the prefixes a little longer.
                if failures >= MAX_FAILURES && !left.keys().any(|pid| exists(*pid)) {
                    return;
                }
            }
        }
        sleep(if first { Duration::from_secs(1) } else { PAUSE });
    }
}

fn exists(pid: u32) -> bool {
    let pid = i32::try_from(pid).ok().and_then(Pid::from_raw);
    pid.is_some_and(|pid| test_kill_process(pid) != Err(rustix::io::Errno::SRCH))
}

/// The pid and start of those of `left` that still run, and of what they started. The
/// `first` time also of any other that started late enough. When one has ended, what it
/// started last may be below `orphans` now. Not of any other then: under load that uses the
/// same prefixes, one has always ended. In a container, `orphans` can be a script that starts
/// commands itself. Those are in its session, so nothing in that counts either.
fn remaining(
    left: &BTreeMap<u32, String>,
    found: &[Process],
    first: bool,
    orphans: u32,
    used_by: impl Fn(&Process) -> bool,
) -> BTreeMap<u32, String> {
    let known = |process: &Process| left.get(&process.pid) == Some(&process.start);
    let own = std::process::id();
    let running = found.iter().filter(|process| known(process)).count();
    let ended = running < left.len();
    let above = found.iter().find(|process| process.pid == orphans);
    let session = above.map(|process| process.session);
    let orphan = |process: &Process| process.parent == orphans && Some(process.session) != session;
    let started =
        |process: &Process| left.contains_key(&process.parent) || ended && orphan(process);
    found
        .iter()
        .filter(|process| {
            known(process)
                || process.pid != own
                    && process.later
                    && (first || started(process))
                    && used_by(process)
        })
        .map(|process| (process.pid, process.start.clone()))
        .collect()
}

/// Where the files of the prefixes are.
struct Places {
    /// The prefixes, as given and without links.
    prefixes: Vec<String>,
    /// The files that they share with others.
    shared: Vec<String>,
}

impl Places {
    fn new(prefixes: &[PathBuf]) -> Self {
        let both = |path: &Path| {
            let real = path.canonicalize().unwrap_or_else(|_| path.to_owned());
            [path.to_owned(), real].map(|path| format!("{}/", path.display()))
        };
        let shared = prefixes.iter().filter_map(|prefix| prefix.parent());
        Self {
            prefixes: prefixes.iter().flat_map(|prefix| both(prefix)).collect(),
            shared: shared.flat_map(|root| both(&root.join(SHARED))).collect(),
        }
    }

    /// Whether a path is in one of them.
    fn have(&self, path: &str) -> bool {
        (self.prefixes.iter().chain(&self.shared)).any(|place| path.starts_with(place.as_str()))
    }

    /// Whether an environment or a command line names a prefix. The shared files don't
    /// count there: other shells have them too.
    fn named_in(&self, text: &str) -> bool {
        // A variable can have the prefix itself, without a slash after it.
        let longer = |c: char| c.is_alphanumeric() || "._-+".contains(c);
        (self.prefixes.iter()).any(|place| {
            let place = place.trim_end_matches('/');
            (text.match_indices(place)).any(|(at, _)| !text[at + place.len()..].starts_with(longer))
        })
    }

    #[cfg(target_os = "linux")]
    fn used_by(&self, process: &Process) -> bool {
        let dir = PathBuf::from(format!("/proc/{}", process.pid));
        let read = |name: &str| {
            std::fs::read(dir.join(name)).map(|text| String::from_utf8_lossy(&text).into_owned())
        };
        // Another jdix that waits here names its prefixes too.
        let line = read("cmdline").unwrap_or_default();
        if line.split('\0').nth(1) == Some(super::ARG) {
            return false;
        }
        match dir.join("exe").read_link() {
            Ok(program) if self.have(&program.to_string_lossy()) => return true,
            Ok(_) => {}
            // It hides what it runs, or has ended. Most that hide it have nothing to do
            // with the program.
            Err(_) => return false,
        }
        self.named_in(&line)
            || read("environ").is_ok_and(|text| self.named_in(&text))
            || read("maps").is_ok_and(|text| {
                (text.lines()).any(|line| line.find('/').is_some_and(|at| self.have(&line[at..])))
            })
    }

    #[cfg(target_os = "macos")]
    fn used_by(&self, process: &Process) -> bool {
        // Another jdix that waits here names its prefixes too.
        let helper = format!(" {} ", super::ARG);
        !process.text.contains(&helper)
            && (self.have(&process.text) || self.named_in(&process.text))
    }
}

#[cfg(target_os = "linux")]
fn processes() -> io::Result<Vec<Process>> {
    let stat = |pid: &str| {
        let text = std::fs::read(format!("/proc/{pid}/stat"))?;
        parse_stat(&String::from_utf8_lossy(&text))
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))
    };
    let (.., own) = stat("self")?;
    let mut found = Vec::new();
    for entry in std::fs::read_dir("/proc")? {
        let name = entry?.file_name();
        let Some(pid) = name.to_str().and_then(|name| name.parse().ok()) else {
            continue;
        };
        // One that is gone already is none.
        let Ok((state, parent, session, start)) = stat(&format!("{pid}")) else {
            continue;
        };
        if matches!(state, 'Z' | 'X') {
            continue;
        }
        found.push(Process {
            pid,
            parent,
            session,
            start: start.to_string(),
            later: start >= own,
        });
    }
    Ok(found)
}

/// The state, the parent, the session and the start time in the format of proc_pid_stat(5).
#[cfg(any(target_os = "linux", test))]
fn parse_stat(text: &str) -> Option<(char, u32, u32, u64)> {
    // The name of the program before it can have spaces and parentheses.
    let mut fields = text.rsplit_once(')')?.1.split_whitespace();
    let state = fields.next()?.chars().next()?;
    let parent = fields.next()?.parse().ok()?;
    // One that began outside of the container is 0.
    let session = fields.nth(1)?.parse().ok()?;
    Some((state, parent, session, fields.nth(15)?.parse().ok()?))
}

#[cfg(target_os = "macos")]
fn processes() -> io::Result<Vec<Process>> {
    let ps = |args: &[&str]| {
        let out = std::process::Command::new("/bin/ps")
            .args(args)
            .env_clear()
            .env("LC_ALL", "C")
            .stdin(std::process::Stdio::null())
            .output()?;
        if !out.status.success() {
            return Err(io::Error::other("ps failed"));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    };
    // -E adds the environment of the user's own processes.
    let columns = "pid=,ppid=,stat=,etime=,lstart=,command=";
    let list = ps(&["-axwwE", "-o", columns])?;
    let programs = ps(&["-axww", "-o", "pid=,comm="])?;
    parse_ps(&list, &programs, std::process::id())
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))
}

/// The processes in these two outputs of `ps`. None if it lacks this one.
#[cfg(target_os = "macos")]
fn parse_ps(list: &str, programs: &str, own: u32) -> Option<Vec<Process>> {
    let programs: BTreeMap<u32, &str> = programs
        .lines()
        .filter_map(|line| {
            let (pid, program) = line.trim_start().split_once(' ')?;
            Some((pid.parse().ok()?, program.trim()))
        })
        .collect();
    let mut found = Vec::new();
    for line in list.lines() {
        let mut rest = line;
        let mut field = || {
            let text = rest.trim_start();
            let (field, after) = text.split_once(' ').unwrap_or((text, ""));
            rest = after;
            field
        };
        let (Ok(pid), Ok(parent)) = (field().parse(), field().parse()) else {
            continue;
        };
        let state = field();
        let Some(age) = seconds(field()) else {
            continue;
        };
        let start = [(); 5].map(|()| field()).join(" ");
        if state.starts_with('Z') {
            continue;
        }
        let program = programs.get(&pid).copied().unwrap_or_default();
        let text = format!("{program} {rest}");
        found.push((
            age,
            Process {
                pid,
                parent,
                session: pid,
                start,
                later: false,
                text,
            },
        ));
    }
    let own = found.iter().find(|(_, process)| process.pid == own)?.0;
    let found = found.into_iter().map(|(age, process)| Process {
        later: age <= own,
        ..process
    });
    Some(found.collect())
}

/// The seconds in `[[days-]hours:]minutes:seconds`.
#[cfg(target_os = "macos")]
fn seconds(text: &str) -> Option<u64> {
    let (days, time) = text.split_once('-').unwrap_or(("0", text));
    let days: u64 = days.parse().ok()?;
    let time = time.split(':').try_fold(0, |sum: u64, part| {
        Some(sum * 60 + part.parse::<u64>().ok()?)
    })?;
    Some(days * 24 * 60 * 60 + time)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn process(pid: u32, parent: u32, start: &str, later: bool) -> Process {
        Process {
            pid,
            parent,
            session: pid,
            start: start.into(),
            later,
            #[cfg(target_os = "macos")]
            text: String::new(),
        }
    }

    #[test]
    fn only_what_the_program_left_is_waited_for() {
        let pids = |left: &BTreeMap<u32, String>| left.keys().copied().collect::<Vec<_>>();
        let own = std::process::id();
        let [daemon, old, unrelated, new, child] = [1, 2, 3, 4, 5].map(|n| own + n);
        let uses = |process: &Process| process.pid != unrelated;
        let found = [
            process(own, 1, "5", true),
            process(daemon, 1, "6", true),
            process(old, 1, "4", false),
            process(unrelated, 1, "6", true),
        ];
        let left = remaining(&BTreeMap::new(), &found, true, 1, uses);
        assert_eq!(pids(&left), [daemon]);

        let found = [
            process(daemon, 1, "6", true),
            process(new, 1, "9", true),
            process(child, daemon, "9", true),
        ];
        let left = remaining(&left, &found, false, 1, uses);
        assert_eq!(pids(&left), [daemon, child]);

        // The daemon has ended, and an unrelated process has its pid. What the daemon
        // started before has another parent.
        let last = own + 6;
        let found = [
            process(daemon, 1, "12", false),
            process(child, 1, "9", true),
            process(last, 1, "11", true),
            // Of another shell.
            process(last + 1, unrelated, "11", true),
        ];
        let left = remaining(&left, &found, false, 1, uses);
        assert_eq!(pids(&left), [child, last]);
        assert!(remaining(&left, &[], false, 1, uses).is_empty());
    }

    #[test]
    fn commands_of_a_script_that_is_the_first_process_are_not_waited_for() {
        let own = std::process::id();
        let left = BTreeMap::from([(own + 1, "6".to_owned())]);
        let in_session = |session, process| Process { session, ..process };
        let found = [
            in_session(1, process(1, 0, "1", false)),
            in_session(1, process(own + 2, 1, "9", true)),
            // It made a session of its own, as servers do.
            process(own + 3, 1, "9", true),
        ];
        let left = remaining(&left, &found, false, 1, |_| true);
        assert_eq!(left.into_keys().collect::<Vec<_>>(), [own + 3]);
    }

    #[test]
    fn a_prefix_is_named_with_or_without_a_slash() {
        let places = Places {
            prefixes: vec!["/r/p/".into()],
            shared: vec![],
        };
        for text in ["A=/r/p/bin", "A=/r/p", "A=/r/p\0B=1", "/r/p2:/r/p:/x"] {
            assert!(places.named_in(text), "{text}");
        }
        for text in ["A=/r/p2/bin", "A=/r/p-1", "A=/r"] {
            assert!(!places.named_in(text), "{text}");
        }
    }

    #[test]
    fn a_stat_line_can_have_any_name() {
        let line = "7 (a) R 1 (b) S 42 7 8 0 -1 4194560 1 0 0 0 0 0 0 0 20 0 1 0 9876 1 2";
        assert_eq!(parse_stat(line), Some(('S', 42, 8, 9876)));
        assert_eq!(parse_stat("7 (a"), None);
    }

    #[test]
    fn this_process_is_listed() {
        let found = processes().unwrap();
        let own = std::process::id();
        let own = found.iter().find(|process| process.pid == own).unwrap();
        assert!(own.later && !own.start.is_empty());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn ps_is_read() {
        let list = "  7     1 Ss   01:00 Mon Dec 28 18:48:43 2026     jdix\n    \
                    8     7 S    00:59 Mon Dec 28 18:48:44 2026     sh -c x A=/r/p/bin\n    \
                    9     1 Z    00:59 Mon Dec 28 18:48:44 2026     <defunct>\n   \
                    10     1 S 01-00:00:00 Sun Dec 27 18:48:43 2026     old\n";
        let found = parse_ps(list, "  7 /b/jdix\n  8 /bin/sh\n", 7).unwrap();
        let places = Places {
            prefixes: vec!["/r/p/".into()],
            shared: vec!["/r/jdixs/".into()],
        };
        let found: Vec<_> = found
            .iter()
            .map(|process| (process.pid, process.later, places.used_by(process)))
            .collect();
        assert_eq!(
            found,
            [(7, true, false), (8, true, true), (10, false, false)]
        );
        assert_eq!(seconds("2-01:00:05"), Some(2 * 86400 + 3605));
    }
}
