//! Mounts for a closure with many store paths.
//!
//! Bubblewrap refuses more than [MAX_ARGUMENTS] arguments, and every store
//! path takes three. It also gets slow long before that, as it reads all
//! mounts again after each one it makes. For a larger closure a first,
//! short-lived Bubblewrap makes a private copy of the host's mounts, and
//! `mount` adds the closure's objects there, read-only. The build's own
//! Bubblewrap then starts inside that copy and binds the directory holding the
//! objects with one argument. It creates the same namespaces and root as for a
//! small closure. In a build every mount is the same, in the same order.
//! Shells and programs show one difference in `/proc/self/mountinfo`: their
//! `/nix/store` is a read-only mount of its own instead of a directory on the
//! read-only root. So only builds take this way for its speed.
//!
//! The host's own mounts never change, and the kernel drops the copy with the
//! last process or descriptor using it.

use super::network::{Network, NetworkHelper};
use super::{
    BuildError, SandboxError, SandboxHint, devices, diagnostic, launcher_path, shell,
    watch::become_program,
};
use command_fds::FdMapping;
use jdix_core::host_program::{HostProgram, refusals};
use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Seek, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

pub(super) const NSENTER: HostProgram =
    HostProgram::new("/usr/bin/nsenter", "/run/current-system/sw/bin/nsenter");
/// On NixOS this is not the setuid one of `/run/wrappers/bin`.
pub(super) const MOUNT: HostProgram =
    HostProgram::new("/bin/mount", "/run/current-system/sw/bin/mount");

/// How to get both.
pub(super) const INSTALL: &str =
    "install the package util-linux (on Debian, Ubuntu and Alpine also the package mount)";

/// The directory of a [View] without one on the host. No sandbox mounts the
/// host's `/sys`, so the copy can put an empty tmpfs there.
pub(super) const SCRATCH: &str = "/sys";

/// Descriptors of the namespaces while the launcher enters them. A shell
/// closes them again before Bubblewrap starts, and a POSIX shell only has
/// to accept one digit there.
const USER_FD: i32 = 8;
const MOUNT_FD: i32 = 9;
const NET_FD: i32 = 4;

/// A view is only a faster way if each limit on namespaces is at least this.
/// It needs a few more of them than Bubblewrap alone, and the kernel frees
/// them late, so near a low limit the build itself could no longer start.
const SPARE_NAMESPACES: u64 = 1000;

/// Whether the host has the programs that prepare a view.
pub(super) fn check_programs() -> Result<(), String> {
    let programs = [NSENTER, MOUNT];
    let mut missing = programs.map(|program| program.path()).to_vec();
    missing.retain(|program| !Path::new(program).exists());
    match missing.join(" and ") {
        missing if missing.is_empty() => Ok(()),
        missing => Err(format!(
            "{INSTALL}, as this host has no {missing}{}",
            refusals(&programs)
        )),
    }
}

/// Whether every limit on the namespaces of a sandbox leaves room for a view,
/// with `read` for the files of namespaces(7). A limit that can't be read
/// counts as too low. One set in an outer user namespace doesn't show here.
pub(super) fn namespaces_to_spare(read: impl Fn(&str) -> Option<String>) -> bool {
    ["user", "mnt", "pid", "net", "ipc", "uts", "cgroup"]
        .iter()
        .all(|kind| {
            read(&format!("/proc/sys/user/max_{kind}_namespaces"))
                .and_then(|limit| limit.trim().parse::<u64>().ok())
                .is_some_and(|limit| limit >= SPARE_NAMESPACES)
        })
}

/// The namespaces holding a closure's mounts.
pub(super) struct View {
    user: File,
    mounts: File,
    network: Option<File>,
}

impl View {
    /// Like [Self::new], in a network namespace that `helper` connects.
    pub(super) fn networked(
        directory: &Path,
        objects: &[(&str, &Path)],
        helper: &NetworkHelper,
        servers: &[String],
    ) -> Result<(Self, Network), BuildError> {
        let (view, holder) = Self::prepare(Some(directory), objects, true)?;
        Ok((view, helper.connect(holder, servers)?))
    }

    /// Mount each object read-only under its name in `directory`, or in
    /// [SCRATCH]. Mount points and links there are what Bubblewrap would
    /// create.
    pub(super) fn new(
        directory: Option<&Path>,
        objects: &[(&str, &Path)],
    ) -> Result<Self, BuildError> {
        Ok(Self::prepare(directory, objects, false)?.0)
    }

    /// The namespaces of `holder`, with its network if that is its own.
    pub(super) fn of(holder: &Holder, network: bool) -> io::Result<Self> {
        let open = |entry| File::open(holder.proc(entry));
        Ok(Self {
            user: open("ns/user")?,
            mounts: open("ns/mnt")?,
            network: network.then(|| open("ns/net")).transpose()?,
        })
    }

