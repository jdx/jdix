//! Seatbelt isolation for macOS builds, through `sandbox-exec`.
//!
//! The profile denies everything by default, including network access, IPC,
//! Mach services and every host file. On top of that it allows only what a
//! dynamically linked macOS program needs to start, the staged inputs
//! (read and execute), the private build directory (read, write and execute)
//! and a few virtual devices. Unlike Linux, macOS has no supported static
//! executables, so dyld and its shared cache stay readable. So does
//! `SystemVersion.plist`, from which Foundation, `sw_vers` and programs that
//! do not ask the kernel learn the macOS version. Nothing else from the host is
//! readable, including the libraries that Darwin derivations list in
//! `__impureHostDeps`. The exceptions are the host `/bin/sh` (and the
//! Bash or Dash it starts), which store-path builds allow only when the
//! derivation maps `/bin/sh` among its sandbox paths, as Darwin stdenv does,
//! and the system configuration service for a store-path build whose
//! derivation asks for exactly that, as nixpkgs' Python packages do. A
//! store-path build without network access may also list `/private` and `/tmp`,
//! but not open what is in them, and its own private store directory.
//!
//! Inputs that are store objects share rules, which compare their whole names. The
//! compiled profile has a size limit, so a build with about a thousand inputs or more
//! can get rules that compare only the start of a name, see [Compare].
//!
//! A build may signal the processes in its own sandbox and no others.

use super::{SandboxCheck, SandboxError, SandboxHint, diagnostic, launch_failure};
use crate::derivation::{STORE, check_name};
use crate::{BuildError, BuildPlan};
use rustix::io::Errno;
use rustix::process::Signal;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::os::unix::process::ExitStatusExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::{fs, io};

const LAUNCHER: &str = "/usr/bin/sandbox-exec";
pub(super) const NAME: &str = "sandbox-exec";

pub(super) fn launcher_path() -> &'static str {
    LAUNCHER
}

/// What to do if it can't be started: every macOS has it.
pub(super) fn launch_advice() -> &'static str {
    ""
}

/// Only Bubblewrap is ever too old.
pub(super) fn update_advice(since: &str) -> String {
    format!("Install {NAME} {since} or later as {LAUNCHER}")
}

/// Applies the derivation environment inside the sandbox. dyld removes
/// `DYLD_*` variables from SIP-protected programs such as `sandbox-exec`, and
/// derivation variables must never configure the launcher anyway. They travel
/// as arguments to this trampoline, which starts with an empty environment.
const ENV: &str = "/usr/bin/env";

/// Rules shared by every build and by [probe]. Later rules take precedence,
/// so the process table and the lists of open sockets stay hidden even though
/// other sysctls are readable. Some of those give the macOS version too, but
/// Foundation reads it only from `SystemVersion.plist`. Without that file it
/// reports version -1.0.0. Builds may ask only about their own processes, so the
/// property of the I/O registry that names the users of a device is hidden, too.
///
/// Builds stop their own jobs, including orphans and processes in other
/// groups or sessions, which `(target children)` and `(target pgrp)` miss.
/// The process group can also include the launcher. Each launch is a sandbox
/// of its own, even when the profiles are identical. Signalling any other
/// process fails with `EPERM`, which still tells it from a missing one.
///
/// The system calls `fsgetpath_ext` (217) and `fsgetpath` (427) give the path of any
/// file on the volume by its number, and `deny default` does not cover them. Nor does
/// it cover `file-test-existence`. Home directories and other volumes are of no use to
/// a build, so it may ask there only for what it can read, see [HIDDEN]. Elsewhere a
/// refusal would hide that a file is missing, which programs look for in `/etc`.
///
/// No build, with or without a store directory of its own, may ask for the names that the
/// executor keeps of others, in both spellings that the kernel gives a path of the data
/// volume:
/// - all below `/private/var/tmp/jdix-builds-<uid>`, where the records are;
/// - in the shared store directory, see [shared_store], each name of 33 or more bytes, and
///   what is below it. So long are the hash of an object and the `-`, in any other spelling
///   of the letters, too. Programs look for short names in every directory above their own,
///   such as `package.json`, and those have to look missing.
const BASE: &str = r#"(version 1)
(deny default)
(deny syscall-unix (syscall-number 217) (syscall-number 427))
(deny file-test-existence
  (subpath "/Users")
  (subpath "/Volumes")
  (subpath "/System/Volumes/Data/Users")
  (subpath "/System/Volumes/Data/Volumes")
  (regex #"^(/System/Volumes/Data)?/private/var/tmp/jdix-builds-")
  (regex #"^(/System/Volumes/Data)?/private/tmp/u[^/][^/][^/][^/]/[^/][^/][^/][^/][^/][^/][^/][^/][^/][^/][^/][^/][^/][^/][^/][^/][^/][^/][^/][^/][^/][^/][^/][^/][^/][^/][^/][^/][^/][^/][^/][^/][^/]"))
(allow process-fork)
(deny process-info*)
(allow process-info* (target same-sandbox))
(allow signal (target same-sandbox))
(allow sysctl-read)
(deny sysctl-read (sysctl-name-prefix "kern.proc"))
(deny sysctl-read (sysctl-name-regex #"^net\..*pcb"))
(deny iokit-get-properties (iokit-property "IOUserClientCreator"))
(allow file-read*
  (literal "/")
  (literal "/usr/lib/dyld")
  (subpath "/System/Library/dyld")
  (subpath "/System/Volumes/Preboot/Cryptexes/OS/System/Library/dyld")
  (literal "/System/Library/CoreServices/SystemVersion.plist")
  (literal "/dev/random")
  (literal "/dev/urandom"))
(allow file-read* file-write-data
  (literal "/dev/null")
  (literal "/dev/zero")
  (subpath "/dev/fd"))
"#;

/// Where [BASE] refuses `file-test-existence`. Paths in here need a rule that allows it.
const HIDDEN: [&str; 4] = [
    "/Users",
    "/Volumes",
    "/System/Volumes/Data/Users",
    "/System/Volumes/Data/Volumes",
];

/// Whether `directory` is one where [BASE] hides the names of objects: `/private/tmp/ujdix`.
/// Tests have others, with any four characters after the `u`. No hash of a store path has a
/// `u`, so this is not a directory named after one. The random name that a build gets
/// if that directory can't be used may start with it. Then the names in there are
/// hidden too, except for the build's own, see [Profile::allow_beside].
fn shared_store(directory: &Path) -> bool {
    let name = directory.file_name().and_then(OsStr::to_str);
    directory.parent() == Some(Path::new("/private/tmp"))
        && name.is_some_and(|name| name.len() == 5 && name.starts_with('u'))
}

/// What a rule for `path` has to allow beside its other operations.
fn existence(path: &Path) -> &'static str {
    match HIDDEN.iter().any(|hidden| path.starts_with(hidden)) {
        true => " file-test-existence",
        false => "",
    }
}

/// `sandbox-exec` prefixes its own diagnostics with its name. A failed
/// `execvp` means the sandbox was applied and only the command could not run.
fn setup_failure(success: bool, stderr: &str) -> Option<String> {
    if success || !stderr.starts_with("sandbox-exec: ") || stderr.contains(": execvp() of ") {
        return None;
    }
    Some(diagnostic(stderr, "sandbox-exec failed"))
}

// Seatbelt file rules do not revoke access to already open handles.
fn sandbox_command() -> Command {
    let mut command = Command::new(LAUNCHER);
    command.env_clear();
    agent_bridle_fdguard::deny_inherited_fds(&mut command);
    command
}

pub(super) fn probe() -> Result<SandboxCheck, SandboxError> {
    let program = "/usr/bin/true";
    let profile = format!("{BASE}(allow process-exec file-read* (literal \"{program}\"))\n");
    let output = match sandbox_command()
        .arg("-p")
        .arg(profile)
        .arg(program)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
    {
        Ok(output) => output,
        Err(error) => return launch_failure(error),
    };
    if output.status.success() {
        return Ok(SandboxCheck::Verified);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    match setup_failure(false, &stderr) {
        Some(message) => Err(SandboxError::Setup {
            message,
            hint: SandboxHint::Unknown,
        }),
        None => Ok(SandboxCheck::Unverified),
    }
}

/// `sandbox-exec` refuses a profile that is larger than this once compiled.
const PROFILE_LIMIT: usize = 65_535;

/// A profile fits if its rules for paths take up less than this by our calculation.
/// The rest is for the fixed rules, which need less. Above it, `sandbox-exec` decides.
const FITS: usize = 60_000;

/// `sandbox-exec` refuses a longer text in a profile, from about 1,000 characters.
const TEXT_LIMIT: usize = 900;

const INPUT: &str = "process-exec file-read*";

/// How many characters of the hash tell a build's own objects from those of others, for
/// questions whether a path exists. They are 80 bits, as with [Compare::Starts]. Fewer
/// could be matched on purpose, with a derivation made for the package to ask about.
const OWN_START: usize = 16;

/// What the rules for store objects among the inputs compare. A build in a private store
/// that jdix made for it gets the first of these whose profile fits, since nothing else
/// there starts like the name of an input. Elsewhere only names are compared: others can
/// put anything beside an object in the system store or a directory of a caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Compare {
    /// The whole name. As many fit as with a rule for each path, but that takes much
    /// longer with many of them.
    Names,
    /// The hash with the `-` after it.
    Hashes,
    /// The first 16 characters of the hash. They are 80 bits, so two objects with the
    /// same ones do not occur by chance.
    Starts,
}

impl Compare {
    const ALL: [Self; 3] = [Self::Names, Self::Hashes, Self::Starts];

    /// The regular expression for `name`, which follows the one for its directory.
    fn expression(self, name: &str) -> String {
        match self {
            Self::Names => plain_text(name),
            Self::Hashes => name[..33].to_owned(),
            Self::Starts => name[..16].to_owned(),
        }
    }

    /// The regular expression for what follows the name.
    fn end(self) -> &'static str {
        match self {
            Self::Names => "(/|$)",
            Self::Hashes | Self::Starts => "",
        }
    }
}

/// A regular expression for exactly this text of a store path.
fn plain_text(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '.' | '+' | '?') {
            result.push('\\');
        }
        result.push(c);
    }
    result
}

/// The directory and name of an input that may share a rule with others: a valid name
/// of a store object, in a directory of plain characters.
fn store_object(path: &Path) -> Option<(&str, &str)> {
    let name = path.file_name()?.to_str()?;
    let parent = path.parent()?;
    let directory = parent.to_str()?;
    let plain = |c: u8| c.is_ascii_alphanumeric() || b"/._-".contains(&c);
    (check_name(name).is_ok()
        && parent.is_absolute()
        && parent.parent().is_some()
        // [plain_text] may need two characters for one.
        && 2 * (directory.len() + name.len()) <= TEXT_LIMIT
        && directory.bytes().all(plain)
        // Neither `..` nor a spelling that the path does not have in the kernel.
        && !parent.components().any(|part| part == Component::ParentDir)
        && parent.components().collect::<PathBuf>().as_os_str() == parent.as_os_str())
    .then_some((directory, name))
}

/// Paths enter the profile as `-D` parameters. Only what [store_object] accepts
/// becomes profile text.
struct Profile {
    text: String,
    params: Vec<OsString>,
    /// The directories in `size`.
    directories: BTreeSet<PathBuf>,
    /// About how many bytes the rules for paths take up once compiled.
    size: usize,
}

impl Profile {
    /// Let a build read and run `inputs`.
    fn allow_inputs(&mut self, inputs: &[PathBuf], compare: Compare) {
        let mut objects: BTreeMap<&str, Vec<(&str, &Path)>> = BTreeMap::new();
        for path in inputs {
            let Some((directory, name)) = store_object(path) else {
                self.allow(INPUT, "subpath", path);
                continue;
            };
            objects.entry(directory).or_default().push((name, path));
        }
        for (directory, objects) in objects {
            // One object shares nothing, and its path takes up less.
            if let [(_, path)] = objects[..] {
                self.allow(INPUT, "subpath", path);
                continue;
            }
            let expressions: BTreeSet<_> = objects
                .iter()
                .map(|(name, _)| compare.expression(name))
                .collect();
            self.count_directory(Path::new(directory));
            let existence = existence(Path::new(directory));
            let directory = plain_text(directory);
            let mut group = String::new();
            for expression in expressions {
                if directory.len() + group.len() + expression.len() > TEXT_LIMIT {
                    self.allow_group(&directory, &group, compare, existence);
                    group.clear();
                }
                if !group.is_empty() {
                    group.push('|');
                }
                group.push_str(&expression);
            }
            self.allow_group(&directory, &group, compare, existence);
        }
    }

    fn allow_group(&mut self, directory: &str, group: &str, compare: Compare, existence: &str) {
        let end = compare.end();
        self.text.push_str(&format!(
            "(allow {INPUT}{existence} (regex #\"^{directory}/({group}){end}\"))\n"
        ));
        // Measured. The backslashes of [plain_text] are gone once compiled, and each
        // name has its own copy of the end.
        self.size += group.bytes().filter(|c| *c != b'\\').count() + 20;
        if !end.is_empty() {
            self.size += 8 * (1 + group.matches('|').count());
        }
    }

    /// Count the directory of a path, which takes up space only once.
    fn count_directory(&mut self, directory: &Path) {
        if !self.directories.contains(directory) {
            self.size += directory.as_os_str().len() + 8;
            self.directories.insert(directory.to_owned());
        }
    }

    /// Whether `sandbox-exec` takes this profile. It says so before it looks at the
    /// command.
    fn check(&self) -> Result<Check, SandboxError> {
        Check::new(
            sandbox_command()
                .args(self.arguments())
                .arg("/usr/bin/true")
                .stdin(Stdio::null())
                .output(),
        )
    }

    fn arguments(&self) -> impl Iterator<Item = &OsStr> {
        let params = self.params.iter().map(OsString::as_os_str);
        params
            .flat_map(|param| [OsStr::new("-D"), param])
            .chain([OsStr::new("-p"), OsStr::new(&self.text)])
    }

    /// Let a build ask for names beside its `own` objects in the directory `shared` that
    /// start with the same hash. They are not there, and programs look for them, as GHC
    /// does for `Setup.hie` beside an input `Setup.hs`. [BASE] refuses the names of others.
    fn allow_beside(&mut self, shared: &Path, own: &[&PathBuf]) {
        let own = own.iter().filter(|path| path.parent() == Some(shared));
        let starts: BTreeSet<_> = own
            .filter_map(|path| {
                let (directory, name) = store_object(path)?;
                Some((plain_text(directory), name.get(..OWN_START)?))
            })
            .collect();
        let starts: Vec<_> = starts.into_iter().collect();
        for group in starts.chunks(TEXT_LIMIT / 2 / (OWN_START + 1)) {
            // Below the name of another object, the answer could tell what that is.
            let directory = &group[0].0;
            let group: Vec<_> = group.iter().map(|(_, start)| *start).collect();
            let group = group.join("|");
            self.text.push_str(&format!(
                "(allow file-test-existence (regex #\"^{directory}/({group})\"))\n"
            ));
            self.size += group.len() + 20;
        }
    }

    /// Give `path` to the profile and return its name there.
    fn param(&mut self, path: &Path) -> String {
        let name = format!("P{}", self.params.len());
        let mut param = OsString::from(format!("{name}="));
        param.push(path);
        self.params.push(param);
        name
    }

    fn allow(&mut self, operations: &str, filter: &str, path: &Path) {
        let existence = existence(path);
        self.size += path.file_name().map_or(0, OsStr::len) + 9;
        self.count_directory(path.parent().unwrap_or(path));
        let name = self.param(path);
        self.text.push_str(&format!(
            "(allow {operations}{existence} ({filter} (param \"{name}\")))\n"
        ));
    }
}

/// What `sandbox-exec` says about the size of a profile.
#[derive(Debug)]
enum Check {
    Fits,
    /// It is this large once compiled.
    TooLarge(usize),
    /// It is too long for the command line, or makes `sandbox-exec` abort, as some do
    /// that have rules for hundreds of directories.
    Unusable(SandboxError),
}

impl Check {
    /// Only an error that comes from the size of the profile is a [Check]. After any
    /// other, a build must not get another profile.
    fn new(output: io::Result<Output>) -> Result<Self, SandboxError> {
        let output = match output {
            Ok(output) => output,
            Err(error) => {
                let too_long = error.raw_os_error() == Some(Errno::TOOBIG.raw_os_error());
                let error = SandboxError::Launch(error);
                return if too_long {
                    Ok(Self::Unusable(error))
                } else {
                    Err(error)
                };
            }
        };
        let stderr = String::from_utf8_lossy(&output.stderr);
        // Usually the sandbox does not let it run the command.
        if output.status.success() || stderr.contains(": execvp() of ") {
            return Ok(Self::Fits);
        }
        let message = diagnostic(&stderr, "sandbox-exec failed");
        if let Some(size) = compiled_size(&message) {
            return Ok(Self::TooLarge(size));
        }
        let error = SandboxError::Setup {
            message,
            hint: SandboxHint::Unknown,
        };
        if output.status.signal() == Some(Signal::ABORT.as_raw()) {
            Ok(Self::Unusable(error))
        } else {
            Err(error)
        }
    }
}

/// The size in the message of `sandbox-exec` about a profile that is too large.
fn compiled_size(stderr: &str) -> Option<usize> {
    let (_, rest) = stderr.split_once("data object length ")?;
    let (size, _) = rest.split_once(" exceeds maximum")?;
    size.parse().ok()
}

/// The host `/bin/sh` reads `/private/var/select/sh` and runs the shell it
/// names, which is Bash unless an administrator selected Dash.
const HOST_SHELL: &str = r#"(allow process-exec file-read*
  (literal "/bin/sh")
  (literal "/bin/bash")
  (literal "/bin/dash"))
