//! Waiting for a lock that another jdix has, and saying so.
use crate::Reporter;
use jdix_core::FileLock;
use rustix::fs::FlockOperation;
use std::cell::Cell;
use std::fs::File;
use std::io;
use std::time::{Duration, Instant};

/// A wait shorter than this is not worth a word.
const SHORT: Duration = Duration::from_secs(1);

/// Lock `file` exclusively, or give it back if another process has it locked.
pub(crate) fn try_exclusive(file: File) -> io::Result<Result<FileLock, File>> {
    loop {
        match rustix::fs::flock(&file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => return Ok(Ok(FileLock::held(file))),
            Err(rustix::io::Errno::WOULDBLOCK) => return Ok(Err(file)),
            Err(rustix::io::Errno::INTR) => {}
            Err(err) => return Err(err.into()),
        }
    }
}

/// Wait for an exclusive lock on `file`. If that takes longer than a moment, tell
/// `report` once what this waits for. `said` is whether it knows already.
pub(crate) fn exclusive(
    mut file: File,
    report: &dyn Reporter,
    said: &Cell<bool>,
) -> io::Result<FileLock> {
    let start = Instant::now();
    while !said.get() {
        file = match try_exclusive(file)? {
            Ok(lock) => return Ok(lock),
            Err(file) => file,
        };
        if start.elapsed() >= SHORT {
            said.set(true);
            report.progress(&waiting_for(&file));
        } else {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    FileLock::exclusive(file)
}

fn waiting_for(file: &File) -> String {
    match holder(file) {
        Some(holder) => format!("waiting for another jdix to finish: {holder}"),
        None => "waiting for another jdix to finish".to_owned(),
    }
}

/// How long a collection waits for its turn.
pub(crate) struct Patience<'a> {
    until: Instant,
    /// What for, in front of the message.
    what: &'a str,
    report: &'a dyn Reporter,
    said: Cell<bool>,
}

impl<'a> Patience<'a> {
    pub(crate) fn new(limit: Duration, what: &'a str, report: &'a dyn Reporter) -> Self {
        Self {
            until: Instant::now() + limit,
            what,
            report,
            said: Cell::new(false),
        }
    }

    /// Lock `file` exclusively, or None if that takes too long.
    ///
    /// Asking again and again would never get a turn beside commands that wait for the
    /// lock themselves. So a thread queues with them. If it gets the lock after
    /// this gave up, it unlocks it at once.
    pub(crate) fn exclusive(&self, file: File) -> io::Result<Option<FileLock>> {
        let file = match try_exclusive(file)? {
            Ok(lock) => return Ok(Some(lock)),
            Err(file) => file,
        };
        let same = file.try_clone()?;
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::Builder::new().spawn(move || {
            let _ = send.send(FileLock::exclusive(file));
        })?;
        let left = || self.until.saturating_duration_since(Instant::now());
        if !self.said.get() {
            match receive.recv_timeout(SHORT.min(left())) {
                Ok(lock) => return lock.map(Some),
                Err(_) if left().is_zero() => return Ok(None),
                Err(_) => {}
            }
            self.said.set(true);
            let text = waiting_for(&same);
            self.report.progress(&format!("{}{text}", self.what));
        }
        receive.recv_timeout(left()).ok().transpose()
    }
}

/// Who has `file` locked, as far as the system tells.
#[cfg(not(target_os = "linux"))]
fn holder(_: &File) -> Option<String> {
    None
}

#[cfg(target_os = "linux")]
fn holder(file: &File) -> Option<String> {
    let place = Place::of(file)?;
    // Reading about another process can take as long as that is stuck. The wait must not
    // depend on it. The thread has nothing of `file`, so it can't keep a lock.
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .spawn(move || send.send(place.holder()))
        .ok()?;
    receive.recv_timeout(SHORT).ok()?
}

/// Which file is open, as `/proc` tells it for every process alike.
#[cfg(target_os = "linux")]
struct Place {
    inode: u64,
    mount: String,
    path: std::path::PathBuf,
}

#[cfg(target_os = "linux")]
impl Place {
    fn of(file: &File) -> Option<Self> {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::MetadataExt;
        let fd = file.as_raw_fd();
        let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{fd}")).ok()?;
        Some(Self {
            inode: file.metadata().ok()?.ino(),
            mount: mount(&info)?.to_owned(),
            path: std::fs::read_link(format!("/proc/self/fd/{fd}")).ok()?,
        })
    }

    /// The command that has it locked, if it is one of this user.
    fn holder(&self) -> Option<String> {
        // It comes in parts, so a line can be missing if other locks end meanwhile.
        self.holder_in(&std::fs::read_to_string("/proc/locks").ok()?)
    }

    /// [Self::holder] from the text of `/proc/locks`.
    fn holder_in(&self, locks: &str) -> Option<String> {
        let pid = holders(locks, self.inode).find(|pid| self.is_locked_by(*pid))?;
        let proc = std::path::PathBuf::from(format!("/proc/{pid}"));
        let name = command(&std::fs::read(proc.join("cmdline")).ok()?);
        let dir = std::fs::read_link(proc.join("cwd")).ok();
        let dir = dir.map(|dir| format!(" in {}", dir.display()));
        let text = format!("{name}{} (process {pid})", dir.unwrap_or_default());
        Some(jdix_nix_build::printable_text(&text))
    }

    /// Whether this process of the same user has it locked, not just another file with
    /// the same inode number. Opens and follows none of its files, since that can block,
    /// as on a dead network share.
    fn is_locked_by(&self, pid: u32) -> bool {
        use std::os::unix::fs::MetadataExt;
        let proc = std::path::PathBuf::from(format!("/proc/{pid}"));
        // Root could read those of others, too.
        let user = rustix::process::geteuid().as_raw();
        if !std::fs::metadata(&proc).is_ok_and(|meta| meta.uid() == user) {
            return false;
        }
        let Ok(open) = std::fs::read_dir(proc.join("fdinfo")) else {
            return false;
        };
        open.flatten().any(|entry| {
            let info = std::fs::read_to_string(entry.path()).unwrap_or_default();
            let mut locks = info.lines().filter_map(|line| line.strip_prefix("lock:"));
            locks.any(|lock| holders(lock, self.inode).next().is_some())
                && mount(&info) == Some(&self.mount)
                && std::fs::read_link(proc.join("fd").join(entry.file_name()))
                    .is_ok_and(|path| path == self.path)
        })
    }
}

/// The mount in the text of a file in `/proc/PID/fdinfo`.
#[cfg(target_os = "linux")]
fn mount(info: &str) -> Option<&str> {
    let mut lines = info.lines();
    lines.find_map(|line| line.strip_prefix("mnt_id:").map(str::trim))
}

/// The processes that have the file `inode` of some file system locked with `flock`,
/// from the text of `/proc/locks`.
#[cfg(target_os = "linux")]
fn holders(locks: &str, inode: u64) -> impl Iterator<Item = u32> + '_ {
    locks.lines().filter_map(move |line| {
        // One that waits has an arrow after the number.
        let mut fields = line.split_whitespace().skip(1);
        if fields.next()? != "FLOCK" {
            return None;
        }
        let pid = fields.nth(2)?.parse().ok().filter(|pid| *pid != 0)?;
        let file = fields.next()?.rsplit(':').next()?;
        (file.parse() == Ok(inode)).then_some(pid)
    })
}