    pub(super) fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            user: self.user.try_clone()?,
            mounts: self.mounts.try_clone()?,
            network: self.network.as_ref().map(File::try_clone).transpose()?,
        })
    }

    /// The view, and the process that so far keeps its namespaces.
    fn prepare(
        directory: Option<&Path>,
        objects: &[(&str, &Path)],
        network: bool,
    ) -> Result<(Self, Holder), BuildError> {
        let count = objects.len();
        check_mount_limit(count)?;
        let fail = |message: &str| {
            let message = format!("could not mount {count} store paths: {message}");
            BuildError::from(SandboxError::Setup {
                hint: SandboxHint::for_failure(&message),
                message,
            })
        };
        if shell().is_none() {
            let paths = super::SHELLS.map(|shell| shell[0]).join(", ");
            return Err(fail(&format!("this host has no shell ({paths})")));
        }
        check_programs().map_err(|error| SandboxError::Setup {
            hint: SandboxHint::Unknown,
            message: format!("could not mount {count} store paths: {error}"),
        })?;
        if let Some((mount, object)) = mount_below(objects)? {
            return Err(fail(&format!(
                "{} is mounted below {}, which only a small closure can show",
                mount.display(),
                object.display()
            )));
        }
        let holder = Holder::start(directory.is_none(), network).map_err(|error| fail(&error))?;
        if devices::wanted() {
            devices::mount(&holder)?;
        }
        holder.check_nesting()?.map_err(|error| fail(&error))?;
        let directory = match directory {
            Some(directory) => fs::canonicalize(directory)?,
            None => SCRATCH.into(),
        };
        let mut created = Vec::new();
        let filled = Self::fill(&holder, &directory, objects, &mut created);
        let view = filled.and_then(|failure| match failure {
            Some(message) => Err(fail(&message)),
            None => Ok(Self::of(&holder, network)?),
        });
        let error = match view {
            Ok(view) => return Ok((view, holder)),
            Err(error) => error,
        };
        // The caller may start Bubblewrap without a view, which then
        // finds the directory as it was. On the host nothing is mounted
        // there, and only empty directories can be removed.
        drop(holder);
        for path in created {
            let _ = fs::remove_dir(&path).or_else(|_| fs::remove_file(&path));
        }
        Err(error)
    }

    /// Mount the objects in `directory`, or say why that failed. `created`
    /// gets the paths that this makes there.
    fn fill(
        holder: &Holder,
        directory: &Path,
        objects: &[(&str, &Path)],
        created: &mut Vec<PathBuf>,
    ) -> Result<Option<String>, BuildError> {
        // The same directory, as seen in the copy.
        let inside = holder
            .proc("root")
            .join(directory.strip_prefix("/").unwrap_or(directory));
        let mut table = Vec::new();
        let mut expected = BTreeSet::new();
        for &(name, source) in objects {
            let target = inside.join(name);
            let meta = source.symlink_metadata()?;
            if meta.is_symlink() {
                std::os::unix::fs::symlink(fs::read_link(source)?, target)?;
                created.push(directory.join(name));
                continue;
            }
            // Bubblewrap gives its mount points these modes under any umask.
            let mode = if meta.is_dir() {
                fs::create_dir(&target)?;
                0o755
            } else {
                File::create_new(&target)?;
                0o444
            };
            created.push(directory.join(name));
            fs::set_permissions(&target, fs::Permissions::from_mode(mode))?;
            let target = directory.join(name);
            table.extend(escape(std::path::absolute(source)?.as_os_str()));
            table.push(b' ');
            table.extend(escape(target.as_os_str()));
            table.extend(b" none bind,ro,nosuid,nodev 0 0\n");
            expected.insert(target);
        }
        let output = holder.mount(&table)?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Ok(Some(diagnostic(&stderr, "mount failed")));
        }
        // Never start a build with a missing mount or one that allows more.
        for line in fs::read(holder.proc("mountinfo"))?.split(|byte| *byte == b'\n') {
            let mut fields = line.split(|byte| *byte == b' ').skip(4);
            if let (Some(target), Some(options)) = (fields.next(), fields.next())
                && [b"ro".as_slice(), b"nosuid", b"nodev"]
                    .iter()
                    .all(|option| options.split(|byte| *byte == b',').any(|o| o == *option))
            {
                expected.remove(&unescape(target));
            }
        }
        if let Some(path) = expected.first() {
            return Ok(Some(format!(
                "{} is not mounted read-only, nosuid and nodev",
                path.display()
            )));
        }
        Ok(None)
    }

    /// A command that enters the namespaces and then executes `program` in
    /// the same process. It needs [Self::mappings]. The shell may export
    /// variables of its own, so Bubblewrap must clear the environment.
    /// With `network`, that of [Self::networked].
    pub(super) fn command(program: &[impl AsRef<OsStr>], network: bool) -> Command {
        let mut command = Command::new(NSENTER.path());
        command
            .arg(format!("--user=/proc/self/fd/{USER_FD}"))
            .arg(format!("--mount=/proc/self/fd/{MOUNT_FD}"));
        let mut closed = format!("{USER_FD}<&- {MOUNT_FD}<&-");
        if network {
            command.arg(format!("--net=/proc/self/fd/{NET_FD}"));
            closed.push_str(&format!(" {NET_FD}<&-"));
        }
        command
            .args(["--preserve-credentials", "--"])
            // Without a shell, [Self::prepare] fails before this is started.
            .args(shell().unwrap_or(super::SHELLS[0]))
            .arg("-c")
            .arg(devices::reopen("/dev/null") + &become_program(&closed))
            .arg("sh")
            .args(program);
        command
    }

    /// Whether a command with `mappings` starts in a view.
    pub(super) fn is_in(mappings: &[FdMapping]) -> bool {
        mappings.iter().any(|mapping| mapping.child_fd == MOUNT_FD)
    }

    pub(super) fn mappings(self) -> impl Iterator<Item = FdMapping> {
        [(self.user, USER_FD), (self.mounts, MOUNT_FD)]
            .into_iter()
            .chain(self.network.map(|file| (file, NET_FD)))
            .map(|(file, child_fd)| FdMapping {
                parent_fd: file.into(),
                child_fd,
            })
    }
}

/// A process that keeps the namespaces alive while they are prepared.
pub(super) struct Holder {
    child: Child,
    pid: u32,
}

impl Holder {
    pub(super) fn start(scratch: bool, network: bool) -> Result<Self, String> {
        let mut command = Command::new(launcher_path());
        // Root there is this user, which lets `mount` work and gives no
        // rights over the host.
        command.args(["--die-with-parent", "--unshare-user", "--uid", "0"]);
        command.args(["--gid", "0", "--dev-bind", "/", "/"]);
        if network {
            command.arg("--unshare-net");
        }
        if scratch {
            command.args(["--tmpfs", SCRATCH]);
        }
        let shell = shell().ok_or("this host has no shell")?;
        command.arg("--").args(shell);
        command.args(["-c", "echo $$; read -r _"]);
        command
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        agent_bridle_fdguard::deny_inherited_fds(&mut command);
        let child = command.spawn().map_err(|error| error.to_string())?;
        let mut holder = Self { child, pid: 0 };
        let mut line = String::new();
        if let Some(stdout) = holder.child.stdout.take() {
            // An error leaves the line empty.
            let _ = BufReader::new(stdout).read_line(&mut line);
        }
        if let Ok(pid) = line.trim_end().parse() {
            holder.pid = pid;
            return Ok(holder);
        }
        let mut stderr = Vec::new();
        if let Some(mut pipe) = holder.child.stderr.take() {
            let _ = io::copy(&mut pipe, &mut stderr);
        }
        let stderr = String::from_utf8_lossy(&stderr);
        Err(diagnostic(&stderr, "bwrap printed no process ID"))
    }

    pub(super) fn proc(&self, entry: &str) -> PathBuf {
        PathBuf::from(format!("/proc/{}/{entry}", self.pid))
    }

    /// `program` in the namespaces, as root there.
    pub(super) fn enter(&self, program: &str) -> Command {
        self.enter_namespaces(&[("--user=", "ns/user"), ("--mount=", "ns/mnt")], program)
    }

    /// `program` in the network of a holder that has its own, with the right
    /// to change that network.
    pub(super) fn enter_network(&self, program: &str) -> Command {
        self.enter_namespaces(&[("--user=", "ns/user"), ("--net=", "ns/net")], program)
    }