(allow file-read* (literal "/private/var/select/sh"))
"#;

/// The system configuration service, for store-path builds whose
/// derivation asks for it, see [crate::derivation::configd_profile].
const CONFIGD: &str = r#"(allow mach-lookup (global-name "com.apple.SystemConfiguration.configd"))
"#;

/// Some programs, such as rsync, open each directory above the one they use,
/// and builds are below `/private/tmp`. This allows exactly these two
/// directories. Whoever may open a directory can list it, and also gets all
/// details of its entries that getattrlistbulk gives, among them:
/// - type, size, space on disk, resource fork size, Finder info
/// - all times, a counter of changes
/// - owner, group, permissions, flags, protection class
/// - whether it has extended attributes
/// - file number, volume, hard links, clone ID, number of clones
/// - the number of entries of a directory
///
/// None of the rules that we tried hides them, and Foundation needs that call.
/// Access control lists, link targets and the names and values of extended
/// attributes are refused, and so is opening an entry and anything below it.
/// Builds with network access do not have this rule, but may use the output of
/// a build that does, with names and details in it.
const PARENT_NAMES: &str = r#"(allow file-read-data (literal "/private") (literal "/private/tmp"))
"#;

/// `/etc` is a link to `private/etc`. Without this, a file that is missing below
/// `/etc` gives "Operation not permitted" instead of "No such file", and
/// programs that look for an optional file there, such as jj for
/// `/etc/gitconfig`, stop. Following the link needs only its metadata. Nothing
/// below it opens, and the folder can't be listed. Which names exist there was
/// visible before, through `/private/etc`.
const ETC_LINK: &str = r#"(allow file-read-metadata (literal "/etc"))
"#;

/// Lets a store-path build follow three links in `/dev`. They lead to
/// `/dev/fd/0` to `/dev/fd/2`, the build's own descriptors, which [BASE] opens. A
/// link needs only its metadata for that. The other names in `/dev` stay closed.
const STREAMS: &str = r#"(allow file-read-metadata
  (literal "/dev/stdin")
  (literal "/dev/stdout")
  (literal "/dev/stderr"))
"#;

/// All that the builder of a fixed output may do on the network: TCP over
/// IPv4 to other hosts, and names from the system's resolver through its
/// socket. `localhost` stands for every address that this host has at that
/// moment, so its services stay out of reach. IPv6, also for IPv4 addresses,
/// and UDP stay closed. Nothing here is about opening a socket: without a rule
/// Seatbelt allows that for IP and Unix sockets, and for no other family.
///
/// Later rules win. How Seatbelt combines address filters is not documented,
/// so any change, also by a later part of the profile, needs the tests below on
/// every supported macOS. `settle_network` in `derivation/store.rs` tells
/// programs that would use IPv6.
const NETWORK: &str = r#"(allow network-outbound (remote tcp4 "*:*") (remote udp4 "*:*"))
(deny network-outbound (remote tcp "localhost:*") (remote udp "localhost:*"))
(deny network-outbound (remote udp "*:*"))
(allow network-outbound (literal "/private/var/run/mDNSResponder"))
"#;

/// What programs with [NETWORK] access need besides the network itself.
///
/// `trustd.agent` checks certificates for programs that use the system's
/// verifier, as nixpkgs' Yarn Berry fetcher does.
const NETWORK_SERVICES: &str = r#"(allow mach-lookup (global-name "com.apple.trustd.agent"))
(allow file-read-metadata (literal "/private/tmp") (literal "/tmp"))
(allow file-read*
  (literal "/private/etc/hosts")
  (literal "/private/etc/resolv.conf")
  (literal "/private/etc/services")
  (literal "/private/var/run/resolv.conf"))
(allow file-read-metadata
  (literal "/etc")
  (literal "/private/etc")
  (literal "/private/var")
  (literal "/private/var/run")
  (literal "/var"))
"#;

