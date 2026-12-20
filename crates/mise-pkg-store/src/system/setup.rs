//! The root steps that create and remove the [super::SystemStore].
//!
//! [plan] inspects the host as the current user and returns an ordered
//! [Plan] of [Step]s. Each step is one exact root command, a program and
//! literal arguments with optional standard input and no shell, plus a
//! check of whether it is already done. Nothing changes until the caller
//! runs the plan with [Plan::run]. Show the plan to the user and run it
//! only after they explicitly agree. Every step needs root and changes
//! system configuration. Running a plan again only runs what is not done,
//! so an interrupted setup or teardown can simply be repeated. [status]
//! reports whether the store is set up, absent, partly set up (as after a
//! macOS update, or before a reboot) or broken.
//!
//! On Linux the store is a directory: `/nix` owned by root, the [MARKER],
//! and `/nix/store` and its state directory [STATE] owned by the user with
//! mode 0700.
//!
//! macOS keeps `/` read-only, so `/nix` is a mount point that
//! `/etc/synthetic.conf` asks the system to create (see
//! `man synthetic.conf`). `apfs.util -t` creates it at once. Where it cannot,
//! the plan stops and asks for a reboot, after which setup continues. The
//! store lives on its own APFS volume, [VOLUME], in the boot volume's
//! container, mounted at `/nix` through an `/etc/fstab` entry with
//! `nobrowse` so the Finder does not show it. Ownership is enabled on the
//! volume, Spotlight indexing is off, and the rest is as on Linux.
//!
//! With FileVault on, the volume is encrypted, so the store stays inside
//! FileVault's protection. Setup first stores a random passphrase in the
//! System keychain as [UNLOCK_LABEL], usable without a prompt only by
//! `diskutil` and `security`, then creates the volume with it. The passphrase
//! goes to the commands through standard input and never appears in a plan,
//! a command line or a message. A LaunchDaemon of the same label unlocks the
//! volume at boot, before login, with one fixed command that names only the
//! volume's UUID. Root owns its plist and everything it runs or reads, and
//! status reports the store broken if that stops being true.
//!
//! Teardown reverses each step that it can attribute to mise-pkg and
//! leaves anything else alone. On macOS `/nix` itself disappears at the
//! next reboot, once `/etc/synthetic.conf` no longer names it.

use super::{
    MARKER, Refusal, STATE, STORE, SystemStore, check_marker, marker_text, nix_installation,
};
use mise_pkg_core::progress::{self, Task};
use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The name of the macOS APFS volume that holds the store.
pub const VOLUME: &str = "mise-pkg-nix";

const SYNTHETIC: &str = "/etc/synthetic.conf";
const FSTAB: &str = "/etc/fstab";
/// The volume is mounted by name, so the entry survives a new UUID.
pub(super) const FSTAB_LINE: &str = "LABEL=mise-pkg-nix /nix apfs rw,nobrowse";
/// Written with [FSTAB_LINE] when setup adds `nix` to synthetic.conf, so
/// teardown removes only a line that setup added.
pub(super) const FSTAB_NOTE: &str = "# mise-pkg added nix to /etc/synthetic.conf";
/// Adds `nix` to synthetic.conf unless it is there when this runs, and
/// records in fstab that setup added it only once it has. Stopped between
/// the two, the line is unattributed, and teardown leaves it.
pub(super) const ADD_NIX: &str = "\
nl() { if [ -s \"$1\" ] && [ -n \"$(/usr/bin/tail -c 1 \"$1\")\" ]; then echo >> \"$1\"; fi; }; \
/usr/bin/grep -q '^nix[[:space:]]*$' /etc/synthetic.conf 2>/dev/null && exit 0; \
nl /etc/synthetic.conf && echo nix >> /etc/synthetic.conf && \
nl /etc/fstab && echo '# mise-pkg added nix to /etc/synthetic.conf' >> /etc/fstab";
const APFS_UTIL: &str = "/System/Library/Filesystems/apfs.fs/Contents/Resources/apfs.util";
/// The launchd label of the daemon that unlocks an encrypted volume at
/// boot, and the System keychain service of its passphrase.
pub const UNLOCK_LABEL: &str = "dev.jdx.mise-pkg.nix-volume";
pub(super) const DAEMON_PLIST: &str = "/Library/LaunchDaemons/dev.jdx.mise-pkg.nix-volume.plist";
const SYSTEM_KEYCHAIN: &str = "/Library/Keychains/System.keychain";
const SECURITY: &str = "/usr/bin/security";
const SH: &str = "/bin/sh";
const PLUTIL: &str = "/usr/bin/plutil";
/// Replaced, when a step runs, by the plan's passphrase, which is never shown.
const PASSPHRASE: &str = "{passphrase}";
/// Replaced, when a step runs, by the UUID of the [VOLUME] volume.
const VOLUME_UUID: &str = "{volume-uuid}";
const DISKUTIL: &str = "/usr/sbin/diskutil";
const NEVER_INDEX: &str = "/nix/.metadata_never_index";

/// What a plan does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Setup,
    Teardown,
}

/// One command to run as root: a program and literal arguments, with no
/// shell, and optional standard input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootCommand {
    /// An absolute program path.
    pub program: String,
    pub args: Vec<String>,
    /// Bytes to write to the program's standard input.
    pub stdin: Option<String>,
}

impl RootCommand {
    pub(super) fn new(program: &str, args: &[&str]) -> Self {
        Self {
            program: program.to_owned(),
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            stdin: None,
        }
    }

    fn with_stdin(mut self, stdin: impl Into<String>) -> Self {
        self.stdin = Some(stdin.into());
        self
    }
}

/// The command line, quoted for a POSIX shell, then any standard input as
/// a Bash or zsh here-string. Every plan's standard input ends in the one
/// newline that a here-string adds.
impl fmt::Display for RootCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let quote = |word: &str| {
            if !word.is_empty()
                && word
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"/._-=:,+".contains(&b))
            {
                word.to_owned()
            } else {
                format!("'{}'", word.replace('\'', r"'\''"))
            }
        };
        write!(f, "{}", quote(&self.program))?;
        for arg in &self.args {
            write!(f, " {}", quote(arg))?;
        }
        // A here-string adds the final newline.
        if let Some(stdin) = &self.stdin {
            let text = stdin.strip_suffix('\n').unwrap_or(stdin);
            if text.contains(['\n', '\t']) {
                let escaped = text
                    .replace('\\', r"\\")
                    .replace('\'', r"\'")
                    .replace('\n', r"\n")
                    .replace('\t', r"\t");
                write!(f, " <<< $'{escaped}'")?;
            } else {
                write!(f, " <<< {}", quote(text))?;
            }
        }
        Ok(())
    }
}