    fn enter_namespaces(&self, namespaces: &[(&str, &str)], program: &str) -> Command {
        let mut command = Command::new(NSENTER.path());
        for (option, entry) in namespaces {
            let mut option = OsString::from(option);
            option.push(self.proc(entry));
            command.arg(option);
        }
        command
            .args(["--preserve-credentials", "--", program])
            .env_clear()
            .stdin(Stdio::null());
        agent_bridle_fdguard::deny_inherited_fds(&mut command);
        command
    }

    /// Whether the build's Bubblewrap can create its namespaces in here: it
    /// needs one more level than for a small closure. The inner error is
    /// Bubblewrap's.
    pub(super) fn check_nesting(&self) -> io::Result<Result<(), String>> {
        let output = self
            .enter(launcher_path())
            .args(super::ISOLATION)
            .args(["--ro-bind", "/", "/", "--"])
            .args(shell().unwrap_or(super::SHELLS[0]))
            .args(["-c", ":"])
            .output()?;
        Ok(if output.status.success() {
            Ok(())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let error = diagnostic(&stderr, "bwrap failed");
            Err(format!("a sandbox inside another namespace: {error}"))
        })
    }

    /// Mount the entries of `table`, in the format of fstab(5).
    fn mount(&self, table: &[u8]) -> io::Result<std::process::Output> {
        let fd = rustix::fs::memfd_create(c"jdix-mounts", rustix::fs::MemfdFlags::CLOEXEC)?;
        let mut file = File::from(fd);
        file.write_all(table)?;
        file.rewind()?;
        // Without --no-canonicalize, `mount` compares every entry with all
        // earlier ones. --no-mtab keeps it from writing state to /run/mount.
        self.enter(MOUNT.path())
            .args(["--all", "--no-canonicalize", "--no-mtab"])
            .args(["--fstab", "/proc/self/fd/0"])
            .stdin(file)
            .output()
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        // The shell reads the end of its input and exits.
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}

/// A host mount below one of the objects, with that object. The copy can't
/// bind such an object without what is mounted there.
fn mount_below(objects: &[(&str, &Path)]) -> io::Result<Option<(PathBuf, PathBuf)>> {
    let mut sources = BTreeSet::new();
    for (_, source) in objects {
        if !source.is_symlink() {
            sources.insert(fs::canonicalize(source)?);
        }
    }
    let table = fs::read("/proc/self/mountinfo")?;
    Ok(mount_points(&table).find_map(|mount| {
        let object = mount
            .ancestors()
            .skip(1)
            .find(|dir| sources.contains(*dir))?;
        Some((mount.clone(), object.to_owned()))
    }))
}

/// The mount points in a table in the format of proc_pid_mountinfo(5).
fn mount_points(table: &[u8]) -> impl Iterator<Item = PathBuf> {
    table
        .split(|byte| *byte == b'\n')
        .filter_map(|line| line.split(|byte| *byte == b' ').nth(4))
        .map(unescape)
}

/// Refuse a closure that would exceed the kernel's mounts per namespace.
/// Bubblewrap's namespace briefly holds the host's mounts and the objects
/// twice.
fn check_mount_limit(count: usize) -> Result<(), BuildError> {
    let read = |path| fs::read_to_string(path).unwrap_or_default();
    let host = read("/proc/self/mountinfo").lines().count();
    let Ok(limit) = read("/proc/sys/fs/mount-max").trim().parse::<usize>() else {
        return Ok(());
    };
    let most = (limit / 2).saturating_sub(host + 32);
    if count > most {
        return Err(BuildError::Unsupported(format!(
            "a closure of {count} store paths: this host can mount at most {most} in a sandbox \
             (fs.mount-max is {limit})"
        )));
    }
    Ok(())
}

/// A field of fstab(5), which writes separators as octal escapes.
fn escape(text: &OsStr) -> Vec<u8> {
    let mut field = Vec::with_capacity(text.len());
    for byte in text.as_bytes() {
        match byte {
            b' ' | b'\t' | b'\n' | b'\\' | b'#' => field.extend(format!("\\{byte:03o}").bytes()),
            _ => field.push(*byte),
        }
    }
    field
}

/// A path in proc_pid_mountinfo(5), which uses the same escapes.
fn unescape(field: &[u8]) -> PathBuf {
    let mut path = Vec::with_capacity(field.len());
    let mut rest = field;
    while let Some((byte, tail)) = rest.split_first() {
        let octal = (*byte == b'\\')
            .then(|| tail.get(..3))
            .flatten()
            .and_then(|digits| std::str::from_utf8(digits).ok())
            .and_then(|digits| u8::from_str_radix(digits, 8).ok());
        path.push(octal.unwrap_or(*byte));
        rest = if octal.is_some() { &tail[3..] } else { tail };
    }
    OsString::from_vec(path).into()
}

#[cfg(test)]
mod tests {
    use super::super::{
        MAX_ARGUMENTS, VIEW_PATHS, Workspace, check_arguments, program_command,
        tests::{
            FORCED, OpenFiles, bubblewrap_arguments, shell_data, shell_runs_in_fixtures, starter,
            store_plan,
        },
    };
    use super::*;
    use crate::{DevShellLibraries, LocalObject, StorePlan};
    use jdix_store::source::{LargeSource, nar_from_files, nar_hash};
    use std::os::unix::fs::MetadataExt;

    const FILE: &str = "cccccccccccccccccccccccccccccccc-file";
    const LINK: &str = "dddddddddddddddddddddddddddddddd-link";
    const SECRET: &str = "ssssssssssssssssssssssssssssssss-undeclared";

    fn name(index: usize) -> String {
        format!("{index:032}-dir")
    }

    /// Everything of the sandbox a builder can see that could differ. The
    /// shell lists the processes itself, as a list from a program can have the
    /// others of its pipeline or not.
    fn probe() -> String {
        format!(
            r#"cd /nix/store || exit 9
            ls -a | sort | grep -v '[0-9]-dir$'; ls | grep -c '[0-9]-dir$'
            stat -c '%n %F %a %u:%g %s' {FILE} {LINK} /nix /; stat -c '%F %a %u:%g' . {first}
            cat {first}/text {FILE} {LINK}/text; echo
            ls -d {SECRET}; cat {SECRET}/text
            echo x > {first}/text; echo x > {FILE}; touch {first}/new; rm {first}/text
            rmdir {first}; mv {FILE} moved; chmod 700 {first}
            grep -c ' /nix/store/[^ ]* ro,nosuid,nodev' /proc/self/mountinfo
            grep ' /nix/store/' /proc/self/mountinfo | grep -vc ' ro,'
            ls /; id -u; id -g; cat /proc/self/uid_map /proc/self/gid_map
            grep Cap /proc/self/status; ls /proc/self/fd
            for process in /proc/[0-9]*; do echo $process; done
            env | sort; head -c 0 /sys/kernel/mm"#,
            first = name(0),
        )
    }

