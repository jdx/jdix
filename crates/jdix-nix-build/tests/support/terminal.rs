//! A test that runs again with a terminal of its own, to see what a builder
//! gets of it.
use rustix::fs::{Mode, OFlags};
use rustix::io::{FdFlags, fcntl_setfd};
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use std::fs::File;
use std::io::Read;
use std::process::Command;

/// Set in the process that has the terminal.
const MARKER: &str = "JDIX_TEST_TERMINAL";

/// What a shell can tell about its descriptors.
#[allow(dead_code)]
pub(crate) const PROBE: &str = r#"
for fd in 0 1 2 3 4 5 6 7 8 9; do
    if test -t $fd; then echo "terminal at $fd" >&2; fi
done
if read -r line; then echo "input: $line" >&2; fi
echo probed-stdout
echo probed-stderr >&2
"#;

/// Run the calling test again with a new terminal as its input and output, and
/// return what that showed. None in that process: it runs the test's body.
pub(crate) fn rerun() -> Option<String> {
    if std::env::var_os(MARKER).is_some() {
        return None;
    }
    let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
    // Not every system can open it like this.
    fcntl_setfd(&master, FdFlags::CLOEXEC).unwrap();
    grantpt(&master).unwrap();
    unlockpt(&master).unwrap();
    let terminal = ptsname(&master, Vec::new()).unwrap();
    let flags = OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC;
    let terminal = rustix::fs::open(&*terminal, flags, Mode::empty()).unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .env(MARKER, "1")
        .args(["--exact", "--include-ignored", "--test-threads=1"])
        .arg(std::thread::current().name().unwrap())
        .stdin(terminal.try_clone().unwrap())
        .stdout(terminal.try_clone().unwrap())
        .stderr(terminal);
    let mut child = command.spawn().unwrap();
    // Ours, so that reading ends with the child's.
    drop(command);
    let mut master = File::from(master);
    let mut shown = Vec::new();
    // Linux reports the end as an error.
    let _ = master.read_to_end(&mut shown);
    let shown = String::from_utf8(shown).unwrap().replace("\r\n", "\n");
    assert!(child.wait().unwrap().success(), "{shown}");
    assert!(shown.contains("1 passed"), "{shown}");
    Some(shown)
}

/// Check what [PROBE] or [compile_probe] printed `times` times.
pub(crate) fn check(shown: &str, times: usize) {
    for text in ["terminal at", "input:"] {
        assert!(!shown.contains(text), "{shown}");
    }
    for text in ["probed-stdout\n", "probed-stderr\n"] {
        assert_eq!(shown.matches(text).count(), times, "{shown}");
    }
}

/// [PROBE] as a static program, which then creates the directory that its last
/// argument names. False without a compiler that can do that.
#[cfg(target_os = "linux")]
#[allow(dead_code)]
pub(crate) fn compile_probe(to: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let source = to.with_extension("c");
    std::fs::write(
        &source,
        r#"
        #include <fcntl.h>
        #include <stdio.h>
        #include <sys/stat.h>
        #include <unistd.h>
        int main(int argc, char **argv) {
            char byte;
            for (int fd = 0; fd < 1024; fd++)
                if (isatty(fd)) dprintf(2, "terminal at %d\n", fd);
            if (open("/dev/tty", O_RDONLY) >= 0) dprintf(2, "terminal at /dev/tty\n");
            if (access("/dev/console", F_OK) == 0) dprintf(2, "terminal at /dev/console\n");
            if (read(0, &byte, 1) > 0) dprintf(2, "input: %c\n", byte);
            dprintf(1, "probed-stdout\n");
            dprintf(2, "probed-stderr\n");
            return mkdir(argv[argc - 1], 0755) != 0;
        }
        "#,
    )
    .unwrap();
    let status = Command::new("cc")
        .args(["-static", "-O2", "-o"])
        .args([to, &source])
        .status();
    std::fs::remove_file(source).unwrap();
    if !status.is_ok_and(|status| status.success()) {
        eprintln!("skipped: no compiler for a static program");
        return false;
    }
    std::fs::set_permissions(to, std::fs::Permissions::from_mode(0o555)).unwrap();
    true
}