/// What must hold once a step is done. Checked before the step, which is
/// skipped if it already holds, and again after it, which must then hold.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Check {
    Exists(&'static str),
    Absent(&'static str),
    /// Owned by root.
    RootOwns(&'static str),
    /// Owned by the user the store is for.
    UserOwns(&'static str),
    /// The permission bits are exactly these.
    Mode(&'static str, u32),
    Marker(u32),
    SyntheticNamesNix(bool),
    FstabLine(bool),
    VolumeExists(bool),
    VolumeAtNix,
    VolumeAtNixOrAbsent,
    VolumeOwnership,
    IndexingOff,
    /// The volume's passphrase is in the System keychain.
    KeychainItem(bool),
    /// The volume is not locked, or does not exist.
    UnlockedOrAbsent,
    /// The unlock daemon's plist holds exactly what setup writes for the
    /// volume's UUID.
    DaemonPlist,
}

impl Check {
    fn holds(&self, host: &Host) -> bool {
        let meta = |path: &str| host.at(path).symlink_metadata().ok();
        let mac = host.macos.as_ref();
        match *self {
            Check::Exists(path) => meta(path).is_some(),
            Check::Absent(path) => meta(path).is_none(),
            Check::RootOwns(path) => meta(path).is_some_and(|m| m.uid() == host.superuser),
            Check::UserOwns(path) => meta(path).is_some_and(|m| m.uid() == host.uid),
            Check::Mode(path, mode) => meta(path).is_some_and(|m| m.mode() & 0o7777 == mode),
            // Its mode is a step of its own.
            Check::Marker(uid) => {
                meta(MARKER).is_some_and(|m| m.is_file())
                    && fs::read_to_string(host.at(MARKER))
                        .is_ok_and(|text| text == marker_text(uid))
            }
            Check::SyntheticNamesNix(want) => {
                mac.and_then(|m| m.synthetic.as_deref())
                    .is_some_and(names_nix)
                    == want
            }
            // Removed means its note is gone too.
            Check::FstabLine(want) => {
                let fstab = mac.and_then(|m| m.fstab.as_deref());
                if want {
                    fstab.is_some_and(has_fstab_line)
                } else {
                    !fstab.is_some_and(|text| {
                        has_fstab_line(text) || has_fstab_note(text) || has_volume_record(text)
                    })
                }
            }
            Check::VolumeExists(want) => mac.is_some_and(|m| m.volume.is_some()) == want,
            Check::VolumeAtNix => mac
                .and_then(|m| m.volume.as_ref())
                .is_some_and(|v| v.mount_point.as_deref() == Some("/nix")),
            Check::VolumeAtNixOrAbsent => mac.is_some_and(|m| {
                m.volume
                    .as_ref()
                    .is_none_or(|v| v.mount_point.as_deref() == Some("/nix"))
            }),
            Check::VolumeOwnership => mac
                .and_then(|m| m.volume.as_ref())
                .is_some_and(|v| v.ownership),
            Check::IndexingOff => mac
                .and_then(|m| m.volume.as_ref())
                .is_some_and(|v| v.indexing_off),
            Check::KeychainItem(want) => mac.is_some_and(|m| m.keychain_item == want),
            Check::UnlockedOrAbsent => {
                mac.is_some_and(|m| m.volume.as_ref().is_none_or(|v| !v.locked))
            }
            Check::DaemonPlist => {
                let uuid = mac
                    .and_then(|m| m.volume.as_ref())
                    .map(|v| v.uuid.as_str())
                    .filter(|uuid| is_uuid(uuid));
                uuid.is_some_and(|uuid| {
                    meta(DAEMON_PLIST).is_some_and(|m| m.is_file())
                        && fs::read_to_string(host.at(DAEMON_PLIST))
                            .is_ok_and(|text| text == daemon_plist(uuid))
                })
            }
        }
    }
}

/// One idempotent root step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    /// What the step does, for the user.
    pub summary: String,
    pub command: RootCommand,
    /// Whether the step was already done when the plan was made.
    pub done: bool,
    check: Check,
    /// Why the step's result can be missing even though the command
    /// succeeded, and what to do about it.
    advice: Option<&'static str>,
    /// Running it changes what `/nix` is, so later checks made before it
    /// say nothing about the result.
    remounts: bool,
}

impl Step {
    fn new(summary: impl Into<String>, command: RootCommand, check: Check) -> Self {
        Self {
            summary: summary.into(),
            command,
            done: false,
            check,
            advice: None,
            remounts: false,
        }
    }

    fn remounting(mut self) -> Self {
        self.remounts = true;
        self
    }
}

/// Runs a root command. [Sudo] runs it through `sudo`. Tests supply a mock.
pub trait Runner {
    fn run(&mut self, command: &RootCommand) -> io::Result<()>;
}

/// Run each command as `sudo -- <program> <args...>`, which asks for a
/// password on the terminal if it needs one. Progress is paused meanwhile,
/// so nothing draws over the prompt.
#[derive(Debug, Default)]
pub struct Sudo;

impl Runner for Sudo {
    fn run(&mut self, command: &RootCommand) -> io::Result<()> {
        let _paused = progress::pause();
        let mut child = Command::new("sudo")
            .arg("--")
            .arg(&command.program)
            .args(&command.args)
            .stdin(if command.stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::inherit()
            })
            .stdout(Stdio::null())
            .spawn()?;
        // Close standard input, then always wait, so a failed write
        // leaves no child running.
        let written = match (&command.stdin, child.stdin.take()) {
            (Some(text), Some(mut stdin)) => stdin.write_all(text.as_bytes()),
            _ => Ok(()),
        };
        let status = child.wait()?;
        if !status.success() {
            return Err(io::Error::other(format!("exited with {status}")));
        }
        written
    }
}

/// A step that failed: its command failed, or it ran but its result is
/// missing. Steps before it are done and later ones did not run. Fix the
/// cause and run the plan again.
#[derive(Debug, thiserror::Error)]
#[error("step {number} ({summary}) failed: {reason}")]
pub struct StepFailed {
    /// 1-based position in the plan.
    pub number: usize,
    pub summary: String,
    pub reason: String,
}

/// Root steps, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub action: Action,
    pub steps: Vec<Step>,
    /// Anything the user should know before agreeing, such as a reboot.
    pub notes: Vec<String>,
    /// The passphrase of a volume this plan encrypts.
    secret: Option<Secret>,
}

/// A volume passphrase. It is never shown, logged or put in a command line.
#[derive(Clone, PartialEq, Eq)]
struct Secret(String);

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(hidden)")
    }
}

impl Secret {
    /// 256 random bits, as hex.
    fn generate() -> io::Result<Self> {
        use std::io::Read;
        let mut bytes = [0u8; 32];
        fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
        Ok(Self(bytes.iter().map(|b| format!("{b:02x}")).collect()))
    }
}

#[cfg(test)]
impl Step {
    pub(super) fn check_is_keychain(&self) -> bool {
        matches!(self.check, Check::KeychainItem(_))
    }
}