    /// `count` objects in a store that also holds an undeclared one.
    fn plan(host: &Path, count: usize) -> StorePlan {
        let mut plan = store_plan("unused");
        plan.closure.clear();
        // The separators need escapes in fstab(5).
        let store = host.join("a store\t#\\1");
        for name in (0..count - 2).map(name).chain([SECRET.to_owned()]) {
            fs::create_dir_all(store.join(&name)).unwrap();
            if name == self::name(0) || name == SECRET {
                fs::write(store.join(&name).join("text"), &name).unwrap();
            }
        }
        fs::write(store.join(FILE), "file").unwrap();
        let _ = fs::remove_file(store.join(LINK));
        std::os::unix::fs::symlink(name(0), store.join(LINK)).unwrap();
        for name in (0..count - 2)
            .map(name)
            .chain([FILE.to_owned(), LINK.to_owned()])
        {
            let object = LocalObject {
                store_path: format!("/nix/store/{name}"),
                nar_hash: String::new(),
                path: store.join(&name),
                references: Default::default(),
            };
            plan.closure.insert(name, object);
        }
        plan.sandbox_paths = ["/usr", "/bin", "/lib", "/lib64"]
            .into_iter()
            .filter(|path| Path::new(path).exists())
            .map(|path| (path.into(), path.into()))
            .collect();
        plan.builder = "/bin/sh".into();
        plan.args = vec!["-c".into(), probe()];
        plan.env = [("PATH".to_owned(), "/usr/bin:/bin".to_owned())].into();
        plan
    }

    /// The most objects of [plan] that Bubblewrap mounts one by one.
    fn limit() -> usize {
        let host = tempfile::tempdir().unwrap();
        let path = host.path();
        let small = plan(path, 2).isolate(path, path, path).unwrap();
        2 + (MAX_ARGUMENTS - bubblewrap_arguments(&small).len()) / 3
    }

    fn output(mut command: Command) -> (String, String) {
        let output = command.stdin(Stdio::null()).output().unwrap();
        (
            String::from_utf8(output.stdout).unwrap(),
            String::from_utf8(output.stderr).unwrap(),
        )
    }

    fn unavailable() -> bool {
        let unavailable = crate::check_sandbox().is_err()
            || !Path::new(NSENTER.path()).exists()
            || !shell_runs_in_fixtures();
        if unavailable {
            eprintln!("skipped: no sandbox here");
        }
        unavailable
    }

    #[test]
    fn what_prepares_a_view_gets_no_file_that_jdix_has_open() {
        if unavailable() || !crate::test_support::alone() {
            return;
        }
        for network in [false, true] {
            let mut open = OpenFiles::new();
            let holder = Holder::start(false, network).unwrap();
            assert!(open.only_here(60), "the holder has the file");
            let mut open = OpenFiles::new();
            let mut command = if network {
                holder.enter_network("/bin/sleep")
            } else {
                holder.enter("/bin/sleep")
            };
            let mut child = command.arg("300").spawn().unwrap();
            let alone = open.only_here(60);
            // It didn't just end, which would also close the file.
            let ended = child.try_wait().unwrap();
            child.kill().unwrap();
            child.wait().unwrap();
            assert!(ended.is_none(), "{ended:?}");
            assert!(alone, "a program in the holder's namespaces has the file");
        }
    }

    /// The mounts in `table` at or below `dir`. Other programs mount and
    /// unmount elsewhere at any time, so tests can't compare whole tables.
    fn mounts_within(table: &[u8], dir: &Path) -> Vec<PathBuf> {
        mount_points(table)
            .filter(|mount| mount.starts_with(dir))
            .collect()
    }

    #[test]
    fn only_mounts_within_a_directory_count_as_left_behind() {
        let table = br"22 1 0:20 / / rw - ext4 /dev/sda rw
23 22 0:21 / /tmp rw shared:1 - tmpfs tmpfs rw
24 23 0:22 / /tmp/a\040b\134c rw - tmpfs tmpfs rw
25 24 0:23 /x /tmp/a\040b\134c/store/d ro - ext4 /dev/sda rw
26 23 0:24 / /tmp/a\040b\134cd rw - overlay overlay rw
27 22 0:4 net:[1] /run/docker/netns/1 rw - nsfs nsfs rw
";
        let dir = Path::new(r"/tmp/a b\c");
        assert_eq!(
            mounts_within(table, dir),
            [dir.to_owned(), dir.join("store/d")]
        );
        assert!(mounts_within(table, &dir.join("build")).is_empty());
    }

    #[test]
    fn a_closure_beyond_the_argument_limit_looks_the_same_to_its_builder() {
        if unavailable() {
            return;
        }
        let most = limit();
        let run = |count: usize| {
            let host = tempfile::tempdir().unwrap();
            let dirs = ["store", "build", "etc"].map(|dir| host.path().join(dir));
            for dir in &dirs {
                fs::create_dir(dir).unwrap();
            }
            let [store, build, etc] = &dirs;
            StorePlan::write_etc(etc).unwrap();
            let plan = plan(host.path(), count);
            FORCED.set(Some(false));
            let mut command = plan.isolate(store, build, etc).unwrap();
            let direct = starter(&command) == launcher_path();
            assert_eq!(direct, count <= most, "{count} of at most {most} paths");
            let output = command.stdin(Stdio::null()).output().unwrap();
            let [stdout, stderr] = [output.stdout, output.stderr]
                .map(|text| String::from_utf8_lossy(&text).into_owned());
            // All that a failure needs to show its cause.
            let seen = format!(
                "{count} of at most {most} paths, {}\nstdout:\n{stdout}\nstderr:\n{stderr}",
                output.status
            );
            // Nothing is mounted on the host, and only the empty mount
            // points that Bubblewrap also leaves remain. The kernel shows
            // paths without symbolic links.
            let table = fs::read("/proc/self/mountinfo").unwrap();
            let left = mounts_within(&table, &fs::canonicalize(host.path()).unwrap());
            assert!(left.is_empty(), "{left:?}\n{seen}");
            assert_eq!(fs::read_dir(store).unwrap().count(), count, "{seen}");
            let first = store.join(name(0));
            assert_eq!(fs::read_dir(first).unwrap().count(), 0, "{seen}");
            assert_eq!(fs::read(store.join(FILE)).unwrap(), b"", "{seen}");
            // The objects are untouched.
            let object = &plan.closure[&name(0)].path;
            let text = fs::read_to_string(object.join("text")).unwrap();
            assert_eq!(text, name(0), "{seen}");
            assert_eq!(fs::read_dir(object).unwrap().count(), 1, "{seen}");
            let count = |number: usize| format!("\n{number}\n");
            assert!(stdout.contains(&count(plan.closure.len() - 2)), "{seen}");
            assert!(stdout.contains(&count(plan.closure.len() - 1)), "{seen}");
            assert!(!stdout.contains(SECRET), "{seen}");
            let refused = stderr.matches("Read-only file system").count();
            assert_eq!(refused, 5, "{seen}");
            assert_eq!(stderr.matches(SECRET).count(), 2, "{seen}");
            let stdout = stdout
                .replace(&count(plan.closure.len() - 2), "\nDIRS\n")
                .replace(&count(plan.closure.len() - 1), "\nMOUNTS\n");
            (output.status, stdout, stderr)
        };
        let (below, above) = std::thread::scope(|scope| {
            let below = scope.spawn(|| run(most));
            (below.join().unwrap(), run(most + 1))
        });
        assert_eq!(below, above);
    }