/// pnpm 12 keeps locks in a directory of `/tmp` that is named after the user,
/// whatever `TMPDIR` says. The user's own pnpm shares it, so a builder may only
/// have plain files there: no links, and no directory, which could be moved
/// there with links in it. Neither may it make the directory itself, for the
/// same reason, so this does. It may take a lock that is there, as pnpm must,
/// but not remove or replace it, since two could then hold the same one. pnpm sets its mode each time. Nothing if it is
/// not a directory of the user.
fn pnpm_locks(uid: u32) -> io::Result<Option<String>> {
    let locks = format!("/private/tmp/pnpm-store-operation-locks-{uid}");
    match fs::DirBuilder::new().mode(0o700).create(&locks) {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
        _ => {}
    }
    let meta = fs::symlink_metadata(&locks)?;
    if !meta.is_dir() || meta.uid() != rustix::process::getuid().as_raw() {
        return Ok(None);
    }
    Ok(Some(format!(
        "(allow file-read* file-write-mode (literal \"{locks}\"))
(allow file-read* file-write-create file-write-data file-write-mode
  (require-all (regex #\"^{locks}/[^/]+$\") (vnode-type REGULAR-FILE)))
(deny file-link file-write-unlink (subpath \"{locks}\"))
"
    )))
}

/// Whether one of the store paths `read` is pnpm.
fn has_pnpm(read: &[PathBuf]) -> bool {
    read.iter()
        .filter_map(|path| path.file_name()?.to_str()?.split_once('-'))
        .any(|(_, name)| name.starts_with("pnpm-"))
}

/// The profile for the inputs `read` that `make` makes, with the first of `comparisons`
/// that fits. An error instead of a build that ends with a status of `sandbox-exec`.
fn fitting(
    read: &[PathBuf],
    comparisons: &[Compare],
    make: impl Fn(Compare) -> Profile,
) -> Result<Profile, BuildError> {
    let mut refused = BuildError::Unsupported("no rules for the inputs".into());
    for &compare in comparisons {
        let profile = make(compare);
        if profile.size <= FITS {
            return Ok(profile);
        }
        refused = match profile.check()? {
            Check::Fits => return Ok(profile),
            Check::TooLarge(size) => BuildError::Unsupported(format!(
                "this build has {} inputs, too many for the macOS sandbox (its profile \
                 would be {size} bytes, at most {PROFILE_LIMIT})",
                read.len()
            )),
            Check::Unusable(error) => error.into(),
        };
    }
    Err(refused)
}

/// What a build may write always has a rule for each path.
fn profile(read: &[PathBuf], write: &[PathBuf], compare: Compare) -> Profile {
    store_profile(read, write, None, compare)
}

/// [profile] for a build whose store directory is the one of all builds, `shared`, see
/// [shared_store] and [Profile::allow_beside].
fn store_profile(
    read: &[PathBuf],
    write: &[PathBuf],
    shared: Option<&Path>,
    compare: Compare,
) -> Profile {
    let mut profile = Profile {
        text: format!("{BASE}(allow process-exec file-read* (literal \"{ENV}\"))\n"),
        params: Vec::new(),
        directories: BTreeSet::new(),
        size: 0,
    };
    if let Some(shared) = shared {
        // Before the rules for paths, as later ones win.
        let own: Vec<_> = read.iter().chain(write).collect();
        profile.allow_beside(shared, &own);
    }
    profile.allow_inputs(read, compare);
    for path in write {
        profile.allow("process-exec file-read* file-write*", "subpath", path);
    }
    // Programs such as shells call getcwd, which needs to stat every ancestor
    // of the build directory. Metadata never includes a directory's entries.
    let ancestors: BTreeSet<_> = read
        .iter()
        .chain(write)
        .flat_map(|path| path.ancestors().skip(1))
        .filter(|path| path.parent().is_some())
        .collect();
    for path in ancestors {
        profile.allow("file-read-metadata", "literal", path);
    }
    profile
}

/// What a store-path build may use beyond its closure, each from a fixed
/// rule.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct StoreGrants {
    /// The host `/bin/sh`, see [HOST_SHELL].
    pub host_shell: bool,
    /// See [CONFIGD].
    pub configd: bool,
    /// See [NETWORK] and [NETWORK_SERVICES].
    pub network: bool,
    /// The store directory also has objects of other builds, so this one may neither
    /// list it nor learn what else is in it.
    pub shared: bool,
}

/// Whether the rules for a build that shares its store directory with others fit: they
/// compare whole names, as others are beside those of its own.
pub(crate) fn whole_names_fit(read: &[PathBuf], write: &[PathBuf], physical: &Path) -> bool {
    store_profile(read, write, Some(physical), Compare::Names).size <= FITS
}

pub(super) fn isolate(plan: &BuildPlan, builder: &Command) -> Result<Command, BuildError> {
    isolate_command(&plan.inputs, &plan.directory, builder)
}

pub(crate) fn isolate_command(
    inputs: &[PathBuf],
    directory: &Path,
    builder: &Command,
) -> Result<Command, BuildError> {
    let write = [directory.to_owned()];
    let names = [Compare::Names];
    let profile = fitting(inputs, &names, |compare| profile(inputs, &write, compare))?;
    launch(profile, &directory.join("work"), builder)
}

/// Run a store-path build: execute and read `read`, also write `write`,
/// starting in `cwd`. Builders name these through `store`, a path whose
/// ancestors may be links, such as `/tmp` for `/private/tmp`. Resolving one
/// needs its metadata. `/dev/stdin` and the like work, see [STREAMS]. With `host_shell`, the host's `/bin/sh` works too,
/// and with `configd`, the system configuration service. Without `network`,
/// it may follow the link `/etc`, see [ETC_LINK], and list `/private` and
/// `/tmp`, see [PARENT_NAMES], and `physical`, the
/// canonical private store directory, unless that is `shared`. A private one is made for
/// this build and holds `read`, the outputs and perhaps two files of the executor, which
/// stay closed. The rule is for the path, so a process that outlives its build could also
/// list the directory of later builds there.
pub(crate) fn isolate_store_command(
    read: &[PathBuf],
    write: &[PathBuf],
    store: &Path,
    physical: &Path,
    cwd: &Path,
    grants: StoreGrants,
    builder: &Command,
) -> Result<Command, BuildError> {
    let mut rules = STREAMS.to_owned();
    if grants.host_shell {
        rules.push_str(HOST_SHELL);
    }
    if grants.configd {
        rules.push_str(CONFIGD);
    }
    if grants.network {
        rules.push_str(NETWORK);
        rules.push_str(NETWORK_SERVICES);
        if has_pnpm(read)
            && let Some(locks) = pnpm_locks(rustix::process::getuid().as_raw())?
        {
            rules.push_str(&locks);
        }
    } else {
        rules.push_str(PARENT_NAMES);
        rules.push_str(ETC_LINK);
    }
    let others = grants.shared || read.iter().any(|path| path.starts_with(STORE));
    let comparisons = &Compare::ALL[..if others { 1 } else { 3 }];
    // Also if this build is alone in it for now: the next ones share it again.
    let shared = shared_store(physical).then_some(physical);
    if grants.shared && shared.is_none() {
        return Err(BuildError::Invalid(format!(
            "{} is no store directory for several builds",
            physical.display()
        )));
    }
    let profile = fitting(read, comparisons, |compare| {
        let mut profile = store_profile(read, write, shared, compare);
        for path in store.ancestors().skip(1).filter(|p| p.parent().is_some()) {
            profile.allow("file-read-metadata", "literal", path);
        }
        profile.text.push_str(&rules);
        if !grants.network && !grants.shared {
            profile.allow("file-read-data", "literal", physical);
        }
        profile
    })?;
    launch(profile, cwd, builder)
}

fn launch(profile: Profile, cwd: &Path, builder: &Command) -> Result<Command, BuildError> {
    let program = builder.get_program();
    let assignment = |key: &OsStr| key.is_empty() || key.as_encoded_bytes().contains(&b'=');
    // `env` reads leading NAME=VALUE arguments. The program must not look
    // like one, and every name must end at the first `=`.
    if assignment(program) || builder.get_envs().any(|(key, _)| assignment(key)) {
        return Err(BuildError::Invalid(
            "builder path or environment name for sandbox-exec".into(),
        ));
    }
    let mut sandbox = sandbox_command();
    sandbox
        .current_dir(cwd)
        .args(profile.arguments())
        .args([ENV, "-i", "--"]);
    for (key, value) in builder.get_envs() {
        if let Some(value) = value {
            let mut assignment = key.to_owned();
            assignment.push("=");
            assignment.push(value);
            sandbox.arg(assignment);
        }
    }
    sandbox.arg(program).args(builder.get_args());
    Ok(sandbox)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use rustix::net::sockopt::set_socket_broadcast;
    use rustix::net::{AddressFamily, Protocol, SendFlags, SocketType, sendto, socket};
    use std::io::{Read, Write};
    use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV6, TcpListener, TcpStream, UdpSocket};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::process::ExitStatus;

    use crate::sandbox::signed_copy;

    /// A copy of the host's `dash`, which needs only libSystem.
    pub(crate) fn shell() -> Vec<u8> {
        signed_copy("/bin/dash")
    }

    /// The rules of [BASE] about other processes.
    const OTHERS: [&str; 4] = [
        "(deny process-info*)\n(allow process-info* (target same-sandbox))\n",
        "(deny sysctl-read (sysctl-name-prefix \"kern.proc\"))\n",
        "(deny sysctl-read (sysctl-name-regex #\"^net\\..*pcb\"))\n",
        "(deny iokit-get-properties (iokit-property \"IOUserClientCreator\"))\n",
    ];

    fn plan(store: &Path, script: &str) -> BuildPlan {
        let tool = store.join("tool");
        let directory = store.join("build");
        let env = [
            ("out", directory.join("out")),
            ("tool", tool.clone()),
            ("store", store.into()),
            ("DYLD_FALLBACK_LIBRARY_PATH", "inside".into()),
        ]
        .map(|(key, value)| (key.to_owned(), value.to_str().unwrap().to_owned()))
        .into();
        BuildPlan {
            id: "fixture".into(),
            isolated: true,
            builder: tool.join("bin/sh"),
            builder_sha256: None,
            args: vec!["-eu".into(), "-c".into(), script.into()],
            env,
            inputs: vec![store.join("alias"), tool],
            directory,
        }
    }

    fn staged(store: &Path, script: &str) -> BuildPlan {
        let tool = store.join("tool");
        fs::create_dir_all(tool.join("bin")).unwrap();
        fs::write(tool.join("bin/sh"), shell()).unwrap();
        fs::set_permissions(tool.join("bin/sh"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(tool.join("data"), "staged\n").unwrap();
        // A staged root may itself be a link into another staged root.
        std::os::unix::fs::symlink("tool", store.join("alias")).unwrap();
        plan(store, script)
    }

    /// A link there could lead the user's own pnpm to another file.
    #[test]
    fn network_builds_leave_no_links_in_the_locks_of_pnpm() {
        // Not the directory of a real user.
        const NOBODY: u32 = u32::MAX - 1;
        let name = |uid: u32| format!("/private/tmp/pnpm-store-operation-locks-{uid}");
        let locks = PathBuf::from(name(NOBODY));
        let _ = fs::remove_dir_all(&locks);
        let build = tempfile::tempdir().unwrap();
        let build = build.path().canonicalize().unwrap();
        let rules = pnpm_locks(NOBODY).unwrap().unwrap();
        let run = |script: &str| {
            Command::new(LAUNCHER)
                .arg("-p")
                .arg(format!(
                    "(version 1)(allow default)(deny file-write*)\
                     (allow file-write* (subpath \"{}\")){NETWORK}{NETWORK_SERVICES}{rules}",
                    build.display()
                ))
                .args(["/bin/sh", "-c", script])
                .current_dir("/private/tmp")
                .output()
                .unwrap()
                .status
                .success()
        };
        let path = locks.display();
        let written = run(&format!(
            "mkdir -p {path} && chmod 700 {path} && echo x > {path}/lock"
        ));
        let symlink = run(&format!("ln -s /etc/hosts {path}/link"));
        let hard_link = run(&format!("ln {path}/lock {path}/hard"));
        let build = build.display();
        let moved = run(&format!("echo x > {build}/a && ln {build}/a {path}/moved"));
        let directory = run(&format!(
            "mkdir {build}/d && ln -s /etc {build}/d/l && mv {build}/d {path}/d"
        ));
        let removed = run(&format!("rm {path}/lock"));
        let replaced = run(&format!(
            "echo x > {build}/n && mv -f {build}/n {path}/lock"
        ));
        let gone = run(&format!("rmdir {path}")) || !locks.join("lock").exists();
        let within = run(&format!("ln {build}/a {build}/b"));
        let other = run(&format!("mkdir {}", name(NOBODY - 1)));
        fs::remove_dir_all(&locks).unwrap();
        assert!(written);
        assert!(!symlink && !hard_link && !moved && !other);
        assert!(!directory && !removed && !replaced && !gone);
        assert!(within, "a builder may link its own files");
    }

    const HASH: &str = "0123456789abcdfghijklmnpqrsvwxyz";

    /// Store objects that do not exist, with hashes spread like real ones.
    fn objects(directory: &Path, count: usize, name: &str) -> Vec<PathBuf> {
        let mut state: u64 = 1;
        let mut digit = |_| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            HASH.as_bytes()[(state >> 59) as usize] as char
        };
        let mut hash = || (0..32).map(&mut digit).collect::<String>();
        (0..count)
            .map(|_| directory.join(format!("{}-{name}", hash())))
            .collect()
    }

    /// Whether `sandbox-exec` starts `args` with these rules.
    fn allows(profile: &Profile, args: &[&OsStr]) -> bool {
        let output = Command::new(LAUNCHER)
            .args(profile.arguments())
            .args(args)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(setup_failure(false, &stderr), None);
        output.status.success()
    }

    /// Everything that a build with many inputs can open in and around a directory with
    /// store objects.
    fn opened(compare: Compare) -> Vec<&'static str> {
        let tmp = tempfile::Builder::new().tempdir_in("/private/tmp").unwrap();
        // Dots must not match other characters, here and in the names.
        let store = tmp.path().join("a.b/store");
        let changed = |at: usize| {
            let mut hash = HASH.to_owned();
            hash.replace_range(at..=at, "7");
            store.join(format!("{hash}-tool+1.0"))
        };
        let named = |name: &str| store.join(format!("{HASH}-{name}"));
        let own = format!("{HASH}-tool+1.0");
        let mut inputs = objects(&store, 102, "input");
        // A lock file that a flake uses has such a name, too.
        let lock = store.join(format!("{}x-yarn.lock", "7".repeat(31)));
        let undeclared = std::mem::replace(&mut inputs[0], store.join(&own));
        inputs[1].clone_from(&lock);
        let drv = std::mem::replace(
            &mut inputs[2],
            store.join(format!("{}-a.drv", "8".repeat(32))),
        );
        assert_ne!(drv, undeclared);
        let beside = |path: &Path, end: &str| {
            let mut name = path.as_os_str().to_owned();
            name.push(end);
            PathBuf::from(name)
        };
        let entries = [
            ("the input", store.join(&own)),
            ("an input named .lock", lock.clone()),
            ("another first character", changed(0)),
            ("another 16th character", changed(15)),
            ("another 17th character", changed(16)),
            ("another last character", changed(31)),
            ("the same hash with another name", named("other")),
            ("the start of the name", named("tool")),
            ("a longer name", named("tool+1.0x")),
            ("a name with - after it", named("tool+1.0-dev")),
            ("another character for the dot", named("tool+1x0")),
            ("no character for the plus", named("tool1.0")),
            ("the character before the plus twice", named("tooll1.0")),
            (".lock", named("tool+1.0.lock")),
            (".check", named("tool+1.0.check")),
            (".chroot", named("tool+1.0.chroot")),
            (".drv.lock", beside(&inputs[2], ".lock")),
            (".drv.out.lock", beside(&inputs[2], ".out.lock")),
            (".drv.chroot", beside(&inputs[2], ".chroot")),
            (".lock of an input named .lock", beside(&lock, ".lock")),
            ("the hash alone", store.join(HASH)),
            ("a longer hash", store.join(format!("{HASH}0-tool+1.0"))),
            ("the first 15 characters", store.join(&HASH[..15])),
            ("the first 16 characters", store.join(&HASH[..16])),
            ("characters before the hash", store.join(format!("0{own}"))),
            ("an undeclared object", undeclared.clone()),
            ("a name without a hash", store.join("tool+1.0")),
            ("one level down", store.join("sub").join(&own)),
            ("in .done", store.join(".done").join(&own)),
            ("the directory above", tmp.path().join("a.b").join(&own)),
            ("another directory", tmp.path().join("a.b/other").join(&own)),
            (
                "a longer directory",
                tmp.path().join("a.b/storex").join(&own),
            ),
            (
                "another character in the directory",
                tmp.path().join("axb/store").join(&own),
            ),
        ];
        for (_, path) in &entries {
            fs::create_dir_all(path).unwrap();
            fs::write(path.join("data"), "data\n").unwrap();
            fs::write(path.join("run"), "#!/usr/bin/true\n").unwrap();
            fs::set_permissions(path.join("run"), fs::Permissions::from_mode(0o755)).unwrap();
        }
        let link = store.join(&own).join("link");
        std::os::unix::fs::symlink(undeclared.join("data"), &link).unwrap();
        let inside = store.join(&own).join("flake.lock");
        for file in [&store.join(".alive"), &store.join(".builder"), &inside] {
            fs::write(file, "data\n").unwrap();
        }
        let file = objects(&store, 103, "file").remove(102);
        fs::write(&file, "data\n").unwrap();
        inputs.push(file.clone());
        let mut profile = profile(&inputs, &[], compare);
        for tool in ["/bin/cat", "/bin/ls", "/usr/bin/true"] {
            profile.text.push_str(&format!(
                "(allow process-exec file-read* (literal \"{tool}\"))\n"
            ));
        }
        let [cat, ls] = ["/bin/cat", "/bin/ls"].map(OsStr::new);
        let mut opened = Vec::new();
        for (what, path) in &entries {
            let ways = [
                allows(&profile, &[cat, path.join("data").as_os_str()]),
                allows(&profile, &[ls, path.as_os_str()]),
                allows(&profile, &[path.join("run").as_os_str()]),
            ];
            // Reading, listing and running go together.
            assert!(ways == [ways[0]; 3], "{what}: {ways:?}");
            if ways[0] {
                opened.push(*what);
            }
        }
        for (what, args) in [
            ("an input that is a file", [cat, file.as_os_str()]),
            ("flake.lock in the input", [cat, inside.as_os_str()]),
            ("the directory itself", [ls, store.as_os_str()]),
            (".alive", [cat, store.join(".alive").as_os_str()]),
            (".builder", [cat, store.join(".builder").as_os_str()]),
            ("a link out of the input", [cat, link.as_os_str()]),
            (
                "..",
                [cat, store.join(&own).join("../.builder").as_os_str()],
            ),
        ] {
            if allows(&profile, &args) {
                opened.push(what);
            }
        }
        opened
    }

    const INPUTS: [&str; 4] = [
        "the input",
        "an input named .lock",
        "an input that is a file",
        "flake.lock in the input",
    ];

    /// What `compare` opens besides the inputs.
    fn opened_besides(compare: Compare) -> Vec<&'static str> {
        let opened = opened(compare);
        for input in INPUTS {
            assert!(opened.contains(&input), "{input}: {opened:?}");
        }
        opened
            .into_iter()
            .filter(|what| !INPUTS.contains(what))
            .collect()
    }

    #[test]
    fn rules_for_names_open_only_the_inputs() {
        assert_eq!(opened_besides(Compare::Names), [""; 0]);
    }

    /// No two store objects have the same hash, and only store objects are beside the
    /// inputs where these rules are used.
    #[test]
    fn rules_for_hashes_open_only_names_with_the_same_hash() {
        assert_eq!(
            opened_besides(Compare::Hashes),
            [
                "the same hash with another name",
                "the start of the name",
                "a longer name",
                "a name with - after it",
                "another character for the dot",
                "no character for the plus",
                "the character before the plus twice",
                ".lock",
                ".check",
                ".chroot",
                ".drv.lock",
                ".drv.out.lock",
                ".drv.chroot",
                ".lock of an input named .lock",
            ]
        );
    }

    /// Everything here has the first 16 characters of an input's hash.
    #[test]
    fn rules_for_starts_open_only_names_that_start_the_same() {
        assert_eq!(
            opened_besides(Compare::Starts),
            [
                "another 17th character",
                "another last character",
                "the same hash with another name",
                "the start of the name",
                "a longer name",
                "a name with - after it",
                "another character for the dot",
                "no character for the plus",
                "the character before the plus twice",
                ".lock",
                ".check",
                ".chroot",
                ".drv.lock",
                ".drv.out.lock",
                ".drv.chroot",
                ".lock of an input named .lock",
                "the hash alone",
                "a longer hash",
                "the first 16 characters",
            ]
        );
    }

    #[test]
    fn only_plain_store_objects_share_a_rule() {
        let name = format!("{HASH}-tool");
        for directory in ["/nix/store", "/private/tmp/ab.cd", "/Users/a_b/x-1/inputs"] {
            let path = Path::new(directory).join(&name);
            assert_eq!(store_object(&path), Some((directory, &name[..])));
        }
        for path in [
            format!("/{name}"),
            format!("store/{name}"),
            format!("/nix/../store/{name}"),
            format!("/nix/./store/{name}"),
            format!("/nix//store/{name}"),
            format!("/a b/{name}"),
            format!("/a\"b/{name}"),
            format!("/a\\b/{name}"),
            format!("/a(b/{name}"),
            format!("/a)b/{name}"),
            format!("/a|b/{name}"),
            format!("/a[b/{name}"),
            format!("/a*b/{name}"),
            format!("/a+b/{name}"),
            format!("/a$b/{name}"),
            format!("/a\nb/{name}"),
            format!("/\u{e4}/{name}"),
            format!("/{}/{name}", "a".repeat(TEXT_LIMIT)),
            "/nix/store/tool".into(),
            format!("/nix/store/{HASH}"),
            format!("/nix/store/{HASH}.tool"),
            format!("/nix/store/{name}\""),
            format!("/nix/store/{name}\\"),
            format!("/nix/store/{name}|x"),
            format!("/nix/store/{name}(x"),
            format!("/nix/store/{name} x"),
            format!("/nix/store/{name}\u{e4}"),
            // Letters that no hash has.
            "/nix/store/0123456789abcdefghijklmnpqrsvwxy-tool".into(),
            "/nix/store/0123456789ABCDFGHIJKLMNPQRSVWXYZ-tool".into(),
            "/nix/store/0123456789abcdfghijklmnpqrsvwx|z-tool".into(),
        ] {
            let path = PathBuf::from(path);
            assert_eq!(store_object(&path), None, "{path:?}");
            for compare in Compare::ALL {
                let profile = profile(std::slice::from_ref(&path), &[], compare);
                assert!(
                    profile
                        .text
                        .contains("(allow process-exec file-read* (subpath (param \"P0\")))\n")
                );
                assert!(!profile.text.contains("(regex #\"^/"));
                assert!(!profile.text.contains("tool"));
                let mut param = OsString::from("P0=");
                param.push(&path);
                assert_eq!(profile.params[0], param);
            }
        }
        let inputs = ["a+b.c?d=e", "f"].map(|name| format!("/nix/store/{HASH}-{name}").into());
        let text = profile(&inputs, &[], Compare::Names).text;
        let rule = format!(
            "(allow process-exec file-read* (regex #\"^/nix/store/({HASH}-a\\+b\\.c\\?d=e|{HASH}-f)(/|$)\"))\n"
        );
        assert!(text.contains(&rule), "{text}");
        // Outputs do not share one.
        let output = [Path::new("/nix/store").join(name)];
        for compare in Compare::ALL {
            let profile = profile(&[], &output, compare);
            assert!(!profile.text.contains("(regex #\"^/"));
            assert!(profile.text.contains(
                "(allow process-exec file-read* file-write* (subpath (param \"P0\")))\n"
            ));
        }
    }

    /// The first comparison that fits, and no other rules for a build that would
    /// also fit with a rule for each path.
    #[test]
    fn builds_may_have_thousands_of_inputs() {
        let tmp = tempfile::Builder::new().tempdir_in("/private/tmp").unwrap();
        let dir = tmp.path();
        let long = dir.join("d".repeat(150));
        let build = dir.join("build");
        fs::create_dir_all(build.join("work")).unwrap();
        // Every rule that a build can have besides those for its paths.
        let grants = StoreGrants {
            host_shell: true,
            configd: true,
            network: true,
            shared: false,
        };
        let write = std::slice::from_ref(&build);
        let usual = "a-package-with-a-usual-name-1.0";
        let longest = &"n".repeat(178)[..];
        for (store, name, count, compare) in [
            (dir, usual, 1, Some(Compare::Names)),
            (dir, usual, 700, Some(Compare::Names)),
            (dir, "x", 1_300, Some(Compare::Names)),
            (dir, usual, 1_200, Some(Compare::Hashes)),
            (dir, longest, 250, Some(Compare::Names)),
            (&long, longest, 250, Some(Compare::Names)),
            (dir, usual, 1_600, Some(Compare::Hashes)),
            (dir, usual, 3_300, Some(Compare::Starts)),
            (dir, usual, 5_000, None),
        ] {
            let what = format!("{count} of {} in {}", name.len(), store.as_os_str().len());
            let mut inputs = objects(store, count, name);
            let sh = inputs[0].join("sh");
            fs::create_dir_all(&inputs[0]).unwrap();
            fs::write(&sh, shell()).unwrap();
            fs::set_permissions(&sh, fs::Permissions::from_mode(0o755)).unwrap();
            let mut command = Command::new(&sh);
            command.env_clear().args(["-c", "echo started"]);
            inputs.push("/private/tmp/tool".into());
            let commands = [
                (
                    compare,
                    isolate_store_command(&inputs, write, store, store, &build, grants, &command),
                ),
                // Others may use these directories, too.
                (
                    compare.filter(|compare| *compare == Compare::Names),
                    isolate_command(&inputs, &build, &command),
                ),
            ];
            for (compare, command) in commands {
                let Some(compare) = compare else {
                    let error = command.unwrap_err().to_string();
                    let (start, rest) = error.split_once("would be ").unwrap();
                    assert_eq!(
                        start,
                        format!(
                            "unsupported derivation: this build has {} inputs, too many for \
                             the macOS sandbox (its profile ",
                            inputs.len()
                        )
                    );
                    let size = rest.strip_suffix(" bytes, at most 65535)").unwrap();
                    assert!(size.parse::<usize>().unwrap() > PROFILE_LIMIT, "{error}");
                    continue;
                };
                let expected = profile(&inputs, write, compare);
                let mut command = command.unwrap();
                let text = command
                    .get_args()
                    .find_map(|arg| arg.to_str().filter(|arg| arg.starts_with("(version 1)")));
                assert!(
                    text.unwrap().starts_with(&expected.text),
                    "{what}: not {compare:?}"
                );
                let output = command.output().unwrap();
                assert_eq!(output.stdout, b"started\n", "{what}: {output:?}");
            }
            fs::remove_dir_all(&inputs[0]).unwrap();
        }
    }

    /// Others can put files beside the objects in the system store.
    #[test]
    fn inputs_in_the_system_store_always_have_rules_for_names() {
        let tmp = tempfile::Builder::new().tempdir_in("/private/tmp").unwrap();
        let dir = tmp.path();
        let write = [dir.to_owned()];
        let builder = Command::new("/usr/bin/true");
        let isolate = |inputs: &[PathBuf]| {
            let grants = StoreGrants::default();
            isolate_store_command(inputs, &write, dir, dir, dir, grants, &builder)
        };
        let name = "a-package-with-a-usual-name-1.0";
        let mut inputs = objects(Path::new("/nix/store"), 1_200, name);
        let command = isolate(&inputs[..800]).unwrap();
        let expected = profile(&inputs[..800], &write, Compare::Names).text;
        let mut args = command.get_args().filter_map(OsStr::to_str);
        assert!(args.any(|arg| arg.starts_with(&expected)));
        let refused = |inputs: &[PathBuf]| {
            let error = isolate(inputs).unwrap_err().to_string();
            assert!(error.contains("1200 inputs, too many"), "{error}");
        };
        refused(&inputs);
        // Also if only some of them are there.
        inputs.truncate(1);
        inputs.extend(objects(Path::new("/private/tmp/abcde"), 1_199, name));
        refused(&inputs);
        assert!(isolate(&inputs[1..]).is_ok());
    }

    /// Rules for names can be too long for the command line. The dots take up more there.
    #[test]
    fn rules_too_long_for_the_command_line_do_not_fit() {
        let tmp = tempfile::Builder::new().tempdir_in("/private/tmp").unwrap();
        let dir = tmp.path();
        // Not `dir`: a rule for all of it would replace those for the inputs.
        let write = [dir.join("build")];
        let inputs = objects(dir, 3_300, &format!("a{}", ".".repeat(177)));
        let names = profile(&inputs, &write, Compare::Names).check().unwrap();
        assert!(matches!(names, Check::Unusable(_)), "{names:?}");
        let grants = StoreGrants::default();
        let builder = Command::new("/usr/bin/true");
        let command = isolate_store_command(&inputs, &write, dir, dir, dir, grants, &builder);
        let expected = profile(&inputs, &write, Compare::Starts).text;
        let command = command.unwrap();
        let mut args = command.get_args().filter_map(OsStr::to_str);
        assert!(args.any(|arg| arg.starts_with(&expected)));
    }

    /// A build that fits with a rule for each path must not get rules that allow more.
    #[test]
    fn builds_whose_paths_fit_open_only_the_inputs() {
        let tmp = tempfile::Builder::new().tempdir_in("/private/tmp").unwrap();
        let write = [tmp.path().to_owned()];
        let command = Command::new("/usr/bin/true");
        let directory = Path::new("/private/tmp/abcde");
        let usual = "a-package-with-a-usual-name-1.0";
        // The number is how many inputs share a directory.
        for (name, together) in [(usual, 2_000), (usual, 1), ("x", 2)] {
            let mut inputs = objects(directory, 2_000, name);
            for (i, path) in inputs.iter_mut().enumerate() {
                let name = path.file_name().unwrap().to_owned();
                *path = directory.join(format!("p{}", i / together)).join(name);
            }
            let names = |count: usize| profile(&inputs[..count], &write, Compare::Names);
            let paths = |count: usize| {
                let mut profile = profile(&[], &write, Compare::Names);
                for path in &inputs[..count] {
                    profile.allow(INPUT, "subpath", path);
                }
                profile
            };
            let fits = |profile: Profile| matches!(profile.check().unwrap(), Check::Fits);
            // The largest number of inputs that fits.
            let (mut most, mut large) = (1, inputs.len());
            while large - most > 1 {
                let middle = usize::midpoint(most, large);
                if fits(names(middle)) {
                    most = middle;
                } else {
                    large = middle;
                }
            }
            let what = format!(
                "{most} of {}, {}, {together}",
                name.len(),
                directory.display()
            );
            println!("{what}");
            assert!(!fits(paths(most + 1)), "{what}");
            let command = isolate_command(&inputs[..most], &write[0], &command).unwrap();
            let expected = names(most).text;
            assert!(command.get_args().any(|arg| arg == &expected[..]), "{what}");
        }
    }

    /// What fits by the calculated size must really fit.
    #[test]
    fn the_calculated_size_of_a_profile_is_not_too_small() {
        let directory = Path::new("/private/tmp/abcde");
        for compare in Compare::ALL {
            // How many inputs share a directory.
            for together in [1, 2, 20, usize::MAX] {
                // Only a profile that is too large gets its real size reported.
                let mut count = 1_000;
                let (calculated, real) = loop {
                    let mut inputs = objects(directory, count, "a-package-with-a-usual-name-1.0");
                    for (i, path) in inputs.iter_mut().enumerate() {
                        let name = path.file_name().unwrap().to_owned();
                        *path = directory.join(format!("p{}", i / together)).join(name);
                    }
                    let profile = profile(&inputs, &[], compare);
                    if let Check::TooLarge(real) = profile.check().unwrap() {
                        break (profile.size, real);
                    }
                    count *= 2;
                };
                let what = format!("{compare:?}, {together}: {calculated}, really {real}");
                println!("{what}");
                assert!(real <= calculated + (PROFILE_LIMIT - FITS), "{what}");
            }
        }
    }

    /// What the build below does with its own files: its tools work.
    const OWN: &str = "own: list the attributes\nown: read an attribute\n\
                       own: write an attribute\nown: read the access list\n\
                       own: read a link\nown: rename a file\nown: delete a link\n\
                       own: list .done\nown: stat .done\nown: list what is in .done\n\
                       own: open a file in .done\ndone\n";

    /// What a store-path build can do in `/private` and `/tmp`.
    fn above_the_build(network: bool) -> String {
        let entry = tempfile::Builder::new()
            .prefix("jdix-test-names-")
            .tempdir_in("/private/tmp")
            .unwrap();
        fs::write(entry.path().join("inner"), "secret\n").unwrap();
        let file = tempfile::Builder::new()
            .prefix("jdix-test-names-")
            .tempfile_in("/private/tmp")
            .unwrap();
        fs::write(file.path(), "secret\n").unwrap();
        // Removed when it is dropped, also if the test fails.
        let link = tempfile::Builder::new()
            .prefix("jdix-test-names-")
            .make_in("/private/tmp", |path| {
                std::os::unix::fs::symlink("target", path)
            })
            .unwrap();

        let store = tempfile::Builder::new().tempdir_in("/private/tmp").unwrap();
        let physical = store.path();
        let tool = physical.join("tool");
        fs::create_dir(&tool).unwrap();
        let sh = tool.join("sh");
        fs::write(&sh, shell()).unwrap();
        fs::set_permissions(&sh, fs::Permissions::from_mode(0o755)).unwrap();
        for program in [
            "/bin/ls",
            "/bin/mv",
            "/bin/rm",
            "/usr/bin/stat",
            "/usr/bin/xattr",
        ] {
            let copy = tool.join(Path::new(program).file_name().unwrap());
            fs::write(&copy, signed_copy(program)).unwrap();
            fs::set_permissions(&copy, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let build = physical.join("build");
        fs::create_dir(&build).unwrap();
        fs::write(build.join("file"), "").unwrap();
        // Where the executor collects the outputs once the builder exited. A
        // process that the builder left keeps its rules.
        for parent in [physical, &build] {
            fs::create_dir(parent.join(".done")).unwrap();
            fs::write(parent.join(".done/output"), "").unwrap();
        }
        std::os::unix::fs::symlink("target", build.join("link")).unwrap();
        for file in [file.path(), &build.join("file")] {
            for (program, args) in [
                ("/usr/bin/xattr", &["-w", "user.jdix", "value"][..]),
                ("/bin/chmod", &["+a", "everyone allow readattr"][..]),
            ] {
                let status = Command::new(program).args(args).arg(file).status();
                assert!(status.unwrap().success(), "{program}");
            }
        }
        let mut command = Command::new(&sh);
        command
            .env_clear()
            .env("dir", entry.path())
            .env("store", physical)
            .env("file", file.path())
            .env("link", link.path())
            .env("PATH", &tool);
        command.args([
            "-c",
            r#"
            has() { for name in "$1"/*; do case "$name" in *"${2##*/}") echo "$3" ;; esac; done; }
            has /tmp "$dir" "lists /tmp"
            has /private/tmp "$file" "lists /private/tmp"
            has "$store" tool "lists its own store directory"
            has "$dir" inner "lists a directory in it"
            has /private tmp "lists /private"
            has /private/var tmp "lists /private/var"
            has /private/etc hosts "lists /private/etc"
            (read -r line < "$file") 2>/dev/null && echo "reads a file"
            (read -r line < "$dir/inner") 2>/dev/null && echo "reads a file in a directory"
            (echo x > "$file") 2>/dev/null && echo "writes a file"
            (echo x > /private/tmp/jdix-test-names) 2>/dev/null && echo "creates a file"
            test -s "$file" && echo "stats a file"
            (read -r line < /private/etc/passwd) 2>/dev/null && echo "reads /private/etc/passwd"
            test -e /private/tftpboot && echo "stats /private/tftpboot"
            tools() {
                test "$(xattr "$1" 2>/dev/null)" && echo "$3list the attributes"
                test "$(xattr -p user.jdix "$1" 2>/dev/null)" && echo "$3read an attribute"
                xattr -w user.jdix x "$1" 2>/dev/null && echo "$3write an attribute"
                case "$(ls -lde "$1" 2>/dev/null)" in *"allow readattr"*) echo "$3read the access list" ;; esac
                test "$(stat -f %Y "$2" 2>/dev/null)" = target && echo "$3read a link"
                mv "$1" "$1.moved" 2>/dev/null && echo "$3rename a file"
                rm "$2" 2>/dev/null && echo "$3delete a link"
            }
            tools "$file" "$link" "in /tmp: "
            tools file link "own: "
            collected() {
                for name in "$1"/.[!.]*; do test "${name##*/}" = .done && echo "$2list .done"; done
                test -e "$1/.done" && echo "$2stat .done"
                for name in "$1/.done"/*; do test "${name##*/}" = output && echo "$2list what is in .done"; done
                (: < "$1/.done/output") 2>/dev/null && echo "$2open a file in .done"
            }
            collected . "own: "
            collected "$store" "in the store directory: "
            echo done
            "#,
        ]);
        let grants = StoreGrants {
            network,
            ..StoreGrants::default()
        };
        let store = Path::new("/tmp").join(physical.file_name().unwrap());
        let output = isolate_store_command(
            &[tool],
            std::slice::from_ref(&build),
            &store,
            physical,
            &build,
            grants,
            &command,
        )
        .unwrap()
        .output()
        .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    #[test]
    fn builds_without_network_only_list_the_directories_above() {
        assert_eq!(
            PARENT_NAMES,
            "(allow file-read-data (literal \"/private\") (literal \"/private/tmp\"))\n"
        );
        let listed = "lists /tmp\nlists /private/tmp\n\
                      lists its own store directory\nlists /private\n";
        let own = OWN.strip_suffix("done\n").unwrap();
        let expected = format!("{listed}{own}in the store directory: list .done\ndone\n");
        assert_eq!(above_the_build(false), expected);
    }

    #[test]
    fn network_builds_cannot_list_the_directories_above() {
        assert_eq!(above_the_build(true), OWN);
    }

    /// Run `script` as a store-path build whose tools are `sh`, `cat`, `ls`, `readlink`
    /// and `tee`.
    fn run_with_streams(network: bool, stdin: Stdio, script: &str) -> Output {
        let store = tempfile::Builder::new().tempdir_in("/private/tmp").unwrap();
        let physical = store.path();
        let tool = physical.join("tool");
        fs::create_dir(&tool).unwrap();
        for (name, program) in [
            ("sh", "/bin/dash"),
            ("cat", "/bin/cat"),
            ("ls", "/bin/ls"),
            ("readlink", "/usr/bin/readlink"),
            ("tee", "/usr/bin/tee"),
        ] {
            fs::write(tool.join(name), signed_copy(program)).unwrap();
            fs::set_permissions(tool.join(name), fs::Permissions::from_mode(0o755)).unwrap();
        }
        let build = physical.join("build");
        fs::create_dir(&build).unwrap();
        let mut command = Command::new(tool.join("sh"));
        command
            .env_clear()
            .env("PATH", &tool)
            .args(["-euc", script]);
        let grants = StoreGrants {
            network,
            ..StoreGrants::default()
        };
        isolate_store_command(
            &[tool],
            std::slice::from_ref(&build),
            &Path::new("/tmp").join(physical.file_name().unwrap()),
            physical,
            &build,
            grants,
            &command,
        )
        .unwrap()
        .stdin(stdin)
        .output()
        .unwrap()
    }

    #[test]
    fn builds_open_their_standard_streams_by_name() {
        let input = |text: &str| {
            let mut file = tempfile::tempfile().unwrap();
            file.write_all(text.as_bytes()).unwrap();
            std::io::Seek::rewind(&mut file).unwrap();
            Stdio::from(file)
        };
        let piped = || {
            let (reader, mut writer) = std::io::pipe().unwrap();
            writer.write_all(b"text\n").unwrap();
            Stdio::from(reader)
        };
        let script = r#"
            cat /dev/stdin
            echo to stdout > /dev/stdout
            echo to stderr > /dev/stderr
            echo twice | tee /dev/stderr
            echo piped | cat /dev/stdin
            readlink /dev/stdin /dev/stdout /dev/stderr
        "#;
        let rest = "to stdout\ntwice\npiped\nfd/0\nfd/1\nfd/2\n";
        for network in [false, true] {
            for (stdin, read) in [
                (input("text\n"), "text\n"),
                (piped(), "text\n"),
                (input(""), ""),
                (Stdio::null(), ""),
            ] {
                let output = run_with_streams(network, stdin, script);
                assert!(output.status.success(), "{output:?}");
                let stdout = String::from_utf8(output.stdout).unwrap();
                assert_eq!(stdout, format!("{read}{rest}"), "{network}");
                assert_eq!(output.stderr, b"to stderr\ntwice\n", "{network}");
            }
        }
    }

    #[test]
    fn builds_open_nothing_else_in_dev() {
        let mut secret = tempfile::tempfile().unwrap();
        secret.write_all(b"secret\n").unwrap();
        std::io::Seek::rewind(&mut secret).unwrap();
        // The launcher would inherit it.
        rustix::io::fcntl_setfd(&secret, rustix::io::FdFlags::empty()).unwrap();
        let secret = std::os::fd::AsRawFd::as_raw_fd(&secret);
        // macOS 15 accepts a slash after a link to a file. There, this name is
        // the build's own input like the one without the slash.
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("file"), "").unwrap();
        std::os::unix::fs::symlink("file", tmp.path().join("link")).unwrap();
        let slash = match fs::metadata(tmp.path().join("link/")) {
            Ok(_) => "",
            Err(_) => "stdin/",
        };
        let script = format!(
            r#"
            for name in {slash} tty console ptmx disk0 bpf0 stdin.x autofs_nowait; do
                test ! -e "/dev/$name" || echo "sees $name"
                test ! -L "/dev/$name" || echo "sees the link $name"
                ! cat "/dev/$name" 2>/dev/null || echo "reads $name"
            done
            ! ls /dev 2>/dev/null || echo "lists /dev"
            ! (: > /dev/stdin) 2>/dev/null || echo "writes to its input"
            ! (: > /dev/jdix-test) 2>/dev/null || echo "creates a file"
            ! cat /dev/fd/{secret} 2>/dev/null || echo "reads a descriptor of another process"
            echo done
            "#
        );
        for name in ["tty", "console", "ptmx", "disk0", "autofs_nowait"] {
            let path = Path::new("/dev").join(name);
            assert!(path.symlink_metadata().is_ok(), "no {name} on this macOS");
        }
        for network in [false, true] {
            let output = run_with_streams(network, Stdio::null(), &script);
            assert!(output.status.success(), "{output:?}");
            // `/dev/null` is open for reading only here.
            assert_eq!(String::from_utf8(output.stdout).unwrap(), "done\n");
        }
    }

    #[test]
    fn builds_miss_absent_files_in_etc_and_read_no_others() {
        assert_eq!(ETC_LINK, "(allow file-read-metadata (literal \"/etc\"))\n");
        for name in ["passwd", "hosts", "ssl"] {
            let path = Path::new("/private/etc").join(name);
            assert!(path.symlink_metadata().is_ok(), "no {name} on this macOS");
        }
        let script = r#"
            tell() {
                case "$1" in
                *"No such file"*) echo "$2: missing" ;;
                *"not permitted"*) echo "$2: refused" ;;
                *) echo "$2: works" ;;
                esac
            }
            for path in etc/jdix-test-missing etc/passwd etc/ssl/jdix-test-missing; do
                for path in "/$path" "/private/$path"; do
                    tell "$(cat "$path" 2>&1 >/dev/null || :)" "read $path"
                    tell "$(ls -ld "$path" 2>&1 >/dev/null || :)" "stat $path"
                done
            done
            for path in /etc/ /private/etc /private/etc/ /etc/ssl/; do
                tell "$(ls "$path" 2>&1 >/dev/null || :)" "list $path"
            done
            tell "$(cat /etc/hosts 2>&1 >/dev/null || :)" "read /etc/hosts"
            tell "$(ls -ld /private/etc 2>&1 >/dev/null || :)" "stat /private/etc"
            readlink /etc
        "#;
        // Only the network rules also open the details of the folder.
        for (network, more) in [(false, "refused"), (true, "works")] {
            let output = run_with_streams(network, Stdio::null(), script);
            assert!(output.status.success(), "{output:?}");
            let mut expected = String::new();
            for (path, answer) in [
                ("etc/jdix-test-missing", "missing"),
                ("etc/passwd", "refused"),
                ("etc/ssl/jdix-test-missing", "missing"),
            ] {
                for path in [format!("/{path}"), format!("/private/{path}")] {
                    expected += &format!("read {path}: {answer}\nstat {path}: {answer}\n");
                }
            }
            for path in ["/etc/", "/private/etc", "/private/etc/", "/etc/ssl/"] {
                expected += &format!("list {path}: refused\n");
            }
            expected +=
                &format!("read /etc/hosts: {more}\nstat /private/etc: {more}\nprivate/etc\n");
            let stdout = String::from_utf8(output.stdout).unwrap();
            assert_eq!(stdout, expected, "network: {network}");
        }
    }

    /// Every change needs the test below on each supported macOS.
    #[test]
    fn the_network_rules_are_the_tested_ones() {
        assert_eq!(
            NETWORK,
            "(allow network-outbound (remote tcp4 \"*:*\") (remote udp4 \"*:*\"))\n\
             (deny network-outbound (remote tcp \"localhost:*\") (remote udp \"localhost:*\"))\n\
             (deny network-outbound (remote udp \"*:*\"))\n\
             (allow network-outbound (literal \"/private/var/run/mDNSResponder\"))\n"
        );
        assert!(!NETWORK_SERVICES.contains("network"));
        assert!(!NETWORK_SERVICES.contains("socket"));
    }

    /// Set to the targets in the sandboxed process of the test below.
    const TARGETS: &str = "JDIX_TEST_TARGETS";
    /// The path of the target `unix`.
    const UNIX_TARGET: &str = "JDIX_TEST_UNIX_TARGET";

    /// This test in the sandbox, with `rules` and the variables `env`. Returns
    /// what it prints up to `end`. The program is a copy in `dir`, since the
    /// target directory may be one that the sandbox sees under another path.
    fn run_probe(dir: &Path, rules: &str, env: &[(&str, &OsStr)], end: &str) -> String {
        let probe = dir.join("probe");
        if !probe.exists() {
            fs::copy(std::env::current_exe().unwrap(), &probe).unwrap();
        }
        let mut profile = profile(&[], &[dir.to_owned()], Compare::Names);
        profile.text.push_str(rules);
        let mut builder = Command::new(&probe);
        builder
            .env_clear()
            .envs(env.iter().copied())
            .args(["--exact", "--nocapture"])
            .arg(std::thread::current().name().unwrap());
        let output = launch(profile, dir, &builder).unwrap().output().unwrap();
        // One that didn't start or finish says nothing about the rules.
        assert!(output.status.success(), "{output:?}");
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains(end), "{text}");
        text
    }

    /// How Seatbelt matches addresses is not documented, so ask it.
    #[test]
    fn network_builds_cannot_reach_this_host() {
        if let Ok(targets) = std::env::var(TARGETS) {
            targets.split(' ').for_each(contact);
            return println!("tried all");
        }
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        let (sender, received) = std::sync::mpsc::channel();
        let v4 = listen("0.0.0.0", &sender);
        let v6 = listen("::", &sender);
        // Neither character may break the probe.
        let path = dir.join("a =socket");
        let unix = UnixListener::bind(&path).unwrap();
        std::thread::spawn({
            let sender = sender.clone();
            move || {
                for stream in unix.incoming() {
                    let text = io::read_to_string(stream.unwrap()).unwrap();
                    sender.send(text).unwrap();
                }
            }
        });
        let mut targets = vec!["unix".to_owned()];
        for address in host_addresses() {
            let port = if address.contains(':') && !address.contains("::ffff:") {
                v6
            } else {
                v4
            };
            targets.extend(["tcp", "udp"].map(|kind| format!("{kind}={address}={port}")));
        }

        let joined = targets.join(" ");
        let reached = |rules: &str| {
            let env = [
                (TARGETS, OsStr::new(&joined)),
                (UNIX_TARGET, path.as_os_str()),
            ];
            let text = run_probe(&dir, rules, &env, "tried all");
            assert_eq!(text.matches("tried ").count(), targets.len() + 1, "{text}");
            let moment = std::time::Duration::from_millis(500);
            std::iter::from_fn(|| received.recv_timeout(moment).ok()).collect::<BTreeSet<String>>()
        };
        // The listeners work, also for addresses in another form.
        let open = reached("(allow system-socket)(allow network-outbound)");
        for target in [
            targets[0].clone(),
            format!("tcp=127.0.0.1={v4}"),
            format!("udp=127.0.0.1={v4}"),
            format!("tcp=::1={v6}"),
            format!("tcp=::ffff:127.0.0.1={v4}"),
            format!("udp=::ffff:127.0.0.1={v4}"),
        ] {
            assert!(open.contains(&target), "{target}: {open:?}");
        }
        assert_eq!(reached(NETWORK), BTreeSet::new());
        assert_eq!(
            reached(&[NETWORK, NETWORK_SERVICES].concat()),
            BTreeSet::new()
        );
    }

    /// Set in the sandboxed process of the test below.
    const OPEN_ALL: &str = "JDIX_TEST_OPEN_ALL";

    #[test]
    fn network_builds_only_open_ip_and_unix_sockets() {
        if std::env::var_os(OPEN_ALL).is_some() {
            return open_all();
        }
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        let opened = |rules: &str| {
            let text = run_probe(&dir, rules, &[(OPEN_ALL, OsStr::new("1"))], "tried all");
            text.lines()
                .filter_map(|line| line.strip_prefix("opened "))
                .map(|line| line.split_once(' ').unwrap())
                .map(|(family, kind)| (family.parse().unwrap(), kind.parse().unwrap()))
                .collect::<BTreeSet<(u16, u32)>>()
        };
        let expected: BTreeSet<_> = [
            AddressFamily::UNIX,
            AddressFamily::INET,
            AddressFamily::INET6,
        ]
        .into_iter()
        .flat_map(|family| {
            [SocketType::STREAM, SocketType::DGRAM].map(|kind| (family.as_raw(), kind.as_raw()))
        })
        .collect();
        // The attempts work: Seatbelt is what refuses the others.
        let all = opened(&[NETWORK, "(allow system-socket)"].concat());
        assert!(
            all.is_superset(&expected) && all.len() > expected.len(),
            "{all:?}"
        );
        assert_eq!(opened(&[NETWORK, NETWORK_SERVICES].concat()), expected);
    }

    /// Try to open a socket of each family, type and protocol.
    fn open_all() {
        println!();
        for family in 0..=255 {
            for kind in 0..=8 {
                let opens = (0..=255).any(|protocol| {
                    let protocol = std::num::NonZeroU32::new(protocol);
                    let (family, kind) =
                        (AddressFamily::from_raw(family), SocketType::from_raw(kind));
                    socket(family, kind, protocol.map(Protocol::from_raw)).is_ok()
                });
                if opens {
                    println!("opened {family} {kind}");
                }
            }
        }
        println!("tried all");
    }

    /// Report what arrives at `address` over TCP and UDP. Returns the port.
    fn listen(address: &str, sender: &std::sync::mpsc::Sender<String>) -> u16 {
        // The port has to be free for both.
        let (tcp, udp) = std::iter::repeat_with(|| {
            let tcp = TcpListener::bind((address, 0)).unwrap();
            let port = tcp.local_addr().unwrap().port();
            UdpSocket::bind((address, port)).ok().map(|udp| (tcp, udp))
        })
        .take(20)
        .find_map(|pair| pair)
        .unwrap();
        let port = tcp.local_addr().unwrap().port();
        if address.contains(':') {
            let _ = udp.join_multicast_v6(&"ff02::fb".parse().unwrap(), 0);
        } else {
            let group = "224.0.0.251".parse().unwrap();
            let _ = udp.join_multicast_v4(&group, &Ipv4Addr::UNSPECIFIED);
        }
        let streams = sender.clone();
        std::thread::spawn(move || {
            for stream in tcp.incoming() {
                let text = io::read_to_string(stream.unwrap()).unwrap();
                streams.send(text).unwrap();
            }
        });
        let packets = sender.clone();
        std::thread::spawn(move || {
            let mut buffer = [0; 200];
            while let Ok(length) = udp.recv(&mut buffer) {
                let text = String::from_utf8_lossy(&buffer[..length]).into_owned();
                packets.send(text).unwrap();
            }
        });
        port
    }

    /// The addresses of this host in every form, and those of groups. Those
    /// that need an interface name it by its number.
    fn host_addresses() -> BTreeSet<String> {
        let output = Command::new("/sbin/ifconfig").output().unwrap();
        let text = String::from_utf8(output.stdout).unwrap();
        let mut found: BTreeSet<String> = [
            "0.0.0.0",
            "255.255.255.255",
            "224.0.0.1",
            "224.0.0.251",
            "::",
            "::ffff:0.0.0.0",
            "::ffff:224.0.0.251",
        ]
        .map(String::from)
        .into();
        for line in text.lines() {
            let words: Vec<&str> = line.split_whitespace().collect();
            let after = |key: &str| {
                let index = words.iter().position(|word| *word == key)?;
                words.get(index + 1).copied()
            };
            if let Some(address) = after("inet") {
                found.insert(address.into());
                found.insert(format!("::ffff:{address}"));
                found.insert(format!("::{address}"));
            }
            found.extend(after("broadcast").map(String::from));
            if let Some(address) = after("inet6") {
                let plain = address.split('%').next().unwrap();
                match after("scopeid") {
                    None => drop(found.insert(plain.into())),
                    Some(scope) => {
                        let scope = u32::from_str_radix(scope.trim_start_matches("0x"), 16);
                        let scope = scope.unwrap();
                        for address in [plain, "ff02::1", "ff02::fb"] {
                            found.insert(format!("{address}%{scope}"));
                        }
                    }
                }
            }
        }
        found
    }

    /// Send the text of `target` to it. The sandbox may refuse that.
    fn contact(target: &str) {
        let parts: Vec<&str> = target.split('=').collect();
        match parts[..] {
            ["unix"] => {
                let path = std::env::var_os(UNIX_TARGET).unwrap();
                if let Ok(mut stream) = UnixStream::connect(path) {
                    let _ = stream.write_all(target.as_bytes());
                }
            }
            [kind, address, port] => {
                let (address, scope) = address.split_once('%').unwrap_or((address, "0"));
                let port = port.parse().unwrap();
                let address = match address.parse().unwrap() {
                    IpAddr::V4(v4) => SocketAddr::from((v4, port)),
                    IpAddr::V6(v6) => SocketAddrV6::new(v6, port, 0, scope.parse().unwrap()).into(),
                };
                if kind == "tcp" {
                    let limit = std::time::Duration::from_millis(500);
                    if let Ok(mut stream) = TcpStream::connect_timeout(&address, limit) {
                        let _ = stream.write_all(target.as_bytes());
                    }
                } else {
                    // One of the standard library would bind it first, which
                    // the sandbox refuses.
                    let family = match address {
                        SocketAddr::V4(_) => AddressFamily::INET,
                        SocketAddr::V6(_) => AddressFamily::INET6,
                    };
                    let socket = socket(family, SocketType::DGRAM, None).unwrap();
                    let _ = set_socket_broadcast(&socket, true);
                    let _ = sendto(&socket, target.as_bytes(), SendFlags::empty(), &address);
                }
            }
            _ => panic!("{target}"),
        }
        println!("\ntried {target}");
    }

    #[test]
    fn environment_and_paths_reach_only_the_inner_process() {
        let plan = plan(Path::new("/private/store"), "");
        let mut builder = Command::new(&plan.builder);
        builder
            .env_clear()
            .env("DYLD_INSERT_LIBRARIES", "inside")
            .args(["two words", "X=1"]);
        let sandbox = plan.isolate(&builder).unwrap();
        assert_eq!(sandbox.get_program(), LAUNCHER);
        assert_eq!(sandbox.get_envs().count(), 0);
        assert_eq!(
            sandbox.get_current_dir(),
            Some(Path::new("/private/store/build/work"))
        );
        let args: Vec<_> = sandbox.get_args().map(|s| s.to_str().unwrap()).collect();
        assert!(args.ends_with(&[
            "/usr/bin/env",
            "-i",
            "--",
            "DYLD_INSERT_LIBRARIES=inside",
            "/private/store/tool/bin/sh",
            "two words",
            "X=1",
        ]));
        let text = args[args.iter().position(|a| *a == "-p").unwrap() + 1];
        assert!(text.starts_with("(version 1)\n(deny default)\n"));
        assert!(!text.contains("network") && !text.contains("/private/store"));
        for param in [
            "P0=/private/store/alias",
            "P1=/private/store/tool",
            "P2=/private/store/build",
            "P3=/private",
            "P4=/private/store",
        ] {
            assert!(args.windows(2).any(|a| a == ["-D", param]), "{param}");
        }
        assert!(text.contains("(allow process-exec file-read* (subpath (param \"P1\")))"));
        assert!(
            text.contains("(allow process-exec file-read* file-write* (subpath (param \"P2\")))")
        );
        assert!(text.contains("(allow file-read-metadata (literal (param \"P4\")))"));
        assert_eq!(text.matches("(param ").count(), 5);

        let mut named = Command::new(&plan.builder);
        named.env("A=B", "x");
        assert!(plan.isolate(&named).is_err());
        assert!(plan.isolate(&Command::new("/private/a=b")).is_err());
    }

    /// A passing failure must not give a build rules that allow more.
    #[test]
    fn only_the_size_of_a_profile_leads_to_other_rules() {
        let failed = |error: Errno| Check::new(Err(error.into()));
        assert!(matches!(failed(Errno::TOOBIG), Ok(Check::Unusable(_))));
        for error in [Errno::MFILE, Errno::AGAIN, Errno::NOMEM, Errno::NOENT] {
            assert!(failed(error).is_err(), "{error}");
        }
        let ended = |status: i32, stderr: &str| {
            Check::new(Ok(Output {
                status: ExitStatus::from_raw(status),
                stdout: Vec::new(),
                stderr: stderr.into(),
            }))
        };
        let exit = |code: i32, stderr: &str| ended(code << 8, stderr);
        assert!(matches!(exit(0, ""), Ok(Check::Fits)));
        let refused = "sandbox-exec: execvp() of '/usr/bin/true' failed: Operation not permitted\n";
        assert!(matches!(exit(71, refused), Ok(Check::Fits)));
        let large = "sandbox-exec: data object length 87938 exceeds maximum (65535)\n";
        assert!(matches!(exit(65, large), Ok(Check::TooLarge(87_938))));
        assert!(exit(65, "sandbox-exec: something else\n").is_err());
        let aborted = ended(6, "Assertion failed\n");
        assert!(matches!(aborted, Ok(Check::Unusable(_))));
        assert!(ended(9, "").is_err());
    }

    #[test]
    fn only_sandbox_exec_setup_failures_refuse_builds() {
        assert_eq!(
            setup_failure(false, "sandbox-exec: unbound variable: bogus\n"),
            Some("sandbox-exec: unbound variable: bogus".into())
        );
        assert_eq!(
            setup_failure(
                false,
                "sandbox-exec: execvp() of '/usr/bin/true' failed: Operation not permitted\n"
            ),
            None
        );
        assert_eq!(setup_failure(true, "sandbox-exec: noise"), None);
        assert_eq!(setup_failure(false, "true: crashed"), None);
        let error = SandboxError::Setup {
            message: "sandbox-exec: sandbox_apply: Operation not permitted".into(),
            hint: SandboxHint::Unknown,
        };
        assert_eq!(
            BuildError::from(error).to_string(),
            "sandbox-exec could not create the build sandbox: \
             sandbox-exec: sandbox_apply: Operation not permitted"
        );
        assert!(
            SandboxError::Launch(std::io::ErrorKind::NotFound.into())
                .to_string()
                .starts_with("could not launch /usr/bin/sandbox-exec for isolated build: ")
        );
    }

    #[test]
    fn host_sandbox_is_verified() {
        assert_eq!(
            super::super::check_sandbox().unwrap(),
            SandboxCheck::Verified
        );
    }

    /// The same guarantees as Bubblewrap: staged inputs are read-only, only
    /// the build directory is writable, nothing else on the host is visible
    /// except what [BASE] lists,
    /// the environment is exactly the derivation's, and loader variables
    /// reach the builder.
    #[test]
    fn builds_see_only_staged_inputs_and_write_only_their_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let store: PathBuf = tmp.path().canonicalize().unwrap();
        fs::write(store.join("secret"), "unstaged\n").unwrap();
        // The build must fail to read this because of the profile, not
        // because this macOS version lacks it.
        assert!(Path::new("/System/Library/CoreServices/iOSSystemVersion.plist").exists());
        let plan = staged(
            &store,
            r#"
            test "$DYLD_FALLBACK_LIBRARY_PATH" = inside
            test -z "${USER+x}"
            test "$HOME" = /homeless-shelter
            test "$(pwd)" = "${out%/out}/work"
            read -r line < "$tool/data"
            test "$line" = staged
            read -r line < "$store/alias/data"
            test "$line" = staged
            ! (printf x > "$tool/data") 2>/dev/null || exit 1
            ! (printf x > "$tool/new") 2>/dev/null || exit 1
            ! (read -r line < "$store/secret") 2>/dev/null || exit 1
            ! (printf x > "$store/escape") 2>/dev/null || exit 1
            ! (read -r line < /etc/hosts) 2>/dev/null || exit 1
            # The macOS version is readable, but not the files next to it.
            services=/System/Library/CoreServices
            test -f "$services/SystemVersion.plist"
            version=
            while read -r line; do
                case "$line" in "<key>ProductVersion</key>") read -r version ;; esac
            done < "$services/SystemVersion.plist"
            case "$version" in "<string>"[0-9]*"</string>") ;; *) exit 1 ;; esac
            ! (read -r line < "$services/iOSSystemVersion.plist") 2>/dev/null || exit 1
            ! test -e /bin/sh || exit 1
            # Only the environment trampoline, /usr/bin/env, of the host's tools.
            ! test -e /usr/bin/uname || exit 1
            ! (/usr/bin/true) 2>/dev/null || exit 1
            printf scratch > scratch
            "$tool/bin/sh" -c 'printf "%s\n" "$0" > "$out"' built
            "#,
        );
        let out = plan.output_path();
        let built = plan.execute_trusted().unwrap();
        assert_eq!(built.path, out);
        assert_eq!(fs::read_to_string(&out).unwrap(), "built\n");
        assert_eq!(
            fs::read_to_string(store.join("tool/data")).unwrap(),
            "staged\n"
        );
        assert!(!store.join("tool/new").exists() && !store.join("escape").exists());
    }

    #[test]
    fn builds_signal_only_their_own_processes() {
        let tmp = tempfile::tempdir().unwrap();
        let store: PathBuf = tmp.path().canonicalize().unwrap();
        let mut plan = staged(
            &store,
            r#"
            # Runs until `run` is empty, or gone with the work directory, which
            # is removed whether or not the build succeeds.
            busy='while test -s run; do :; done'
            echo > run
            "$tool/bin/sh" -c "$busy" &
            child=$!
            kill -0 "$child"
            kill "$child"
            # If the signal had no effect, `wait` must still return.
            : > run
            status=0
            wait "$child" || status=$?
            test "$status" -eq 143
            # The subshell that started this one has exited.
            echo > run
            orphan=$("$tool/bin/sh" -c "$busy" >/dev/null & echo "$!")
            kill "$orphan"
            ! kill -0 "$outside" 2>/dev/null || exit 1
            ! kill "$outside" 2>/dev/null || exit 1
            printf done > "$out"
            "#,
        );
        let mut outside = Command::new("/bin/sleep").arg("60").spawn().unwrap();
        plan.env.insert("outside".into(), outside.id().to_string());
        let built = plan.execute_trusted();
        // Only this SIGKILL ends it, not the build's SIGTERM.
        outside.kill().unwrap();
        assert_eq!(outside.wait().unwrap().signal(), Some(9));
        built.unwrap();
    }

    /// `look NAME=PID...` prints what these processes show to this one, and what
    /// its own child and grandchild do. The other forms are what it looks at.
    const LOOK: &str = r#"