impl Plan {
    /// The command to run for a step: its placeholders filled in with the
    /// plan's passphrase and the volume's current UUID.
    fn resolve(&self, command: &RootCommand, host: &Host) -> Result<RootCommand, &'static str> {
        let mut command = command.clone();
        let mut text = command.args.join("\0");
        text.push('\0');
        text.push_str(command.stdin.as_deref().unwrap_or_default());
        if text.contains(VOLUME_UUID) {
            let uuid = host
                .macos
                .as_ref()
                .and_then(|mac| mac.volume.as_ref())
                .map(|volume| volume.uuid.as_str())
                .filter(|uuid| is_uuid(uuid))
                .ok_or("the volume has no valid UUID")?;
            for arg in &mut command.args {
                *arg = arg.replace(VOLUME_UUID, uuid);
            }
            if let Some(stdin) = &mut command.stdin {
                *stdin = stdin.replace(VOLUME_UUID, uuid);
            }
        }
        if let Some(stdin) = &mut command.stdin
            && stdin.contains(PASSPHRASE)
        {
            let secret = self.secret.as_ref().ok_or("the plan has no passphrase")?;
            *stdin = stdin.replace(PASSPHRASE, &secret.0);
        }
        Ok(command)
    }

    /// The steps still to run.
    pub fn pending(&self) -> impl Iterator<Item = &Step> {
        self.steps.iter().filter(|step| !step.done)
    }

    /// Whether nothing is left to do.
    pub fn is_done(&self) -> bool {
        self.pending().next().is_none()
    }

    /// Run every step that is not done, in order, with `runner`, after the
    /// user agreed to this plan. Before each step the host is inspected
    /// and planned again: a step that is already done is skipped, and the
    /// run stops if an earlier step is undone or the step's command is no
    /// longer the one the user agreed to, as when someone edited a config
    /// file since. After each step, its result must be there. Stops at the
    /// first failure.
    pub fn run(&self, runner: &mut dyn Runner) -> Result<(), StepFailed> {
        self.run_with(runner, || {
            current().map_err(|refusal| io::Error::other(refusal.to_string()))
        })
    }

    #[doc(hidden)]
    pub fn run_with(
        &self,
        runner: &mut dyn Runner,
        mut probe: impl FnMut() -> io::Result<Host>,
    ) -> Result<(), StepFailed> {
        let task = Task::counted(
            match self.action {
                Action::Setup => "setting up the system store",
                Action::Teardown => "removing the system store",
            },
            self.steps.len() as u64,
        );
        for (index, step) in self.steps.iter().enumerate() {
            task.message(step.summary.clone());
            let failed = |reason: String| StepFailed {
                number: index + 1,
                summary: step.summary.clone(),
                reason,
            };
            let host = probe().map_err(|e| failed(format!("cannot inspect the host: {e}")))?;
            // Plan again to refuse anything that changed or became visible
            // since, such as another user's marker on a volume just mounted.
            let fresh =
                plan_for(self.action, &host).map_err(|refusal| failed(refusal.to_string()))?;
            if step.check.holds(&host) {
                task.advance(1);
                continue;
            }
            let changed = |what: String| {
                failed(format!(
                    "{what} since you agreed to the plan. Nothing more was run. Run the \
                     command again to see the new plan"
                ))
            };
            // A step shown as done was never agreed to run.
            if step.done {
                return Err(changed("the step, shown as done, was undone".into()));
            }
            let Some(position) = fresh.steps.iter().position(|s| s.check == step.check) else {
                return Err(changed(
                    "the host changed and the step is no longer planned".into(),
                ));
            };
            if let Some(undone) = fresh.steps[..position].iter().find(|s| !s.done) {
                return Err(changed(format!(
                    "an earlier step ({}) is undone",
                    undone.summary
                )));
            }
            if fresh.steps[position].command != step.command {
                return Err(changed(format!(
                    "the command is now `{}`",
                    fresh.steps[position].command
                )));
            }
            let command = self
                .resolve(&step.command, &host)
                .map_err(|reason| failed(reason.into()))?;
            let ran = runner.run(&command);
            let host = probe().map_err(|e| failed(format!("cannot inspect the host: {e}")))?;
            // The check decides: some tools, such as apfs.util and mdutil,
            // can exit with an error after doing their work.
            if step.check.holds(&host) {
                if let Err(e) = &ran {
                    log::debug!(
                        "step {} ({}): `{}` failed ({e}), but its result is there",
                        index + 1,
                        step.summary,
                        step.command
                    );
                }
                task.advance(1);
                continue;
            }
            let reason = match (ran, step.advice) {
                (Err(e), Some(advice)) => format!("`{}`: {e}. {advice}", step.command),
                (Err(e), None) => format!("`{}`: {e}", step.command),
                (Ok(()), Some(advice)) => advice.to_owned(),
                (Ok(()), None) => "the command ran but its result is missing".to_owned(),
            };
            return Err(failed(reason));
        }
        task.finish();
        Ok(())
    }
}

/// The state of the system store on this host.
#[derive(Debug)]
pub enum Status {
    /// Set up for this user and usable.
    Healthy,
    /// Nothing is set up.
    Absent,
    /// Some steps are done and others are not, as after an interrupted
    /// setup or teardown, or a macOS update that reset part of it. Running
    /// setup again completes it.
    Partial {
        /// The summaries of the setup steps still to run.
        pending: Vec<String>,
        /// The `/nix` mount point appears only after a reboot.
        reboot: bool,
    },
    /// The store's encrypted volume is locked, as after a boot at which
    /// the unlock daemon did not run or failed.
    Locked,
    /// Every step is done but the store is not usable, or the unlock
    /// daemon is not safe to run as root.
    Broken(Refusal),
    /// `/nix` belongs to a Nix installation or to someone else, so mise-pkg
    /// will neither set it up nor use it.
    Refused(Refusal),
}

impl Status {
    /// Whether the store is set up and usable.
    pub fn is_healthy(&self) -> bool {
        matches!(self, Status::Healthy)
    }
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Status::Healthy => write!(f, "{STORE} is set up for this user"),
            Status::Absent => write!(f, "{STORE} is not set up"),
            Status::Partial { pending, reboot } => {
                write!(
                    f,
                    "{STORE} is partly set up. Still to do: {}",
                    pending.join("; ")
                )?;
                // It may be a setup or a teardown that stopped part way.
                if *reboot {
                    write!(f, ". Reboot, then run setup again to finish it")
                } else {
                    write!(
                        f,
                        ". Run setup to finish it, or teardown to remove the rest"
                    )
                }
            }
            Status::Locked => write!(
                f,
                "the {VOLUME} volume that holds {STORE} is locked: its unlock daemon did not \
                 unlock it at boot. Run setup again to unlock it"
            ),
            Status::Broken(refusal) => write!(f, "{STORE} is set up but unusable: {refusal}"),
            Status::Refused(refusal) => write!(f, "{refusal}"),
        }
    }
}

/// What [plan] and [status] need to know about the host.
#[derive(Debug, Clone, Default)]
#[doc(hidden)]
pub struct Host {
    pub uid: u32,
    pub gid: u32,
    /// The uid that owns `/nix`: 0, or the test user in tests.
    pub superuser: u32,
    /// `/` for the real host, a directory for tests.
    pub root: PathBuf,
    pub macos: Option<MacHost>,
}

/// What macOS reports, as the current user.
#[derive(Debug, Clone, Default)]
#[doc(hidden)]
pub struct MacHost {
    /// The APFS container of the boot volume, such as `disk3`.
    pub container: String,
    /// Whether FileVault is on, or `None` if `fdesetup` gave no answer.
    pub filevault: Option<bool>,
    pub synthetic: Option<String>,
    pub fstab: Option<String>,
    /// The [VOLUME] volume, if any.
    pub volume: Option<Volume>,
    /// The name of a volume mounted at `/nix`, if any.
    pub at_nix: Option<String>,
    /// The System keychain holds the passphrase of an encrypted [VOLUME].
    pub keychain_item: bool,
}

#[derive(Debug, Clone, Default)]
#[doc(hidden)]
pub struct Volume {
    pub device: String,
    pub uuid: String,
    pub encrypted: bool,
    pub locked: bool,
    pub mount_point: Option<String>,
    pub ownership: bool,
    /// `mdutil -s` does not report indexing enabled at the mount point.
    pub indexing_off: bool,
}