    /// The private directories of one build in `host`.
    fn build_dirs(host: &Path, name: &str) -> [PathBuf; 3] {
        let dirs = ["store", "build", "etc"].map(|dir| host.join(name).join(dir));
        for dir in &dirs {
            fs::create_dir_all(dir).unwrap();
        }
        StorePlan::write_etc(&dirs[2]).unwrap();
        dirs
    }

    #[test]
    fn both_ways_make_the_same_sandbox_for_a_build() {
        if unavailable() {
            return;
        }
        // All that `/proc` shows of the command and of PID 1. The numbers of
        // mounts, devices and pipes differ from one start to the next.
        let script = r#"
            for p in self 1; do
            sed -E 's/^[0-9]+ [0-9]+ 0:[0-9]+/N/; s/^[0-9]+ [0-9]+/N/' /proc/$p/mountinfo
            grep -Ev 'ctxt|^Vm|^Rss|^Cpus|^Mems|^SigQ' /proc/$p/status
            cat /proc/$p/limits /proc/$p/uid_map /proc/$p/gid_map /proc/$p/setgroups \
                /proc/$p/oom_score_adj /proc/$p/cgroup /proc/$p/attr/current
            tr '\0' '\n' </proc/$p/environ; echo
            ls /proc/$p/fd
            for f in cwd root exe; do readlink /proc/$p/$f; done
            done
            for f in 0 1 2; do readlink /proc/1/fd/$f | sed 's/:.*//'; done
            for n in cgroup ipc mnt net pid user uts; do
            [ /proc/self/ns/$n -ef /proc/1/ns/$n ] && echo $n; done
            stat -c '%n %F %a %u:%g %h %s' / /tmp /build /nix /nix/store /nix/store/*
            stat -f -c '%n %T' / /tmp /build /nix/store; df --output=target /nix/store /nix/store/*
            echo x > /nix/store/written; touch /nix/store/*/new; ls /nix/store | wc -l
            exit 7"#;
        for count in [10, VIEW_PATHS, 700] {
            let host = tempfile::tempdir().unwrap();
            let mut plan = plan(host.path(), count);
            plan.args = vec!["-c".into(), script.into()];
            let run = |view: bool| {
                let name = if view { "view" } else { "bwrap" };
                let [store, build, etc] = build_dirs(host.path(), name);
                FORCED.set(Some(view));
                let mut command = plan.isolate(&store, &build, &etc).unwrap();
                assert_eq!(starter(&command) == NSENTER.path(), view);
                let output = command.stdin(Stdio::null()).output().unwrap();
                assert_eq!(output.status.code(), Some(7), "{output:?}");
                let own = format!("{}/", host.path().join(name).display());
                let text = [output.stdout, output.stderr]
                    .map(|text| String::from_utf8(text).unwrap().replace(&own, ""));
                let mut left: Vec<_> = fs::read_dir(&store)
                    .unwrap()
                    .map(|entry| entry.unwrap())
                    .map(|entry| (entry.file_name(), entry.metadata().unwrap().mode()))
                    .collect();
                left.sort();
                (text, left)
            };
            let (direct, view) = (run(false), run(true));
            let mounts = direct.0[0].matches(" /nix/store/").count();
            assert!(mounts >= 2 * (count - 1), "{}", direct.0[0]);
            assert!(!direct.0[0].contains(SECRET));
            for (direct, view) in direct.0.iter().zip(&view.0) {
                for (direct, view) in direct.lines().zip(view.lines()) {
                    assert_eq!(direct, view, "{count}");
                }
            }
            for (direct, view) in direct.1.iter().zip(&view.1) {
                assert_eq!(direct, view, "{count}");
            }
            assert!(direct == view, "{count}");
        }
    }

    #[test]
    fn only_builds_with_many_paths_take_a_view_by_choice() {
        if unavailable() {
            return;
        }
        let host = tempfile::tempdir().unwrap();
        for (count, starts) in [
            (VIEW_PATHS - 1, launcher_path()),
            (VIEW_PATHS, NSENTER.path()),
        ] {
            let mut plan = plan(host.path(), count);
            let [store, build, etc] = build_dirs(host.path(), &count.to_string());
            let command = plan.isolate(&store, &build, &etc).unwrap();
            assert_eq!(starter(&command), starts, "{count}");
            // Here a view would show one more mount.
            let (shell, _) = plan
                .dev_command(&etc, None, Default::default(), None, 1)
                .unwrap();
            assert_eq!(starter(&shell), launcher_path());
            let objects: Vec<_> = std::mem::take(&mut plan.closure).into_values().collect();
            let program = program_command(Path::new("/x"), &objects, &["x"]).unwrap();
            assert_eq!(starter(&program), launcher_path());
        }
    }

    #[test]
    fn every_namespace_limit_must_leave_room_for_a_view() {
        let spare = |kind: &str, limit: Option<&str>| {
            namespaces_to_spare(|path| {
                if path == format!("/proc/sys/user/max_{kind}_namespaces") {
                    limit.map(str::to_owned)
                } else {
                    Some("1000\n".into())
                }
            })
        };
        for kind in ["user", "mnt", "pid", "net", "ipc", "uts", "cgroup"] {
            for limit in ["1000\n", "2147483647\n"] {
                assert!(spare(kind, Some(limit)), "{kind} {limit}");
            }
            for limit in [None, Some(""), Some("x\n"), Some("0\n"), Some("999\n")] {
                assert!(!spare(kind, limit), "{kind} {limit:?}");
            }
        }
    }

    const EXPECTED: &str = "JDIX_TEST_EXPECTED_STARTER";

    #[test]
    #[ignore = "a helper process of the test below"]
    fn builds_under_a_namespace_limit() {
        let Ok(expected) = std::env::var(EXPECTED) else {
            return;
        };
        let host = tempfile::tempdir().unwrap();
        let mut plan = plan(host.path(), VIEW_PATHS);
        plan.args = vec!["-c".into(), "echo ran".into()];
        for build in 0..5 {
            let [store, build, etc] = build_dirs(host.path(), &build.to_string());
            let command = plan.isolate(&store, &build, &etc).unwrap();
            assert_eq!(starter(&command), expected);
            assert_eq!(output(command), ("ran\n".into(), String::new()));
        }
    }