#include <CoreFoundation/CoreFoundation.h>
#include <IOKit/IOKitLib.h>
#include <fcntl.h>
#include <libproc.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/kern_event.h>
#include <sys/socket.h>
#include <sys/sys_domain.h>
#include <sys/sysctl.h>
#include <sys/un.h>
#include <unistd.h>

static char text[1 << 20];

static int listed(pid_t pid, int count) {
  for (int i = 0; i < count; i++)
    if (((pid_t *)text)[i] == pid) return 1;
  return 0;
}

static void look(const char *who, pid_t pid, pid_t parent) {
  size_t size = sizeof text;
  int name[] = {CTL_KERN, KERN_PROCARGS2, pid};
  if (!sysctl(name, 3, text, &size, NULL, 0)) {
    if (memmem(text, size, "jdix-test-word", 14)) printf("%s: arguments\n", who);
    if (memmem(text, size, "jdix-test-variable", 18)) printf("%s: environment\n", who);
  }
  if (proc_pidpath(pid, text, PROC_PIDPATHINFO_MAXSIZE) > 0) printf("%s: path\n", who);
  if (proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, text, sizeof(struct proc_bsdinfo)) > 0)
    printf("%s: details\n", who);
  if (listed(pid, proc_listallpids(text, sizeof text))) printf("%s: in the list\n", who);
  if (parent && listed(pid, proc_listchildpids(parent, text, sizeof text)))
    printf("%s: in the list of its parent\n", who);
}