impl Host {
    /// Inspect this host as the current user.
    pub fn current() -> io::Result<Self> {
        let uid = rustix::process::geteuid().as_raw();
        let gid = rustix::process::getegid().as_raw();
        #[cfg(target_os = "macos")]
        let macos = Some(MacHost::current()?);
        #[cfg(not(target_os = "macos"))]
        let macos = None;
        Ok(Self {
            uid,
            gid,
            superuser: 0,
            root: PathBuf::from("/"),
            macos,
        })
    }

    /// A fake host rooted at `root`, for tests.
    pub fn at_root(root: &Path, uid: u32, gid: u32, macos: Option<MacHost>) -> Self {
        Self {
            uid,
            gid,
            superuser: 0,
            root: root.to_owned(),
            macos,
        }
    }

    fn at(&self, path: &str) -> PathBuf {
        self.root.join(path.trim_start_matches('/'))
    }

    fn exists(&self, path: &str) -> bool {
        self.at(path).symlink_metadata().is_ok()
    }
}

impl MacHost {
    #[cfg(target_os = "macos")]
    fn current() -> io::Result<Self> {
        let read = |path: &str| match fs::read_to_string(path) {
            Ok(text) => Ok(Some(text)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        };
        let info = |target: &str| -> io::Result<Option<String>> {
            let output = Command::new(DISKUTIL)
                .args(["info", "-plist", target])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()?;
            Ok(output
                .status
                .success()
                .then(|| String::from_utf8_lossy(&output.stdout).into_owned()))
        };
        let root = info("/")?.ok_or_else(|| io::Error::other("diskutil info / failed"))?;
        let container = plist_string(&root, "APFSContainerReference")
            .ok_or_else(|| io::Error::other("the boot volume is not on APFS"))?;
        let volume = match info(VOLUME)? {
            Some(plist) if plist_string(&plist, "VolumeName").as_deref() == Some(VOLUME) => {
                Some(Volume {
                    device: plist_string(&plist, "DeviceIdentifier")
                        .ok_or_else(|| io::Error::other("volume without a device"))?,
                    uuid: plist_string(&plist, "VolumeUUID").unwrap_or_default(),
                    // Not "Encryption", which Apple silicon reports for
                    // every volume, protected by a passphrase or not.
                    encrypted: plist_bool(&plist, "FileVault") == Some(true),
                    locked: plist_bool(&plist, "Locked") == Some(true),
                    mount_point: plist_string(&plist, "MountPoint").filter(|m| !m.is_empty()),
                    ownership: plist_bool(&plist, "GlobalPermissionsEnabled") == Some(true),
                    indexing_off: plist_string(&plist, "MountPoint")
                        .filter(|m| !m.is_empty())
                        .is_some_and(|m| indexing_off(&m)),
                })
            }
            _ => None,
        };
        // Only a volume mounted exactly at /nix counts, not the boot volume
        // that holds an empty /nix directory.
        let at_nix = match info("/nix")? {
            Some(plist) if plist_string(&plist, "MountPoint").as_deref() == Some("/nix") => {
                plist_string(&plist, "VolumeName")
            }
            _ => None,
        };
        // Only a definite answer counts: an unknown state is not "off".
        let filevault = Command::new("/usr/bin/fdesetup")
            .arg("isactive")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()
            // `man fdesetup`: true with status 0, false with status 1.
            .and_then(
                |output| match (output.stdout.trim_ascii(), output.status.code()) {
                    (b"true", Some(0)) => Some(true),
                    (b"false", Some(1)) => Some(false),
                    _ => None,
                },
            );
        // Listing an item's attributes needs no access to its secret.
        let keychain_item = Command::new(SECURITY)
            .args([
                "find-generic-password",
                "-a",
                VOLUME,
                "-s",
                UNLOCK_LABEL,
                SYSTEM_KEYCHAIN,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        Ok(Self {
            keychain_item,
            container,
            filevault,
            synthetic: read(SYNTHETIC)?,
            fstab: read(FSTAB)?,
            volume,
            at_nix,
        })
    }
}

/// Whether Spotlight indexing is off for a mount point: `mdutil -s` does
/// not report it enabled. With Spotlight off for the whole machine, it
/// reports an unknown state, even after `mdutil -i off`.
#[cfg(target_os = "macos")]
fn indexing_off(mount_point: &str) -> bool {
    Command::new("/usr/bin/mdutil")
        .args(["-s", mount_point])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .is_ok_and(|output| {
            output.status.success()
                && !String::from_utf8_lossy(&output.stdout).contains("Indexing enabled")
        })
}

/// The string value right after `<key>key</key>` in a plist.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(super) fn plist_string(plist: &str, key: &str) -> Option<String> {
    let rest = &plist[plist.find(&format!("<key>{key}</key>"))? + key.len() + 11..];
    let rest = rest.trim_start().strip_prefix("<string>")?;
    Some(rest[..rest.find("</string>")?].to_owned())
}

/// The boolean value right after `<key>key</key>` in a plist.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(super) fn plist_bool(plist: &str, key: &str) -> Option<bool> {
    let rest = &plist[plist.find(&format!("<key>{key}</key>"))? + key.len() + 11..];
    let rest = rest.trim_start();
    if rest.starts_with("<true/>") {
        Some(true)
    } else if rest.starts_with("<false/>") {
        Some(false)
    } else {
        None
    }
}

/// Plan `action` on this host for the current user. Refuses any sign of a
/// Nix installation and anything at `/nix` that mise-pkg did not create.
pub fn plan(action: Action) -> Result<Plan, Refusal> {
    plan_for(action, &current()?)
}

/// The state of the system store on this host.
pub fn status() -> Status {
    match current() {
        Ok(host) => status_for(&host),
        Err(refusal) => Status::Refused(refusal),
    }
}

fn current() -> Result<Host, Refusal> {
    let host = Host::current().map_err(|source| Refusal::Io {
        path: "/".into(),
        source,
    })?;
    regular_user(&host)?;
    Ok(host)
}

/// The store is for a regular user. Root would own it and every object.
#[doc(hidden)]
pub fn regular_user(host: &Host) -> Result<(), Refusal> {
    if host.uid == 0 {
        return Err(Refusal::Unsafe {
            path: STORE.into(),
            reason: "set it up for a regular user, not root".into(),
        });
    }
    Ok(())
}

#[doc(hidden)]
pub fn plan_for(action: Action, host: &Host) -> Result<Plan, Refusal> {
    if let Some(evidence) = nix_installation(&host.root)? {
        return Err(Refusal::NixInstallation { evidence });
    }
    let mut plan = match action {
        Action::Setup => setup(host)?,
        Action::Teardown => teardown(host)?,
    };
    for step in &mut plan.steps {
        step.done = step.check.holds(host);
    }
    // A step that mounts something at /nix replaces what later checks saw,
    // such as the empty mount point under the volume, so everything after
    // a pending one is pending too. Running the plan checks each step again.
    if let Some(first) = plan.steps.iter().position(|s| s.remounts && !s.done) {
        for step in &mut plan.steps[first + 1..] {
            step.done = false;
        }
    }
    Ok(plan)
}

#[doc(hidden)]
/// Whether nothing of setup's is left on macOS but maybe an empty /nix.
fn only_mount_point(host: &Host) -> bool {
    let Some(mac) = &host.macos else {
        return false;
    };
    let empty = |path: &str| match fs::read_dir(host.at(path)) {
        Ok(mut entries) => entries.next().is_none(),
        Err(e) => e.kind() == io::ErrorKind::NotFound,
    };
    mac.volume.is_none()
        && mac.at_nix.is_none()
        && !mac
            .synthetic
            .as_deref()
            .is_some_and(|text| names_nix(text) || links_nix(text))
        && !mac.fstab.as_deref().is_some_and(|text| {
            has_fstab_line(text)
                || has_fstab_note(text)
                || has_volume_record(text)
                || other_nix_mount(text)
        })
        && empty("/nix")
}

pub fn status_for(host: &Host) -> Status {
    let plan = match plan_for(Action::Setup, host) {
        Ok(plan) => plan,
        // A setup refusal, such as for FileVault, says nothing about a host
        // where teardown left only the empty /nix mount point. A Nix
        // installation, whose evidence may lie outside /nix, is still
        // refused.
        Err(refusal)
            if !matches!(refusal, Refusal::NixInstallation { .. }) && only_mount_point(host) =>
        {
            return Status::Absent;
        }
        Err(refusal) => return Status::Refused(refusal),
    };
    // A daemon that runs as root must run only what root controls.
    if host.exists(DAEMON_PLIST)
        && let Err(refusal) = trusted_daemon(host)
    {
        return Status::Broken(refusal);
    }
    let volume = host.macos.as_ref().and_then(|mac| mac.volume.as_ref());
    if volume.is_some_and(|volume| volume.locked) {
        return Status::Locked;
    }
    let done = plan.steps.iter().filter(|step| step.done).count();
    if done == plan.steps.len() {
        return match SystemStore::open_for(&host.root, host.uid) {
            Ok(_) => Status::Healthy,
            Err(refusal) => Status::Broken(refusal),
        };
    }
    // On macOS an empty /nix mount point outlives a teardown until the next
    // reboot. On its own it is nothing set up.
    let leftover = |step: &Step| host.macos.is_some() && step.check == Check::Exists("/nix");
    if plan.steps.iter().all(|step| !step.done || leftover(step)) {
        return Status::Absent;
    }
    let reboot = host
        .macos
        .as_ref()
        .is_some_and(|mac| mac.synthetic.as_deref().is_some_and(names_nix) && !host.exists("/nix"));
    Status::Partial {
        pending: plan.pending().map(|step| step.summary.clone()).collect(),
        reboot,
    }
}

fn setup(host: &Host) -> Result<Plan, Refusal> {
    real_nix(host)?;
    // Root runs tee, chown and chmod on these, which would follow a link.
    for (path, dir) in [
        (STORE, true),
        (STATE, true),
        (MARKER, false),
        (NEVER_INDEX, false),
        (DAEMON_PLIST, false),
    ] {
        if let Ok(meta) = host.at(path).symlink_metadata()
            && (meta.file_type().is_symlink() || meta.is_dir() != dir)
        {
            return Err(Refusal::Unsafe {
                path: path.into(),
                reason: format!(
                    "expected a {}, not a link",
                    if dir { "directory" } else { "file" }
                ),
            });
        }
    }
    // Never adopt someone else's marker or store.
    let marked = own_marker(host)?;
    if !marked {
        match fs::read_dir(host.at(STORE)) {
            Ok(mut entries) => {
                if entries.next().is_some() {
                    return Err(Refusal::NotOurs {
                        path: STORE.into(),
                        reason: "it already holds objects".into(),
                    });
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            // An unreadable store may well be someone else's.
            Err(e) => {
                return Err(Refusal::NotOurs {
                    path: STORE.into(),
                    reason: format!("it exists and cannot be inspected: {e}"),
                });
            }
        }
    }
    let mut plan = Plan {
        action: Action::Setup,
        steps: Vec::new(),
        notes: Vec::new(),
        secret: None,
    };
    match &host.macos {
        Some(mac) => mac_setup(&mut plan, mac, marked)?,
        None => {
            if host.exists("/nix") && !host.exists(MARKER) {
                let unexpected = fs::read_dir(host.at("/nix")).map_or(true, |entries| {
                    entries.filter_map(Result::ok).any(|entry| {
                        let name = entry.file_name();
                        name != "store" && Path::new(STATE).file_name() != Some(&name)
                    })
                });
                if unexpected {
                    return Err(Refusal::NotOurs {
                        path: "/nix".into(),
                        reason: "it already exists and holds other files".into(),
                    });
                }
            }
            plan.steps.extend([
                Step::new(
                    "create /nix",
                    RootCommand::new("/bin/mkdir", &["-p", "/nix"]),
                    Check::Exists("/nix"),
                ),
                Step::new(
                    "give /nix to root",
                    RootCommand::new("/bin/chown", &["0:0", "/nix"]),
                    Check::RootOwns("/nix"),
                ),
                Step::new(
                    "make /nix read-only for other users",
                    RootCommand::new("/bin/chmod", &["0755", "/nix"]),
                    Check::Mode("/nix", 0o755),
                ),
            ]);
        }
    }
    let chown = if host.macos.is_some() {
        "/usr/sbin/chown"
    } else {
        "/bin/chown"
    };
    let owner = format!("{}:{}", host.uid, host.gid);
    plan.steps.extend([
        Step::new(
            format!(
                "record that mise-pkg set up /nix/store for uid {}",
                host.uid
            ),
            RootCommand::new("/usr/bin/tee", &[MARKER]).with_stdin(marker_text(host.uid)),
            Check::Marker(host.uid),
        ),
        Step::new(
            "let everyone read the marker",
            RootCommand::new("/bin/chmod", &["0644", MARKER]),
            Check::Mode(MARKER, 0o644),
        ),
        Step::new(
            "create /nix/store",
            RootCommand::new("/bin/mkdir", &["-p", STORE]),
            Check::Exists(STORE),
        ),
        Step::new(
            format!("give /nix/store to uid {}", host.uid),
            RootCommand::new(chown, &[&owner, STORE]),
            Check::UserOwns(STORE),
        ),
        Step::new(
            "make /nix/store private to its owner",
            RootCommand::new("/bin/chmod", &["0700", STORE]),
            Check::Mode(STORE, 0o700),
        ),
        Step::new(
            format!("create {STATE} for the store's fingerprints"),
            RootCommand::new("/bin/mkdir", &["-p", STATE]),
            Check::Exists(STATE),
        ),
        Step::new(
            format!("give {STATE} to uid {}", host.uid),
            RootCommand::new(chown, &[&owner, STATE]),
            Check::UserOwns(STATE),
        ),
        Step::new(
            format!("make {STATE} private to its owner"),
            RootCommand::new("/bin/chmod", &["0700", STATE]),
            Check::Mode(STATE, 0o700),
        ),
    ]);
    Ok(plan)
}

fn mac_setup(plan: &mut Plan, mac: &MacHost, marked: bool) -> Result<(), Refusal> {
    // The command that creates the volume records its UUID in fstab, and
    // setup writes the marker once it is mounted. A volume with neither is
    // not one setup made, and adopting it would let teardown delete it later.
    if mac.volume.is_some() && !marked && !recorded_volume(mac) {
        return Err(Refusal::NotOurs {
            path: "/nix".into(),
            reason: format!(
                "a volume named {VOLUME} exists, but neither the UUID setup records in \
                 /etc/fstab nor its marker says setup created it. If setup created it \
                 for you, mount it with `sudo diskutil mount -mountPoint /nix {VOLUME}` \
                 so that its marker shows, and run setup again. If it is not in use, \
                 delete it with `diskutil apfs deleteVolume {VOLUME}`"
            ),
        });
    }
    // With FileVault on, a new volume is encrypted, so the store stays
    // inside FileVault's protection. A volume that exists keeps what it is.
    let encrypt = match (&mac.volume, mac.filevault) {
        (Some(volume), _) => volume.encrypted,
        (None, Some(on)) => on,
        (None, None) => {
            return Err(Refusal::Unsafe {
                path: "/nix".into(),
                reason: "cannot tell whether FileVault is on (`fdesetup isactive` gave no \
                         answer), so mise-pkg cannot choose between an encrypted and a \
                         plain store volume"
                    .into(),
            });
        }
    };
    if encrypt && mac.volume.is_some() && !mac.keychain_item {
        return Err(Refusal::Unsafe {
            path: "/nix".into(),
            reason: format!(
                "the {VOLUME} volume is encrypted, but its passphrase is not in the System \
                 keychain as {UNLOCK_LABEL}, so it cannot be unlocked at boot. Delete it \
                 with `diskutil apfs deleteVolume {VOLUME}` and run setup again"
            ),
        });
    }
    if !is_container(&mac.container) {
        return Err(Refusal::Unsafe {
            path: "/".into(),
            reason: format!("unexpected APFS container {:?}", mac.container),
        });
    }
    if let Some(name) = mac.at_nix.as_deref().filter(|name| *name != VOLUME) {
        return Err(Refusal::NotOurs {
            path: "/nix".into(),
            reason: format!("the volume {name} is mounted there"),
        });
    }
    if mac.fstab.as_deref().is_some_and(other_nix_mount) {
        return Err(Refusal::NotOurs {
            path: FSTAB.into(),
            reason: "another entry mounts a volume at /nix".into(),
        });
    }
    if mac.synthetic.as_deref().is_some_and(links_nix) {
        return Err(Refusal::NotOurs {
            path: SYNTHETIC.into(),
            reason: "it makes /nix a link to somewhere else".into(),
        });
    }
    let fstab = match mac.fstab.as_deref() {
        Some(text) if !text.is_empty() && !text.ends_with('\n') => format!("\n{FSTAB_LINE}\n"),
        _ => format!("{FSTAB_LINE}\n"),
    };
    let create = Step::new(
        if encrypt {
            format!(
                "add the encrypted APFS volume {VOLUME} to {} with the passphrase from the \
                 System keychain, mount it at /nix and record its UUID in {FSTAB}",
                mac.container
            )
        } else {
            format!(
                "add the APFS volume {VOLUME} to {}, mount it at /nix and record its UUID \
                 in {FSTAB}",
                mac.container
            )
        },
        RootCommand::new(SH, &["-c", &add_volume(&mac.container, encrypt)]),
        Check::VolumeExists(true),
    )
    .remounting();
    let mut stitch = Step::new(
        "create the /nix mount point now instead of at the next boot",
        RootCommand::new(APFS_UTIL, &["-t"]),
        Check::Exists("/nix"),
    );
    stitch.advice = Some(
        "macOS did not create /nix without a reboot. Reboot, then run setup again \
         to finish",
    );
    stitch.remounts = true;
    plan.steps.extend([
        // First, so that it attributes every later change to mise-pkg.
        Step::new(
            "mount the volume at /nix at boot, hidden from the Finder",
            RootCommand::new("/usr/bin/tee", &["-a", FSTAB]).with_stdin(fstab),
            Check::FstabLine(true),
        ),
        Step::new(
            "ask macOS for an empty /nix mount point",
            RootCommand::new("/bin/sh", &["-c", ADD_NIX]),
            Check::SyntheticNamesNix(true),
        ),
        stitch,
    ]);
    if encrypt {
        // Only a passphrase that is not stored yet is ever generated.
        if !mac.keychain_item {
            plan.secret = Some(Secret::generate().map_err(|source| Refusal::Io {
                path: "/dev/urandom".into(),
                source,
            })?);
        }
        // Before the volume, so that no interruption loses its passphrase.
        plan.steps.push(Step::new(
            format!(
                "store a new random passphrase in the System keychain as {UNLOCK_LABEL}, \
                 readable only by diskutil and security (it is shown nowhere)"
            ),
            RootCommand::new(SECURITY, &["-i"]).with_stdin(format!(
                "add-generic-password -a {VOLUME} -s {UNLOCK_LABEL} -l {UNLOCK_LABEL} \
                 -w {PASSPHRASE} -T {DISKUTIL} -T {SECURITY} {SYSTEM_KEYCHAIN}\n"
            )),
            Check::KeychainItem(true),
        ));
    }
    plan.steps.push(create);
    if encrypt {
        plan.steps.push(
            Step::new(
                format!("unlock {VOLUME} with its passphrase from the System keychain"),
                RootCommand::new(SH, &["-c", &unlock_command(VOLUME_UUID)]),
                Check::UnlockedOrAbsent,
            )
            .remounting(),
        );
    }
    plan.steps.extend([
        Step::new(
            format!("mount {VOLUME} at /nix"),
            RootCommand::new(DISKUTIL, &["mount", "-mountPoint", "/nix", VOLUME]),
            Check::VolumeAtNix,
        )
        .remounting(),
        Step::new(
            "honor file ownership on the volume",
            RootCommand::new(DISKUTIL, &["enableOwnership", "/nix"]),
            Check::VolumeOwnership,
        ),
        Step::new(
            "turn off Spotlight indexing of the volume",
            RootCommand::new("/usr/bin/mdutil", &["-i", "off", "-d", "/nix"]),
            Check::IndexingOff,
        ),
        Step::new(
            "keep Spotlight from indexing the volume again",
            RootCommand::new("/usr/bin/touch", &[NEVER_INDEX]),
            Check::Exists(NEVER_INDEX),
        ),
        Step::new(
            "give /nix to root",
            RootCommand::new("/usr/sbin/chown", &["0:0", "/nix"]),
            Check::RootOwns("/nix"),
        ),
        Step::new(
            "make /nix read-only for other users",
            RootCommand::new("/bin/chmod", &["0755", "/nix"]),
            Check::Mode("/nix", 0o755),
        ),
    ]);
    if encrypt {
        plan.steps.extend([
            Step::new(
                format!(
                    "install the LaunchDaemon {UNLOCK_LABEL}, which unlocks {VOLUME} at boot, \
                     before login"
                ),
                RootCommand::new("/usr/bin/tee", &[DAEMON_PLIST])
                    .with_stdin(daemon_plist(VOLUME_UUID)),
                Check::DaemonPlist,
            ),
            Step::new(
                "give the LaunchDaemon to root",
                RootCommand::new("/usr/sbin/chown", &["0:0", DAEMON_PLIST]),
                Check::RootOwns(DAEMON_PLIST),
            ),
            Step::new(
                "make the LaunchDaemon read-only for other users",
                RootCommand::new("/bin/chmod", &["0644", DAEMON_PLIST]),
                Check::Mode(DAEMON_PLIST, 0o644),
            ),
        ]);
        plan.notes.push(format!(
            "FileVault is on, so the volume is encrypted. Its passphrase is in the System \
             keychain ({SYSTEM_KEYCHAIN}) as {UNLOCK_LABEL}, where root, and so any \
             administrator of this Mac through sudo, can read it and unlock the store. At \
             rest the store is as protected as the System keychain, which FileVault \
             encrypts. It is not protected from administrators of this Mac."
        ));
    }
    if !mac.synthetic.as_deref().is_some_and(names_nix) {
        plan.notes.push(
            "If macOS cannot create /nix right away, setup stops and asks for a reboot. \
             Run it again afterwards to finish."
                .into(),
        );
    }
    plan.notes.push(format!(
        "The {VOLUME} volume may show in the Finder until the next reboot."
    ));
    Ok(())
}

fn teardown(host: &Host) -> Result<Plan, Refusal> {
    real_nix(host)?;
    // Teardown deletes only what setup's evidence attributes to mise-pkg:
    // this user's marker, or on macOS the fstab entry, which setup writes
    // before anything else and teardown removes last.
    let marked = own_marker(host)?;
    let mut plan = Plan {
        action: Action::Teardown,
        steps: Vec::new(),
        notes: Vec::new(),
        secret: None,
    };
    match &host.macos {
        Some(mac) => {
            if let Some(name) = mac.at_nix.as_deref().filter(|name| *name != VOLUME) {
                return Err(Refusal::NotOurs {
                    path: "/nix".into(),
                    reason: format!("the volume {name} is mounted there"),
                });
            }
            let attributable = marked || recorded_volume(mac);
            if mac.volume.is_some() && !attributable {
                return Err(Refusal::NotOurs {
                    path: "/nix".into(),
                    reason: format!(
                        "the volume {VOLUME} has neither the UUID setup records in \
                         /etc/fstab nor its marker. If setup created it for you, mount it with \
                         `sudo diskutil mount -mountPoint /nix {VOLUME}` so that its marker \
                         shows, and run teardown again"
                    ),
                });
            }
            let encrypted = mac.volume.as_ref().is_some_and(|v| v.encrypted);
            if encrypted && mac.keychain_item {
                plan.steps.push(Step::new(
                    format!("unlock {VOLUME} with its passphrase from the System keychain"),
                    RootCommand::new(SH, &["-c", &unlock_command(VOLUME_UUID)]),
                    Check::UnlockedOrAbsent,
                ));
            }
            // Its marker, which says whose store it holds, shows only while
            // it is mounted. Running the plan checks it again once it is.
            plan.steps.push(Step::new(
                format!("mount {VOLUME} at /nix to check whose store it holds"),
                RootCommand::new(DISKUTIL, &["mount", "-mountPoint", "/nix", VOLUME]),
                Check::VolumeAtNixOrAbsent,
            ));
            // Before the volume goes, so that nothing tries to unlock it.
            if host.exists(DAEMON_PLIST) {
                plan.steps.push(Step::new(
                    format!("remove the LaunchDaemon {UNLOCK_LABEL}"),
                    RootCommand::new("/bin/rm", &["-f", DAEMON_PLIST]),
                    Check::Absent(DAEMON_PLIST),
                ));
            }
            plan.steps.push(Step::new(
                format!("delete the APFS volume {VOLUME} and every object in it"),
                RootCommand::new(DISKUTIL, &["apfs", "deleteVolume", VOLUME]),
                Check::VolumeExists(false),
            ));
            // After the volume, which it alone can unlock.
            if mac.keychain_item {
                plan.steps.push(Step::new(
                    format!("remove the passphrase {UNLOCK_LABEL} from the System keychain"),
                    RootCommand::new(
                        SECURITY,
                        &[
                            "delete-generic-password",
                            "-a",
                            VOLUME,
                            "-s",
                            UNLOCK_LABEL,
                            SYSTEM_KEYCHAIN,
                        ],
                    ),
                    Check::KeychainItem(false),
                ));
            }
            let added_nix = mac.fstab.as_deref().is_some_and(has_fstab_note);
            if mac.synthetic.as_deref().is_some_and(names_nix) {
                if added_nix {
                    plan.steps.push(Step::new(
                        format!("remove nix from {SYNTHETIC}"),
                        RootCommand::new(
                            "/usr/bin/sed",
                            &["-i", "", "-e", "/^nix[[:space:]]*$/d", SYNTHETIC],
                        ),
                        Check::SyntheticNamesNix(false),
                    ));
                    plan.notes
                        .push("The empty /nix mount point disappears at the next reboot.".into());
                } else {
                    plan.notes.push(format!(
                        "Nothing records that setup added the nix line in {SYNTHETIC} (it \
                         was there before, or an older mise-pkg added it), so it stays. \
                         Remove it yourself if nothing else needs /nix."
                    ));
                }
            }
            plan.steps.push(Step::new(
                format!("remove the {VOLUME} entry from {FSTAB}"),
                RootCommand::new(
                    "/usr/bin/sed",
                    &[
                        "-i",
                        "",
                        "-e",
                        r"/^LABEL=mise-pkg-nix \/nix apfs rw,nobrowse$/d",
                        "-e",
                        r"/^# mise-pkg added nix to \/etc\/synthetic\.conf$/d",
                        "-e",
                        r"/^# mise-pkg volume [0-9A-Fa-f-]*$/d",
                        FSTAB,
                    ],
                ),
                Check::FstabLine(false),
            ));
        }
        None => {
            if !marked {
                if host.exists(STORE) {
                    return Err(Refusal::NotOurs {
                        path: STORE.into(),
                        reason: "no marker shows that mise-pkg set it up".into(),
                    });
                }
                // Nothing here is attributable to mise-pkg. An empty /nix,
                // as setup leaves before it writes the marker or teardown
                // after it removes it, may still be someone's mount point.
                if fs::read_dir(host.at("/nix")).is_ok_and(|mut entries| entries.next().is_none()) {
                    plan.notes.push(
                        "An empty /nix remains, and nothing records that setup created it \
                         (setup or teardown may have stopped part way), so it stays. If nothing \
                         needs it, remove it with `sudo rmdir /nix`."
                            .into(),
                    );
                }
                return Ok(plan);
            }
            plan.steps.extend([
                Step::new(
                    "delete /nix/store and every object in it",
                    RootCommand::new("/bin/rm", &["-rf", "--one-file-system", STORE]),
                    Check::Absent(STORE),
                ),
                Step::new(
                    format!("delete {STATE}, the store's fingerprints"),
                    RootCommand::new("/bin/rm", &["-rf", "--one-file-system", STATE]),
                    Check::Absent(STATE),
                ),
            ]);
            // One command, so that no retry finds /nix without the marker
            // that attributes it. `rm -d` leaves a /nix holding anything else.
            let mut last = Step::new(
                "remove the marker, then /nix if nothing else is in it",
                RootCommand::new("/bin/rm", &["-f", "-d", MARKER, "/nix"]),
                Check::Absent("/nix"),
            );
            last.advice = Some("/nix holds files mise-pkg did not create, so it stays");
            plan.steps.push(last);
        }
    }
    Ok(plan)
}

/// Whether the marker exists and says setup ran for this user. A marker
/// whose only fault is its mode, as when setup stopped before the step that
/// fixes it, still counts. Any other marker is refused.
fn own_marker(host: &Host) -> Result<bool, Refusal> {
    if !host.exists(MARKER) {
        return Ok(false);
    }
    match check_marker(&host.at(MARKER), host.uid) {
        Ok(()) => Ok(true),
        Err(Refusal::Unsafe { .. })
            if host.at(MARKER).symlink_metadata().is_ok_and(|meta| {
                meta.is_file() && (meta.uid() == host.superuser || meta.uid() == host.uid)
            }) && fs::read_to_string(host.at(MARKER))
                .is_ok_and(|text| text == marker_text(host.uid)) =>
        {
            Ok(true)
        }
        Err(refusal) => Err(refusal),
    }
}

/// Root reads the passphrase from the System keychain and pipes it to
/// `tail`, so that it is never in a command line.
fn with_passphrase(tail: &str) -> String {
    format!(
        "{SECURITY} find-generic-password -a {VOLUME} -s {UNLOCK_LABEL} -w {SYSTEM_KEYCHAIN} \
         | {tail}"
    )
}

/// The fixed command that unlocks the volume `uuid` if it is locked.
/// `unlockVolume` mounts it at its fstab mount point, `/nix`, by itself. The
/// passphrase is read only when needed. It succeeds only when `diskutil`
/// reports the volume unlocked or unlocks it, and retries for up to a minute while the
/// volume cannot be inspected or unlocked yet, as early in a boot. The
/// daemon runs it once per boot, so a failure leaves the volume locked,
/// which status reports.
pub(super) fn unlock_command(uuid: &str) -> String {
    let unlock = with_passphrase(&format!(
        "{DISKUTIL} apfs unlockVolume {uuid} -stdinpassphrase"
    ));
    format!(
        "i=0; while [ $i -lt 30 ]; do \
         l=$({DISKUTIL} info -plist {uuid} | {PLUTIL} -extract Locked raw -) && \
         {{ [ \"$l\" = false ] && exit 0; [ \"$l\" = true ] && {unlock} && exit 0; }}; \
         i=$((i + 1)); sleep 2; done; exit 1"
    )
}

/// The unlock daemon's plist for the volume `uuid`: one fixed command, run
/// once at boot, before login, with nothing it reads or runs writable by
/// anyone but root.
pub(super) fn daemon_plist(uuid: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{UNLOCK_LABEL}</string>
	<key>ProgramArguments</key>
	<array>
		<string>{SH}</string>
		<string>-c</string>
		<string>{}</string>
	</array>
	<key>RunAtLoad</key>
	<true/>
</dict>
</plist>
"#,
        xml_escape(&unlock_command(uuid))
    )
}

/// The command as XML text: plist strings take `&`, `<` and `>` escaped.
fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// What the unlock daemon runs or reads. Root alone must be able to change
/// any of them, or the daemon would run what someone else wrote.
const DAEMON_INPUTS: [&str; 6] = [
    DAEMON_PLIST,
    SH,
    SECURITY,
    DISKUTIL,
    PLUTIL,
    SYSTEM_KEYCHAIN,
];

/// Refuse the unlock daemon if anyone but root could change what it runs.
fn trusted_daemon(host: &Host) -> Result<(), Refusal> {
    for path in DAEMON_INPUTS {
        // The plist lives under the host's root; the programs are the
        // system's own, which tests do not fake.
        let at = if path == DAEMON_PLIST {
            host.at(path)
        } else {
            PathBuf::from(path)
        };
        // A link in place of the plist is refused below. The programs are
        // checked where their links lead.
        let meta = if path == DAEMON_PLIST {
            at.symlink_metadata()
        } else {
            at.metadata()
        };
        let meta = match meta {
            Ok(meta) => meta,
            Err(_) if path != DAEMON_PLIST && !cfg!(target_os = "macos") => continue,
            Err(e) => {
                return Err(Refusal::Unsafe {
                    path: path.into(),
                    reason: format!("the unlock daemon needs it: {e}"),
                });
            }
        };
        let owner = if path == DAEMON_PLIST {
            host.superuser
        } else {
            0
        };
        // Only what someone but root could write is unsafe. A plist setup
        // has not made readable yet is an unfinished step, not a broken one.
        let mode_ok = meta.mode() & 0o022 == 0;
        if meta.file_type().is_symlink() && path == DAEMON_PLIST || meta.uid() != owner || !mode_ok
        {
            return Err(Refusal::Unsafe {
                path: path.into(),
                reason: format!(
                    "the unlock daemon runs as root and uses it, but it is owned by uid {} \
                     with mode {:o}",
                    meta.uid(),
                    meta.mode() & 0o7777
                ),
            });
        }
    }
    Ok(())
}

/// Whether synthetic.conf creates `/nix` as an empty directory.
fn names_nix(text: &str) -> bool {
    text.lines().any(|line| line.trim_end() == "nix")
}

/// Whether synthetic.conf makes `/nix` a link to somewhere else.
fn links_nix(text: &str) -> bool {
    text.lines()
        .any(|line| line.split('\t').next() == Some("nix") && line.trim_end() != "nix")
}

/// Refuse a `/nix` that is a link or a file: every step works through it.
fn real_nix(host: &Host) -> Result<(), Refusal> {
    match host.at("/nix").symlink_metadata() {
        Ok(meta) if !meta.is_dir() => Err(Refusal::Unsafe {
            path: "/nix".into(),
            reason: "expected a directory, not a link or file".into(),
        }),
        _ => Ok(()),
    }
}

fn has_fstab_line(text: &str) -> bool {
    text.lines().any(|line| line == FSTAB_LINE)
}

fn has_fstab_note(text: &str) -> bool {
    text.lines().any(|line| line == FSTAB_NOTE)
}

/// Starts the fstab comment that records the UUID of the volume setup made.
pub(super) const VOLUME_RECORD: &str = "# mise-pkg volume ";

fn has_volume_record(text: &str) -> bool {
    text.lines().any(|line| line.starts_with(VOLUME_RECORD))
}

/// Whether fstab records the UUID of the [VOLUME] volume as one setup made.
fn recorded_volume(mac: &MacHost) -> bool {
    let (Some(volume), Some(fstab)) = (&mac.volume, &mac.fstab) else {
        return false;
    };
    is_uuid(&volume.uuid)
        && fstab
            .lines()
            .any(|line| line.strip_prefix(VOLUME_RECORD) == Some(volume.uuid.as_str()))
}

/// Whether `text` is a volume UUID such as `0A1B2C3D-…`.
fn is_uuid(text: &str) -> bool {
    let groups: Vec<&str> = text.split('-').collect();
    groups.iter().map(|g| g.len()).eq([8, 4, 4, 4, 12])
        && groups
            .iter()
            .all(|g| g.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Whether `text` names an APFS container such as `disk3`.
fn is_container(text: &str) -> bool {
    text.strip_prefix("disk")
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Creates the volume and, in the same command, records its UUID in fstab.
/// Only a volume this command made carries that record, so a same-named
/// volume that appears otherwise is never adopted. Stopped between the two,
/// the volume is unattributed, and setup asks for it to be deleted.
/// An encrypted volume takes its passphrase from the System keychain.
pub(super) fn add_volume(container: &str, encrypted: bool) -> String {
    let add = format!("{DISKUTIL} apfs addVolume {container} 'Case-sensitive APFS' {VOLUME}");
    let add = if encrypted {
        with_passphrase(&format!("{add} -stdinpassphrase -mountpoint /nix"))
    } else {
        format!("{add} -mountpoint /nix")
    };
    format!(
        "{add} && u=$({DISKUTIL} info -plist {VOLUME} | {PLUTIL} -extract VolumeUUID raw -) \
         && {{ [ -z \"$(/usr/bin/tail -c 1 {FSTAB})\" ] || echo >> {FSTAB}; }} \
         && echo \"{VOLUME_RECORD}$u\" >> {FSTAB}"
    )
}

/// Whether an fstab entry other than setup's mounts something at `/nix`.
fn other_nix_mount(text: &str) -> bool {
    text.lines()
        .filter(|line| !line.trim_start().starts_with('#') && *line != FSTAB_LINE)
        .any(|line| line.split_whitespace().nth(1) == Some("/nix"))
}