    #[test]
    fn only_a_high_namespace_limit_lets_a_build_take_a_view() {
        if unavailable() {
            return;
        }
        for (limit, starts) in [
            (SPARE_NAMESPACES - 1, launcher_path()),
            (SPARE_NAMESPACES, NSENTER.path()),
        ] {
            // The limit only holds in the namespaces of this holder.
            let holder = Holder::start(true, false).unwrap();
            let run = holder
                .enter("/bin/sh")
                .args(["-c", "echo $1 >/proc/sys/user/max_user_namespaces; exec \"$2\" --exact --ignored sandbox::bwrap::view::tests::builds_under_a_namespace_limit"])
                .args(["sh", &limit.to_string()])
                .arg(std::env::current_exe().unwrap())
                .env(EXPECTED, starts)
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&run.stdout);
            assert!(run.status.success(), "{limit}: {run:?}");
            assert!(stdout.contains("1 passed"), "{limit}: {stdout}");
        }
    }

    /// The modes a builder sees with Nix 2.36.0. `/opt/tool` stands for the
    /// parent of any sandbox path, such as `/bin`.
    const MODES: &str = "\
/ 750
/nix 755
/nix/store 1775
/build 700
/tmp 1777
/etc 555
/etc/passwd 644
/etc/group 644
/etc/hosts 644
/dev 755
/dev/shm 1777
/opt 755
/opt/tool 755
";
    /// The modes that Bubblewrap before 0.5.0 leaves instead: these in any
    /// sandbox, and these too in a shell, whose directories it makes itself.
    const KEPT_MODES: [&str; 4] = ["/ 755", "/tmp 755", "/etc 755", "/dev/shm 755"];
    const KEPT_IN_SHELLS: [&str; 2] = ["/nix/store 755", "/build 755"];

    /// Compare what [PRINT_MODES] and `rest` print with [MODES] or, if the
    /// host's Bubblewrap can't change modes, with what it leaves.
    fn check_modes(printed: &str, shell: bool, rest: &str, what: &str) {
        // Without an answer the modes are asked for, so they must be there.
        let changes = super::super::Launcher::ask().has("--chmod") != Some(false);
        let kept: Vec<_> = match (changes, shell) {
            (true, _) => Vec::new(),
            (false, false) => KEPT_MODES.to_vec(),
            (false, true) => [&KEPT_MODES[..], &KEPT_IN_SHELLS].concat(),
        };
        let path = |line: &str| line.split(' ').next().unwrap().to_owned();
        let expected: String = MODES
            .lines()
            // No shell has a `/tmp`.
            .filter(|line| !shell || path(line) != "/tmp")
            .map(|line| {
                kept.iter()
                    .find(|kept| path(kept) == path(line))
                    .unwrap_or(&line)
                    .to_string()
                    + "\n"
            })
            .collect();
        // It makes this one for its first mount there, some builds with 700.
        let printed = match changes {
            true => printed.to_owned(),
            false => printed.replace("/etc 700\n", "/etc 755\n"),
        };
        assert_eq!(printed, expected + rest, "{what}");
    }

    const PRINT_MODES: &str = "stat -c '%n %a' / /nix /nix/store /build /tmp /etc \
        /etc/passwd /etc/group /etc/hosts /dev /dev/shm /opt /opt/tool";

    /// The output of [store_plan].
    const OUT: &str = "cccccccccccccccccccccccccccccccc-out";