static void sockets(const char *who, pid_t pid) {
  size_t size = sizeof text;
  if (!sysctlbyname("net.local.stream.pcblist", text, &size, NULL, 0) &&
      memmem(text, size, "jdix-test-socket", 16))
    printf("%s: in the list of sockets\n", who);
  size = sizeof text;
  if (!sysctlbyname("net.systm.kevt.pcblist", text, &size, NULL, 0) &&
      memmem(text, size, &pid, sizeof pid))
    printf("%s: in the list of event sockets\n", who);
  for (int i = 0; i < 2; i++) {
    size = sizeof text;
    if (!sysctlbyname(i ? "net.inet.udp.pcblist_n" : "net.inet.tcp.pcblist_n", text, &size, NULL, 0))
      printf("%s: %s sockets\n", who, i ? "UDP" : "TCP");
  }
}

/* Returns 0 if the list changed each time before all of it was read. */
static int devices(const char *who, pid_t pid) {
  char number[40];
  io_iterator_t all;
  io_object_t entry;
  int found = 0, whole = 0;
  snprintf(number, sizeof number, "pid %d,", pid);
  if (IORegistryCreateIterator(0, kIOServicePlane, kIORegistryIterateRecursively, &all)) return 1;
  /* The walk also ends early if a device comes or goes. */
  for (int tries = 0; tries < 200 && !found && !whole; tries++) {
    if (tries) {
      usleep(10000);
      IOIteratorReset(all);
    }
    while ((entry = IOIteratorNext(all))) {
      CFTypeRef user = IORegistryEntryCreateCFProperty(entry, CFSTR("IOUserClientCreator"), NULL, 0);
      IOObjectRelease(entry);
      if (!user) continue;
      if (CFGetTypeID(user) == CFStringGetTypeID() &&
          CFStringGetCString(user, text, sizeof text, kCFStringEncodingUTF8) && strstr(text, number))
        found = 1;
      CFRelease(user);
    }
    whole = IOIteratorIsValid(all);
  }
  IOObjectRelease(all);
  if (found) printf("%s: in the list of devices\n", who);
  return found || whole;
}