/// The program and subcommand of a command line. Nothing else of it, since others can
/// read this output and an argument can be a secret.
#[cfg(target_os = "linux")]
fn command(line: &[u8]) -> String {
    const KNOWN: [&str; 23] = [
        "build",
        "run",
        "dev",
        "develop",
        "env",
        "print-dev-env",
        "shell",
        "x",
        "exec",
        "check",
        "flake",
        "store",
        "profile",
        "path-info",
        "gpu",
        "mcp",
        "eval",
        "info",
        "ls",
        "lock",
        "update",
        "prefetch",
        "doctor",
    ];
    // Global options, with how many values follow. Values must not count as subcommands.
    const OPTIONS: [(&str, usize); 21] = [
        ("--option", 2),
        ("--override-input", 2),
        ("--extra-experimental-features", 1),
        ("--experimental-features", 1),
        ("--system", 1),
        ("--max-jobs", 1),
        ("-j", 1),
        ("--cores", 1),
        ("--accept-flake-config", 0),
        ("--no-accept-flake-config", 0),
        ("--verbose", 0),
        ("--quiet", 0),
        ("--debug", 0),
        ("-L", 0),
        ("--print-build-logs", 0),
        ("--offline", 0),
        ("--refresh", 0),
        ("--impure", 0),
        ("--no-warn-dirty", 0),
        ("-k", 0),
        ("--keep-going", 0),
    ];
    let mut args = line.split(|b| *b == 0).map(String::from_utf8_lossy);
    let program = args.next().unwrap_or_default();
    let program = program.rsplit('/').next().unwrap_or_default().to_owned();
    while let Some(arg) = args.next() {
        if KNOWN.contains(&&*arg) {
            return format!("{program} {arg}");
        }
        // Also repeated and together, such as `-vv` and `-qv`.
        let detail = arg.strip_prefix('-').is_some_and(|letters| {
            !letters.is_empty() && letters.bytes().all(|letter| matches!(letter, b'v' | b'q'))
        });
        // The second one is the word before a command that `jdix mcp` starts.
        let prefix = arg == "nix" || arg == "__jdix-mcp-tool";
        if detail || prefix || (arg.starts_with("--") && arg.contains('=')) {
            continue;
        }
        // After anything else it is not certain what the next one is.
        let Some((_, values)) = OPTIONS.iter().find(|(option, _)| *option == arg) else {
            break;
        };
        for _ in 0..*values {
            args.next();
        }
    }
    program
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn only_holders_of_the_file_are_named() {
        let locks = "1: FLOCK  ADVISORY  WRITE 12 08:02:77 0 EOF\n\
                     1: -> FLOCK  ADVISORY  WRITE 13 08:02:77 0 EOF\n\
                     2: POSIX  ADVISORY  WRITE 14 08:02:77 0 EOF\n\
                     3: FLOCK  ADVISORY  WRITE 0 08:02:77 0 EOF\n\
                     4: FLOCK  ADVISORY  WRITE 15 08:02:177 0 EOF\n\
                     5: FLOCK  ADVISORY  READ 16 00:2a:77 0 EOF\n\n5:\n";
        assert_eq!(holders(locks, 77).collect::<Vec<_>>(), [12, 16]);
    }

    #[test]
    fn a_file_that_is_only_open_is_not_locked() {
        let dir = tempfile::tempdir().unwrap();
        let open = File::open(dir.path()).unwrap();
        let place = Place::of(&open).unwrap();
        assert!(!place.is_locked_by(std::process::id()));
        let held = FileLock::exclusive(open).unwrap();
        assert!(place.is_locked_by(std::process::id()));
        let own = std::process::id();
        let line = |pid| {
            format!(
                "1: FLOCK  ADVISORY  WRITE {pid} 08:02:{} 0 EOF\n",
                place.inode
            )
        };
        // The first process is there, but doesn't have the file.
        let locks = format!("{}{}", line(1), line(own));
        let text = place.holder_in(&locks).unwrap();
        assert!(text.ends_with(&format!("(process {own})")), "{text}");
        assert_eq!(place.holder_in(&line(1)), None);
        let elsewhere = Place {
            mount: "0".into(),
            ..place
        };
        assert!(!elsewhere.is_locked_by(std::process::id()));
        drop(held);
    }

    #[test]
    fn a_command_is_named_without_its_arguments() {
        let line = |args: &[&str]| command(args.join("\0").as_bytes());
        let secret = ["/usr/bin/jdix", "--option", "access-tokens", "x=y", "build"];
        assert_eq!(line(&secret), "jdix build");
        assert_eq!(line(&["jdix", "run", ".#a", "--", "build"]), "jdix run");
        assert_eq!(line(&["jdix", "secret", "--", "build"]), "jdix");
        assert_eq!(line(&["jdix", "secret", "build"]), "jdix");
        assert_eq!(line(&["jdix", "--unknown", "build", "run"]), "jdix");
        let input = ["jdix", "nix", "--override-input", "build", "./dev", "run"];
        assert_eq!(line(&input), "jdix run");
        assert_eq!(line(&["jdix", "-L", "--cores=2", "build"]), "jdix build");
        assert_eq!(line(&["jdix", "-q", "-vv", "-qv", "dev"]), "jdix dev");
        assert_eq!(line(&["jdix", "-", "build"]), "jdix");
        assert_eq!(
            line(&["jdix", "__jdix-mcp-tool", "-q", "build"]),
            "jdix build"
        );
        assert_eq!(line(&[]), "");
    }

    struct Lines(std::cell::RefCell<Vec<String>>);

    impl Reporter for Lines {
        fn progress(&self, message: &str) {
            self.0.borrow_mut().push(message.to_owned());
        }
    }

    #[test]
    fn patience_ends_and_leaves_nothing_locked() {
        let dir = tempfile::tempdir().unwrap();
        let open = || File::open(dir.path()).unwrap();
        let lines = Lines(Vec::new().into());
        let held = FileLock::exclusive(open()).unwrap();
        let start = Instant::now();
        let patience = Patience::new(SHORT * 2, "cleaning up: ", &lines);
        assert!(patience.exclusive(open()).unwrap().is_none());
        assert!((SHORT * 2..SHORT * 20).contains(&start.elapsed()));
        // Nothing is left, so this does not wait.
        assert!(patience.exclusive(open()).unwrap().is_none());
        drop(held);
        // The threads that gave up are still there. They let go.
        let patience = Patience::new(SHORT * 20, "", &lines);
        assert!(patience.exclusive(open()).unwrap().is_some());
        let lines = lines.0.into_inner();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].starts_with("cleaning up: waiting for another jdix"));
    }

    #[test]
    fn a_long_wait_is_said_once() {
        let dir = tempfile::tempdir().unwrap();
        let open = || File::open(dir.path()).unwrap();
        let lines = Lines(Vec::new().into());
        let said = Cell::new(false);
        drop(exclusive(open(), &lines, &said).unwrap());
        for _ in 0..2 {
            let held = FileLock::exclusive(open()).unwrap();
            let (send, receive) = std::sync::mpsc::channel::<()>();
            let thread = std::thread::spawn(move || {
                // Until the test has waited long enough, or fails.
                let _ = receive.recv_timeout(SHORT * 2);
                drop(held);
            });
            drop(exclusive(open(), &lines, &said).unwrap());
            drop(send);
            thread.join().unwrap();
        }
        let lines = lines.0.into_inner();
        let [line] = &lines[..] else {
            panic!("{lines:?}")
        };
        let own = format!("(process {})", std::process::id());
        let said = line.strip_prefix("waiting for another jdix to finish");
        // The system doesn't always tell who it is, see [Place::holder].
        let who = said.unwrap_or_else(|| panic!("{line}"));
        assert!(
            who.is_empty() || who.starts_with(": ") && who.ends_with(&own),
            "{line}"
        );
    }
}