    #[test]
    #[ignore = "a helper process of the test below"]
    fn builds_and_shells_under_a_umask() {
        let Ok(umask) = std::env::var(EXPECTED) else {
            return;
        };
        let host = tempfile::tempdir().unwrap();
        for (count, view) in [(3, false), (3, true), (VIEW_PATHS, true)] {
            FORCED.set(Some(view));
            let mut plan = plan(host.path(), count);
            // Its directories are made for it.
            plan.sandbox_paths
                .push(("/opt/tool/sh".into(), "/bin/sh".into()));
            plan.sandbox_paths.sort();
            let etc = host.path().join(format!("etc-{count}-{view}"));
            fs::create_dir(&etc).unwrap();
            StorePlan::write_etc(&etc).unwrap();
            plan.args = vec!["-c".into()];
            let (mut command, _) = plan
                .dev_command(&etc, None, Default::default(), None, 1)
                .unwrap();
            command.arg(format!("{PRINT_MODES}; umask; touch /etc/x /x /nix/x"));
            let (stdout, stderr) = output(command);
            let what = format!("{count} {view}");
            // A shell keeps the umask of its user.
            check_modes(&stdout, true, &format!("{umask}\n"), &what);
            assert_eq!(stderr.matches("Read-only file system").count(), 3);

            plan.args.push(format!(
                "{{ {PRINT_MODES}; umask; mkdir /build/d; touch /build/f
                stat -c %a /build/d /build/f; }} > /nix/store/{OUT}
                ! touch /etc/x /x /nix/x 2>/dev/null"
            ));
            let directory = host.path().join(format!("build-{count}-{view}"));
            plan.directory = directory.clone();
            plan.execute_trusted().unwrap();
            let text = fs::read_to_string(directory.join(OUT)).unwrap();
            check_modes(&text, false, "0022\n755\n644\n", &what);
            // The private directories are gone.
            assert_eq!(fs::read_dir(directory).unwrap().count(), 1);
        }
    }

    #[test]
    fn modes_are_those_of_nixs_sandbox_under_any_umask() {
        if unavailable() {
            return;
        }
        for umask in ["0022", "0077", "0000"] {
            let run = Command::new("/bin/sh")
                .args(["-c", "umask $1; exec \"$2\" --exact --ignored sandbox::bwrap::view::tests::builds_and_shells_under_a_umask"])
                .args(["sh", umask])
                .arg(std::env::current_exe().unwrap())
                .env(EXPECTED, umask)
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&run.stdout);
            assert!(run.status.success(), "{umask}: {stdout}");
            assert!(stdout.contains("1 passed"), "{umask}: {stdout}");
        }
    }

    #[test]
    fn a_build_that_gets_no_view_starts_as_usual() {
        if unavailable() {
            return;
        }
        let host = tempfile::tempdir().unwrap();
        let mut plan = plan(host.path(), VIEW_PATHS);
        plan.args = vec![
            "-c".into(),
            "ls /nix/store | wc -l; ls -A /nix/store/x*".into(),
        ];
        // Known only while the mount points are made: one of them exists.
        // The others are gone again.
        let [store, build, etc] = build_dirs(host.path(), "late");
        File::create(store.join(FILE)).unwrap();
        let command = plan.isolate(&store, &build, &etc).unwrap();
        assert_eq!(starter(&command), launcher_path());
        assert_eq!(fs::read_dir(&store).unwrap().count(), 1);
        let (stdout, stderr) = output(command);
        assert!(stdout.starts_with(&format!("{VIEW_PATHS}\n")), "{stderr}");
        // The objects are untouched.
        for object in plan.closure.values() {
            assert!(object.path.symlink_metadata().is_ok());
        }
        assert_eq!(
            fs::read_to_string(plan.closure[FILE].path.as_path()).unwrap(),
            "file"
        );
        // Known before anything is mounted: a view can't show what is
        // mounted below an object.
        let [store, build, etc] = build_dirs(host.path(), "early");
        plan.closure.insert(
            "x".into(),
            LocalObject {
                store_path: "/nix/store/x".into(),
                nar_hash: String::new(),
                path: "/dev".into(),
                references: Default::default(),
            },
        );
        let command = plan.isolate(&store, &build, &etc).unwrap();
        assert_eq!(starter(&command), launcher_path());
        let (stdout, stderr) = output(command);
        assert!(
            stdout.starts_with(&format!("{}\n", VIEW_PATHS + 1)),
            "{stderr}"
        );
        assert!(stdout.contains("null"), "{stdout}");
    }

    #[test]
    fn large_shells_see_only_their_closure() {
        if unavailable() {
            return;
        }
        let host = tempfile::tempdir().unwrap();
        let etc = host.path().join("etc");
        let checkout = host.path().join("checkout");
        for dir in [&etc, &checkout] {
            fs::create_dir(dir).unwrap();
        }
        fs::write(checkout.join("project"), "checkout").unwrap();
        StorePlan::write_etc(&etc).unwrap();
        let mut plan = plan(host.path(), limit() + 1);
        plan.build_files = (0..8)
            .map(|index| (format!("file{index}"), format!("text{index}")))
            .collect();
        plan.args = vec!["-c".into()];
        let script = format!(
            "{}\ncat /workspace/project /build/file*; touch /nix/store/new /workspace/new",
            probe()
        );
        let shell = |plan: &StorePlan, hook| {
            let root = File::open(&checkout).unwrap().into();
            let (mut command, _) = plan
                .dev_command(
                    &etc,
                    Some(&Workspace::ReadOnly(root)),
                    shell_data(hook),
                    None,
                    1,
                )
                .unwrap();
            command.arg(&script);
            output(command)
        };
        let (stdout, stderr) = shell(&plan, Some(b"echo hook".as_slice()));
        let files = "text0text1text2text3text4text5text6text7";
        assert!(
            stdout.contains(&format!("checkout{files}")),
            "{stdout}{stderr}"
        );
        assert!(!stdout.contains(SECRET), "{stdout}");
        assert_eq!(
            stderr.matches("Read-only file system").count(),
            9,
            "{stderr}"
        );
        // A small closure shows the same, apart from the counts.
        while plan.closure.len() > 3 {
            let last = name(plan.closure.len() - 3);
            plan.closure.remove(&last);
        }
        let small = shell(&plan, Some(b"echo hook".as_slice()));
        let lines = |text: &str| -> Vec<String> {
            text.lines()
                .filter(|line| !line.bytes().all(|byte| byte.is_ascii_digit()))
                .map(str::to_owned)
                .collect()
        };
        assert_eq!(lines(&small.0), lines(&stdout));
        assert_eq!(small.1, stderr);
    }

    #[test]
    fn large_programs_run_in_a_view() {
        if unavailable() {
            return;
        }
        let host = tempfile::tempdir().unwrap();
        let mut objects: Vec<_> = plan(host.path(), 3000).closure.into_values().collect();
        // Nothing but the closure is mounted, so its missing executable is
        // the only thing Bubblewrap can complain about.
        let executable = Path::new("/nix/store").join(name(0)).join("missing");
        for count in [objects.len(), 3] {
            objects.truncate(count);
            let command = program_command(&executable, &objects, &["argument"]).unwrap();
            assert_eq!(starter(&command) == launcher_path(), count == 3);
            let (_, stderr) = output(command);
            assert!(stderr.contains("execvp"), "{stderr}");
        }
    }

    #[test]
    fn failures_stop_before_the_build_and_name_the_paths() {
        if unavailable() {
            return;
        }
        let host = tempfile::tempdir().unwrap();
        // A mount point that already exists is never reused.
        let source = host.path().join("source");
        fs::create_dir(&source).unwrap();
        fs::create_dir(host.path().join("name")).unwrap();
        let objects = [("name", source.as_path())];
        assert!(View::new(Some(host.path()), &objects).is_err());
        // `mount` can't put a directory on what it can't reach.
        let long = "x".repeat(300);
        assert!(View::new(None, &[(long.as_str(), source.as_path())]).is_err());

        let error = check_mount_limit(usize::MAX / 4).err().unwrap().to_string();
        assert!(error.contains("store paths"), "{error}");
        let below = View::new(None, &[("name", Path::new("/dev"))]);
        let error = below.err().unwrap().to_string();
        assert!(error.contains("is mounted below /dev"), "{error}");
        assert!(check_arguments(9000, 4409).is_ok());
        let error = check_arguments(9001, 4409).err().unwrap();
        let error = error.to_string();
        assert!(error.contains("4409 store paths"), "{error}");
        assert!(error.contains("9001"), "{error}");
    }

    #[test]
    fn a_missing_namespace_level_is_named_before_the_build() {
        if unavailable() {
            return;
        }
        let holder = Holder::start(true, false).unwrap();
        assert_eq!(holder.check_nesting().unwrap(), Ok(()));
        let limit = holder
            .enter("/bin/sh")
            .args(["-c", "echo 0 > /proc/sys/user/max_user_namespaces"])
            .output()
            .unwrap();
        assert!(limit.status.success(), "{limit:?}");
        let error = holder.check_nesting().unwrap().unwrap_err();
        assert!(error.contains("inside another namespace"), "{error}");
        assert_eq!(
            SandboxHint::for_failure(&error),
            SandboxHint::UserNamespacesDisabled,
            "{error}"
        );
    }

    /// Run what `command` makes with exactly as many arguments as Bubblewrap
    /// takes, and with one more. `command` adds the given number of arguments
    /// to a command that has `hidden` ones in descriptors.
    fn check_boundary(hidden: usize, command: impl Fn(usize) -> Result<Command, BuildError>) {
        let fixed = bubblewrap_arguments(&command(0).unwrap()).len() + hidden;
        let most = MAX_ARGUMENTS - fixed;
        let direct = command(most).unwrap();
        assert_eq!(starter(&direct), launcher_path());
        assert_eq!(bubblewrap_arguments(&direct).len() + hidden, MAX_ARGUMENTS);
        let view = command(most + 1).unwrap();
        assert_eq!(starter(&view), NSENTER.path());
        // Bubblewrap agrees with the count, and both show the same.
        let (direct, view) = (output(direct), output(view));
        assert!(direct.0.contains("ran"), "{direct:?}");
        assert_eq!(direct, view);
        // The watcher needs three arguments. It is left out if they don't
        // fit, so what Bubblewrap accepted without one still starts.
        for (spare, watched) in [(0, false), (2, false), (3, true)] {
            let command = command(most - spare).unwrap();
            let status = command.get_args().any(|arg| arg == "--json-status-fd");
            assert_eq!(status, watched, "{spare}");
            assert_eq!(output(command), direct, "{spare}");
        }
        // What fits neither way is refused.
        let error = command(MAX_ARGUMENTS).err().unwrap().to_string();
        assert!(error.contains("10 store paths"), "{error}");
    }

    #[test]
    fn builds_and_programs_use_a_view_only_beyond_the_real_limit() {
        if unavailable() {
            return;
        }
        let host = tempfile::tempdir().unwrap();
        let etc = host.path().join("etc");
        fs::create_dir(&etc).unwrap();
        StorePlan::write_etc(&etc).unwrap();
        let dirs = std::cell::Cell::new(0);
        check_boundary(0, |more| {
            // Mount points are never reused, so every command has its own.
            dirs.set(dirs.get() + 1);
            let dir = host.path().join(dirs.get().to_string());
            fs::create_dir_all(dir.join("store"))?;
            fs::create_dir(dir.join("build"))?;
            let mut plan = self::plan(host.path(), 10);
            plan.args = vec!["-c".into(), "ls /nix/store; echo ran".into()];
            plan.args.extend(vec!["x".to_owned(); more]);
            plan.isolate(&dir.join("store"), &dir.join("build"), &etc)
        });
        // Bubblewrap reports the executable that the closure lacks.
        let objects: Vec<_> = plan(host.path(), 10).closure.into_values().collect();
        let executable = Path::new("/nix/store").join(name(0)).join("ran");
        let program = |more| program_command(&executable, &objects, &vec!["x"; more]);
        let most = MAX_ARGUMENTS - bubblewrap_arguments(&program(0).unwrap()).len();
        for (more, launcher) in [(most, launcher_path()), (most + 1, NSENTER.path())] {
            let command = program(more).unwrap();
            assert_eq!(starter(&command), launcher);
            let (_, stderr) = output(command);
            assert!(stderr.contains("execvp"), "{stderr}");
        }
    }

    /// A checkout for [Workspace].
    enum Kind<'a> {
        Directory(&'a Path),
        Snapshot(&'a LargeSource<'a>),
    }

    #[test]
    fn shells_use_a_view_only_beyond_the_real_limit() {
        if unavailable() {
            return;
        }
        let host = tempfile::tempdir().unwrap();
        let [etc, checkout, group] = ["etc", "checkout", "group"].map(|dir| host.path().join(dir));
        for dir in [&etc, &checkout, &group] {
            fs::create_dir(dir).unwrap();
        }
        StorePlan::write_etc(&etc).unwrap();
        fs::write(checkout.join("file0"), "0").unwrap();
        fs::write(group.join("library"), "library").unwrap();
        fs::set_permissions(&group, fs::Permissions::from_mode(0o700)).unwrap();
        let group = fs::canonicalize(group).unwrap();
        let leased = File::open(&group).unwrap();
        let libraries =
            DevShellLibraries::new(&group, leased, std::slice::from_ref(&group), &[]).unwrap();
        let archive = |count: usize| {
            let files: Vec<_> = (0..count)
                .map(|i| (format!("file{i}"), i.to_string()))
                .collect();
            nar_from_files(
                files
                    .iter()
                    .map(|(name, text)| (name.as_str(), text.as_bytes(), false)),
            )
            .unwrap()
        };
        let (small, large) = (archive(3), archive(600));
        let small = LargeSource::verify(&small, &nar_hash(&small)).unwrap();
        let large = LargeSource::verify(&large, &nar_hash(&large)).unwrap();

        let mut plan = plan(host.path(), 10);
        plan.build_files = (0..8)
            .map(|index| (format!("file{index}"), index.to_string()))
            .collect();
        plan.args = vec!["-c".into()];
        let script = format!(
            "ls /nix/store /workspace; cat /build/file* /workspace/file*; \
             cat {}/library; echo ran",
            group.display()
        );
        let shell = |plan: &StorePlan, kind: &Kind<'_>, libraries, more: usize| {
            let checkout = match kind {
                Kind::Directory(path) => Workspace::ReadOnly(File::open(path)?.into()),
                Kind::Snapshot(source) => Workspace::Snapshot(source),
            };
            let (mut command, lower) = plan.dev_command(
                &etc,
                Some(&checkout),
                Default::default(),
                libraries,
                more + 1,
            )?;
            command.arg(&script).args(vec!["x"; more]);
            Ok::<_, BuildError>((command, lower))
        };
        let directory = Kind::Directory(&checkout);
        // Three files take five arguments each, after `--tmpfs /workspace`.
        for (kind, libraries, hidden) in [
            (&directory, None, 0),
            (&directory, Some(&libraries), 0),
            (&Kind::Snapshot(&small), None, 17),
        ] {
            check_boundary(hidden, |more| Ok(shell(&plan, kind, libraries, more)?.0));
        }
        // Large snapshots need a private runtime directory and OverlayFS.
        let large = Kind::Snapshot(&large);
        if let Err(error) = shell(&plan, &large, None, 0) {
            eprintln!("skipped: {error}");
            return;
        }
        let staged = std::cell::RefCell::new(Vec::new());
        check_boundary(0, |more| {
            let (command, lower) = shell(&plan, &large, None, more)?;
            staged.borrow_mut().push(lower);
            Ok(command)
        });
        // Many variables and few paths fit without a view.
        plan.env
            .extend((0..2200).map(|index| (format!("VARIABLE{index}"), "value".to_owned())));
        let (command, _lower) = shell(&plan, &large, None, 0).unwrap();
        assert_eq!(starter(&command), launcher_path());
        assert!(output(command).0.ends_with("ran\n"));
    }

    #[test]
    fn table_fields_round_trip() {
        let path = OsStr::from_bytes(b"/a b\tc\nd\\040#\xff'\"");
        assert!(!escape(path).contains(&b' '));
        assert_eq!(unescape(&escape(path)), Path::new(path));
    }
}