/* Runs this program again as `mode`, and returns its number. */
static pid_t start(char *self, char *mode, int out) {
  pid_t pid = fork();
  if (pid) return pid;
  dup2(out, 1);
  if (!strcmp(mode, "left")) {
    setsid();
    dup2(out, 2);
    mode = "wait";
  }
  char *arguments[] = {self, mode, "jdix-test-word", NULL};
  execv(self, arguments);
  _exit(9);
}

static int wait_here(void) {
  puts("ready");
  fflush(stdout);
  return sleep(60);
}

int main(int argc, char **argv) {
  char *mode = argc > 1 ? argv[1] : "";
  if (!strcmp(mode, "wait")) return wait_here();
  if (!strcmp(mode, "outside")) {
    struct sockaddr_un name = {.sun_family = AF_UNIX, .sun_path = "jdix-test-socket"};
    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    if (bind(fd, (struct sockaddr *)&name, sizeof name) || listen(fd, 1)) return 1;
    if (socket(PF_SYSTEM, SOCK_RAW, SYSPROTO_EVENT) < 0) return 3;
    io_connect_t device;
    io_service_t power = IOServiceGetMatchingService(0, IOServiceMatching("IOPMrootDomain"));
    if (IOServiceOpen(power, mach_task_self(), 0, &device)) return 2;
    return wait_here();
  }
  /* A process that goes on after this one has ended. */
  if (!strcmp(mode, "leave")) {
    printf("%d\n", start(argv[0], "left", open("/dev/null", O_WRONLY)));
    return 0;
  }
  /* A child that has a child, and says its number. */
  if (!strcmp(mode, "parent")) {
    printf("%d\n", start(argv[0], "wait", open("/dev/null", O_WRONLY)));
    return wait_here();
  }
  int ends[2];
  char line[100];
  pipe(ends);
  pid_t child = start(argv[0], "parent", ends[1]);
  close(ends[1]);
  FILE *said = fdopen(ends[0], "r");
  pid_t grandchild = fgets(line, sizeof line, said) ? atoi(line) : 0;
  if (!fgets(line, sizeof line, said) || grandchild <= 0) return 4;
  usleep(200000);
  look("own", getpid(), 0);
  look("child", child, getpid());
  look("grandchild", grandchild, child);
  for (int i = 1; i < argc; i++) {
    char *number = strchr(argv[i], '=');
    *number++ = 0;
    look(argv[i], atoi(number), strcmp(argv[i], "outside") ? 0 : getppid());
  }
  char *number = argv[1] + strlen(argv[1]) + 1;
  sockets("outside", atoi(number));
  int whole = devices("outside", atoi(number));
  kill(grandchild, SIGKILL);
  kill(child, SIGKILL);
  if (!whole) {
    fputs("the list of devices never stayed the same for a whole walk\n", stderr);
    return 5;
  }
  puts("done");
  return 0;
}
"#;

    /// Processes that the test below ends, whatever happens.
    #[derive(Default)]
    struct Running(Vec<u32>);

    impl Drop for Running {
        fn drop(&mut self) {
            for pid in &self.0 {
                let _ = Command::new("/bin/kill")
                    .args(["-9", &pid.to_string()])
                    .status();
            }
        }
    }

    /// Prints which call tells the name of the file with the number `argv[2]`, and which
    /// others about the directory `argv[1]` do not work.
    const NAMES: &str = r#"
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/attr.h>
#include <sys/fsgetpath.h>
#include <sys/mount.h>
#include <unistd.h>
#pragma clang diagnostic ignored "-Wdeprecated-declarations"

