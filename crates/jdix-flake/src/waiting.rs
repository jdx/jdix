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
            report.progress(&match holder(&file) {
                Some(holder) => format!("waiting for another jdix to finish: {holder}"),
                None => "waiting for another jdix to finish".to_owned(),
            });
        } else {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    FileLock::exclusive(file)
}

/// Who has `file` locked, as far as the system tells.
#[cfg(not(target_os = "linux"))]
fn holder(_: &File) -> Option<String> {
    None
}

#[cfg(target_os = "linux")]
fn holder(file: &File) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata().ok()?;
    let locks = std::fs::read_to_string("/proc/locks").ok()?;
    let pid = holders(&locks, meta.ino()).find(|pid| {
        // The device in the list is not always the one of the files. So look whether
        // the process has this one open.
        let Ok(open) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
            return false;
        };
        open.flatten().any(|entry| {
            std::fs::metadata(entry.path())
                .is_ok_and(|other| (other.dev(), other.ino()) == (meta.dev(), meta.ino()))
        })
    })?;
    let proc = std::path::PathBuf::from(format!("/proc/{pid}"));
    let name = command(&std::fs::read(proc.join("cmdline")).ok()?);
    let place = std::fs::read_link(proc.join("cwd")).ok();
    let place = place.map(|dir| format!(" in {}", dir.display()));
    let text = format!("{name}{} (process {pid})", place.unwrap_or_default());
    Some(jdix_nix_build::printable_text(&text))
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
    const KNOWN: [&str; 16] = [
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
    ];
    let mut args = line.split(|b| *b == 0).map(String::from_utf8_lossy);
    let program = args.next().unwrap_or_default();
    let program = program.rsplit('/').next().unwrap_or_default().to_owned();
    let mut args = args.take_while(|arg| arg != "--");
    match args.find(|arg| KNOWN.contains(&&**arg)) {
        Some(verb) => format!("{program} {verb}"),
        None => program,
    }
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
    fn a_command_is_named_without_its_arguments() {
        let line = |args: &[&str]| command(args.join("\0").as_bytes());
        let secret = ["/usr/bin/jdix", "--option", "access-tokens", "x=y", "build"];
        assert_eq!(line(&secret), "jdix build");
        assert_eq!(line(&["jdix", "run", ".#a", "--", "build"]), "jdix run");
        assert_eq!(line(&["jdix", "secret", "--", "build"]), "jdix");
        assert_eq!(line(&[]), "");
    }

    struct Lines(std::cell::RefCell<Vec<String>>);

    impl Reporter for Lines {
        fn progress(&self, message: &str) {
            self.0.borrow_mut().push(message.to_owned());
        }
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
        assert!(line.starts_with("waiting for another jdix to finish: "));
        assert!(line.ends_with(&own), "{line}");
    }
}