static char text[2 * PATH_MAX];

static void look(char *what, long result) {
  for (size_t i = 0; result >= 0 && i + 11 <= sizeof text; i++)
    if (!memcmp(text + i, "jdix-hidden", 11)) printf("%s tells the name\n", what);
  memset(text, 0, sizeof text);
}

static void works(char *what, int result) {
  if (!result) printf("%s: %s\n", what, strerror(errno));
}

int main(int argc, char **argv) {
  struct statfs volume;
  char path[PATH_MAX];
  if (statfs(argv[1], &volume)) return 1;
  unsigned long long number = strtoull(argv[2], 0, 10);
  look("fsgetpath", fsgetpath(text, sizeof text, &volume.f_fsid, number));
  for (int option = 0; option < 4; option++)
    look("fsgetpath_ext", syscall(217, text, sizeof text, &volume.f_fsid, number, option));
  struct attrlist list = {.bitmapcount = ATTR_BIT_MAP_COUNT, .commonattr = ATTR_CMN_FULLPATH};

  works("access", !access(argv[1], F_OK) && !access(argv[1], W_OK));
  works("getcwd", getcwd(path, sizeof path) != 0);
  works("realpath", realpath(argv[1], path) != 0);
  works("getattrlist", !getattrlist(argv[1], &list, text, sizeof text, 0));
  works("F_GETPATH", !fcntl(open(argv[1], O_RDONLY), F_GETPATH, path));
  works("/dev/null", !access("/dev/null", F_OK));
  for (int i = 3; i < argc; i++)
    puts(access(argv[i], F_OK) ? strerror(errno) : "exists");
  puts("done");
  return 0;
}
"#;

    /// Compiles [NAMES] into the new directory `build` of a build.
    fn names(dir: &Path, build: &Path) -> PathBuf {
        fs::create_dir_all(build.join("work")).unwrap();
        let (source, names) = (dir.join("names.c"), build.join("names"));
        fs::write(&source, NAMES).unwrap();
        let compiled = Command::new("/usr/bin/cc")
            .arg(&source)
            .arg("-o")
            .arg(&names)
            .status();
        assert!(compiled.unwrap().success());
        names
    }

    /// Neither call works in a build, and what programs do more often still does.
    #[test]
    fn builds_get_no_paths_from_file_numbers() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        let build = dir.join("build");
        let names = names(&dir, &build);
        let hidden = dir.join("jdix-hidden");
        fs::write(&hidden, "").unwrap();
        let number = fs::metadata(&hidden).unwrap().ino().to_string();
        let mut builder = Command::new(&names);
        builder.env_clear().arg(&build).arg(number);
        let run = |mut command: Command| {
            let output = command.output().unwrap();
            assert!(output.status.success(), "{output:?}");
            String::from_utf8(output.stdout).unwrap()
        };
        // Without a sandbox the program does find the name.
        let mut free = Command::new(&names);
        free.args(builder.get_args()).current_dir(&build);
        let free = run(free);
        assert!(free.starts_with("fsgetpath tells the name\nfsgetpath_ext tells"));
        assert_eq!(
            run(isolate_command(&[], &build, &builder).unwrap()),
            "done\n"
        );
        for (network, configd) in [(false, false), (false, true), (true, true)] {
            let grants = StoreGrants {
                host_shell: true,
                configd,
                network,
                shared: false,
            };
            let write = std::slice::from_ref(&build);
            let command = isolate_store_command(&[], write, &build, &dir, &build, grants, &builder);
            assert_eq!(run(command.unwrap()), "done\n", "{network} {configd}");
        }
    }

    /// In a store directory that others use too, a build finds its own inputs and
    /// outputs. It can neither list the directory nor ask for the name of another object.
    #[test]
    fn builds_find_only_their_own_objects_in_a_shared_store_directory() {
        let mut store = tempfile::Builder::new();
        let store = store.prefix("u").rand_bytes(4);
        let store = store.tempdir_in("/private/tmp").unwrap();
        let physical = store.path();
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        let build = dir.join("build");
        let names = names(&dir, &build);
        let object = |name: &str| physical.join(format!("{name}123456789abcdfghijklmnpqrsvwxyz-x"));
        let [input, other, output, foreign, missing] = ["0", "1", "2", "3", "4"].map(object);
        // Starts like an input. Only whole names count here.
        let longer = physical.join("0123456789abcdfghijklmnpqrsvwxyz-x2");
        let near = physical.join("0123456789abcdfhijklmnpqrsvwxyz0-near");
        for path in [&input, &other, &output, &foreign, &longer, &near] {
            fs::create_dir(path).unwrap();
            fs::write(path.join("file"), "").unwrap();
        }
        let through =
            |path: &Path| Path::new("/tmp").join(path.strip_prefix("/private/tmp").unwrap());
        let data =
            |path: &Path| Path::new("/System/Volumes/Data").join(path.strip_prefix("/").unwrap());
        let respell = |path: &Path, change: &dyn Fn(&str) -> String| {
            path.with_file_name(change(path.file_name().unwrap().to_str().unwrap()))
        };
        let upper = |path: &Path| respell(path, &str::to_uppercase);
        let kelvin = |path: &Path| respell(path, &|name| name.replace('k', "\u{212a}"));
        const REFUSED: &str = "Operation not permitted";
        let cases = [
            (input.join("file"), "exists"),
            (through(&other.join("file")), "exists"),
            (output.join("file"), "exists"),
            (output.join("missing"), "No such file or directory"),
            (foreign.clone(), REFUSED),
            (through(&foreign.join("file")), REFUSED),
            (missing.join("01234567"), REFUSED),
            (missing.clone(), REFUSED),
            (foreign.join("file/01234567"), REFUSED),
            // Neither in the other spelling of the volume nor in other letters.
            (data(&foreign), REFUSED),
            (data(&missing), REFUSED),
            (upper(&foreign), REFUSED),
            (upper(&missing), REFUSED),
            (kelvin(&foreign), REFUSED),
            (kelvin(&missing), REFUSED),
            // Others that start like an input, but not with 16 characters.
            (near.clone(), REFUSED),
            (
                physical.join("0123456789abcdfzhijklmnpqrsvwxy0-near"),
                REFUSED,
            ),
            // It can't be read, but it can't be there in a real store either.
            (longer.clone(), "exists"),
            // Missing, as in a directory without others.
            (
                physical.join("0123456789abcdfghijklmnpqrsvwxyz-x.hie"),
                "No such file or directory",
            ),
            (
                through(&physical.join("package.json")),
                "No such file or directory",
            ),
            (physical.join("node_modules/a"), "No such file or directory"),
        ];
        let read = [input, other];
        let write = [output, build.clone()];
        let run = |shared: bool, network: bool, builder: &Command| {
            let grants = StoreGrants {
                network,
                shared,
                ..StoreGrants::default()
            };
            let store = through(physical);
            isolate_store_command(&read, &write, &store, physical, &build, grants, builder)
                .unwrap()
                .output()
                .unwrap()
        };
        let mut asks = Command::new(&names);
        asks.env_clear()
            .args([build.as_os_str(), OsStr::new("1")])
            .args(cases.iter().map(|(path, _)| path));
        let ls = build.join("ls");
        fs::write(&ls, signed_copy("/bin/ls")).unwrap();
        fs::set_permissions(&ls, fs::Permissions::from_mode(0o755)).unwrap();
        let mut list = Command::new(&ls);
        list.env_clear().arg(physical);
        for network in [false, true] {
            let answer = run(true, network, &asks);
            assert!(answer.status.success(), "{answer:?}");
            let answer = String::from_utf8(answer.stdout).unwrap();
            let expected: String = (cases.iter().map(|(_, answer)| *answer))
                .chain(["done"])
                .map(|line| format!("{line}\n"))
                .collect();
            assert_eq!(answer, expected);
            let listed = run(true, network, &list);
            assert!(!listed.status.success() && listed.stdout.is_empty());
        }
        // The same directory made for one build.
        assert!(run(false, false, &list).status.success());

        assert!(whole_names_fit(&read, &write, physical));
        let many: Vec<_> = (0..3000)
            .map(|n| physical.join(format!("{n:032}-package-with-a-name-1.0")))
            .collect();
        assert!(!whole_names_fit(&many, &write, physical));
        // The calculation holds, as in the test of the other rules, and 750
        // inputs with names of a usual length fit.
        use crate::derivation::store::nix32;
        use sha2::{Digest, Sha256};
        let hash = |n: u64| nix32(&Sha256::digest(n.to_le_bytes()).into())[7..39].to_owned();
        let usual = |count: u64| -> Vec<_> {
            let name = |n| physical.join(format!("{}-package-name-1.0", hash(n)));
            (0..count).map(name).collect()
        };
        assert!(whole_names_fit(&usual(750), &write, physical));
        let profile = store_profile(&usual(2000), &write, Some(physical), Compare::Names);
        let Check::TooLarge(real) = profile.check().unwrap() else {
            panic!("{} fits", profile.size)
        };
        println!("{}, really {real}", profile.size);
        let most = (0..2000).take_while(|n| whole_names_fit(&usual(*n), &write, physical));
        println!("{} usual inputs fit", most.count());
        assert!(real <= profile.size + (PROFILE_LIMIT - FITS), "{real}");
    }

    /// Below `/Users` a build finds what it may read, and can't tell whether
    /// anything else exists. A file that is missing elsewhere still looks missing.
    #[test]
    fn builds_find_only_their_own_files_below_users() {
        // Below `/Users` on every Mac, and any user may write there.
        let tmp = tempfile::tempdir_in("/Users/Shared").unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        let build = dir.join("build");
        let names = names(&dir, &build);
        // Two inputs with names like in a store share a rule.
        let inputs = [
            "plain",
            "0123456789abcdfghijklmnpqrsvwxyz-object",
            "1123456789abcdfghijklmnpqrsvwxyz-other",
        ]
        .map(|name| dir.join(name));
        let hidden =
            ["hidden", "2123456789abcdfghijklmnpqrsvwxyz-hidden"].map(|name| dir.join(name));
        for path in inputs.iter().chain(&hidden) {
            fs::write(path, "").unwrap();
        }
        std::os::unix::fs::symlink(&hidden[0], build.join("link")).unwrap();
        let data = |path: &Path| {
            Path::new("/System/Volumes/Data").join(path.strip_prefix("/").unwrap_or(path))
        };
        // The answer without and with a sandbox.
        const FOUND: [&str; 2] = ["exists"; 2];
        const HIDES: [&str; 2] = ["exists", "Operation not permitted"];
        const HIDES_MISSING: [&str; 2] = ["No such file or directory", "Operation not permitted"];
        const MISSING: [&str; 2] = ["No such file or directory"; 2];
        let cases = [
            (inputs[0].clone(), FOUND),
            (inputs[1].clone(), FOUND),
            (inputs[2].clone(), FOUND),
            (build.join("names"), FOUND),
            (build.join("missing"), MISSING),
            (hidden[0].clone(), HIDES),
            (hidden[1].clone(), HIDES),
            (data(&hidden[0]), HIDES),
            (build.join("link"), HIDES),
            (dir.join("missing"), HIDES_MISSING),
            ("/Users/Shared/jdix-test-missing".into(), HIDES_MISSING),
            ("/Volumes/jdix-test-missing".into(), HIDES_MISSING),
            ("/private/etc/jdix-test-missing".into(), MISSING),
            ("/jdix-test-missing".into(), MISSING),
        ];
        let mut builder = Command::new(&names);
        builder
            .env_clear()
            .args([build.as_os_str(), OsStr::new("1")])
            .args(cases.iter().map(|(path, _)| path));
        let check = |mut command: Command, side: usize, what: &str| {
            let output = command.output().unwrap();
            assert!(output.status.success(), "{what}: {output:?}");
            let stdout = String::from_utf8(output.stdout).unwrap();
            let answers: Vec<_> = stdout.lines().collect();
            let paths: Vec<_> = cases.iter().map(|(path, _)| path).collect();
            let expected: Vec<_> = cases.iter().map(|(_, answers)| answers[side]).collect();
            assert_eq!(
                answers,
                [&expected[..], &["done"]].concat(),
                "{what}: {paths:?}"
            );
        };
        let mut free = Command::new(&names);
        free.args(builder.get_args()).current_dir(&build);
        check(free, 0, "no sandbox");
        check(
            isolate_command(&inputs, &build, &builder).unwrap(),
            1,
            "private",
        );
        for (network, configd) in [(false, false), (false, true), (true, true)] {
            let grants = StoreGrants {
                host_shell: true,
                configd,
                network,
                shared: false,
            };
            let write = std::slice::from_ref(&build);
            let command =
                isolate_store_command(&inputs, write, &build, &dir, &build, grants, &builder);
            check(command.unwrap(), 1, &format!("{network} {configd}"));
        }
    }

    /// Every way to start a build uses one of these profiles. Each start is a
    /// sandbox of its own, also with the same profile.
    #[test]
    fn builds_see_only_their_own_processes() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        let build = dir.join("build");
        fs::create_dir_all(build.join("work")).unwrap();
        let (source, look) = (dir.join("look.c"), build.join("look"));
        fs::write(&source, LOOK).unwrap();
        let compiled = Command::new("/usr/bin/cc")
            .args(["-framework", "IOKit", "-framework", "CoreFoundation"])
            .arg(&source)
            .arg("-o")
            .arg(&look)
            .status();
        assert!(compiled.unwrap().success());

        // The builder `look` with these arguments, in each profile.
        let profiles = |args: &[String]| {
            let mut builder = Command::new(&look);
            builder
                .env_clear()
                .env("NAME", "jdix-test-variable")
                .args(args);
            let store = |network, configd| {
                let grants = StoreGrants {
                    host_shell: true,
                    configd,
                    network,
                    shared: false,
                };
                let write = std::slice::from_ref(&build);
                isolate_store_command(&[], write, &build, &dir, &build, grants, &builder).unwrap()
            };
            [
                // `BuildPlan`, `RelocatedBuildGraph` and the setup of a shell.
                ("private", isolate_command(&[], &build, &builder).unwrap()),
                ("store", store(false, false)),
                ("store, configd", store(false, true)),
                ("store, network", store(true, true)),
            ]
        };
        let mut running = Running::default();
        let mut others = Vec::new();
        let mut started = Vec::new();
        let mut wait = |name: String, command: &mut Command, running: &mut Running| {
            let mut child = command.stdout(Stdio::piped()).spawn().unwrap();
            running.0.push(child.id());
            others.push(format!("{name}={}", child.id()));
            let mut ready = [0; 6];
            child
                .stdout
                .as_mut()
                .unwrap()
                .read_exact(&mut ready)
                .unwrap();
            started.push(child);
        };
        let words = |mode: &str| [mode, "jdix-test-word"].map(String::from);
        let mut outside = Command::new(&look);
        outside
            .env_clear()
            .env("NAME", "jdix-test-variable")
            .args(words("outside"))
            .current_dir(&dir);
        wait("outside".into(), &mut outside, &mut running);
        for (name, mut command) in profiles(&words("wait")) {
            wait(
                format!("at the same time, {name}"),
                &mut command,
                &mut running,
            );
        }
        for (name, mut command) in profiles(&words("leave")) {
            let output = command.output().unwrap();
            let pid = String::from_utf8(output.stdout).unwrap();
            let pid: u32 = pid.trim().parse().unwrap();
            running.0.push(pid);
            others.push(format!("earlier, {name}={pid}"));
        }
        let run = |command: &Command, change: &dyn Fn(&str) -> String| {
            let mut changed = Command::new(command.get_program());
            changed
                .env_clear()
                .current_dir(command.get_current_dir().unwrap());
            for arg in command.get_args() {
                match arg.to_str() {
                    Some(text) if text.starts_with("(version 1)") => changed.arg(change(text)),
                    _ => changed.arg(arg),
                };
            }
            let output = changed.output().unwrap();
            assert!(output.status.success(), "{output:?}");
            String::from_utf8(output.stdout).unwrap()
        };
        let results = profiles(&others).map(|(name, command)| {
            // First, so that a process that has ended fails the other run.
            let seen = run(&command, &str::to_owned);
            let open = run(&command, &|text| {
                OTHERS.iter().fold(text.to_owned(), |text, rule| {
                    assert_eq!(text.matches(rule).count(), 1, "{rule}");
                    text.replace(rule, "")
                })
            });
            (name, seen, open)
        });
        drop(running);
        for mut child in started {
            child.wait().unwrap();
        }
        let facts = ["arguments", "environment", "path", "details"];
        for (name, seen, open) in results {
            // The calls work: the rules are what refuses them.
            for other in &others {
                let (other, _) = other.split_once('=').unwrap();
                for what in facts.iter().chain(&["in the list"]) {
                    let line = format!("{other}: {what}\n");
                    assert!(open.contains(&line), "{name}: {line}{open}");
                }
                assert!(!seen.contains(&format!("{other}: ")), "{name}: {seen}");
            }
            for what in [
                "in the list of its parent",
                "in the list of sockets",
                "in the list of event sockets",
                "in the list of devices",
                "TCP sockets",
                "UDP sockets",
            ] {
                let line = format!("outside: {what}\n");
                assert!(open.contains(&line), "{name}: {line}{open}");
            }
            for who in ["child", "grandchild"] {
                for what in facts {
                    let line = format!("{who}: {what}\n");
                    assert!(seen.contains(&line), "{name}: {line}{seen}");
                }
            }
            assert!(seen.contains("own: path\n"), "{name}: {seen}");
            assert!(seen.ends_with("done\n"), "{name}: {seen}");
        }
    }

    #[test]
    fn failed_builds_report_the_builder_status() {
        let tmp = tempfile::tempdir().unwrap();
        let store: PathBuf = tmp.path().canonicalize().unwrap();
        let plan = staged(&store, "exit 7");
        let directory = plan.directory.clone();
        assert!(matches!(
            plan.execute_trusted(),
            Err(BuildError::Failed(status)) if status.code() == Some(7)
        ));
        assert!(!directory.exists());
    }
}
