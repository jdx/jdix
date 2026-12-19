//! The root steps that create and remove the [super::SystemStore].
//!
//! [setup] and [teardown] only inspect the host, as the current user, and
//! return a [Plan]. Nothing changes until the caller runs it. Show the plan
//! to the user and run it only after they explicitly agree: every step
//! needs root and changes system configuration. Each [Step] is a program and
//! literal arguments, with optional standard input, and no shell.
//!
//! On Linux the store is a directory: `/nix` owned by root, the [MARKER]
//! and `/nix/store` owned by the user with mode 0700.
//!
//! macOS keeps `/` read-only, so `/nix` is a mount point that
//! `/etc/synthetic.conf` asks the system to create at boot (see
//! `man synthetic.conf`). The store lives on its own APFS volume,
//! [VOLUME], in the boot volume's container, mounted at `/nix` through an
//! `/etc/fstab` entry with `nobrowse` so the Finder does not show it.
//! Ownership is enabled on the volume, Spotlight indexing is off, and the
//! rest is as on Linux. With FileVault on, an unencrypted volume would hold
//! the store outside FileVault's protection, and an encrypted one needs an
//! unlock at every boot that mise-pkg does not install, so [setup] refuses.
//!
//! [teardown] reverses each step that it can attribute to mise-pkg and
//! leaves anything else alone. On macOS `/nix` itself disappears at the
//! next reboot, once `/etc/synthetic.conf` no longer names it.

use super::{MARKER, Refusal, STORE, SystemStore, marker_text, nix_installation};
use std::ffi::OsString;
use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The name of the macOS APFS volume that holds the store.
pub const VOLUME: &str = "mise-pkg-nix";

const SYNTHETIC: &str = "/etc/synthetic.conf";
const FSTAB: &str = "/etc/fstab";
/// The volume is mounted by name, so the entry survives a new UUID.
const FSTAB_LINE: &str = "LABEL=mise-pkg-nix /nix apfs rw,nobrowse";
const APFS_UTIL: &str = "/System/Library/Filesystems/apfs.fs/Contents/Resources/apfs.util";
const DISKUTIL: &str = "/usr/sbin/diskutil";

/// One command to run as root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    /// What the step does, for the user.
    pub summary: String,
    /// An absolute program path.
    pub program: String,
    pub args: Vec<String>,
    /// Bytes to write to the program's standard input.
    pub stdin: Option<String>,
    /// Ignore the exit status: a later step depends on the result instead.
    pub tolerate_failure: bool,
}

impl Step {
    fn new(summary: impl Into<String>, program: &str, args: &[&str]) -> Self {
        Self {
            summary: summary.into(),
            program: program.to_owned(),
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            stdin: None,
            tolerate_failure: false,
        }
    }

    fn with_stdin(mut self, stdin: impl Into<String>) -> Self {
        self.stdin = Some(stdin.into());
        self
    }

    /// The command line, with `elevate` (such as `["sudo"]`) in front.
    pub fn command(&self, elevate: &[&str]) -> Command {
        let mut argv: Vec<OsString> = elevate.iter().map(OsString::from).collect();
        argv.push(self.program.clone().into());
        argv.extend(self.args.iter().map(OsString::from));
        let mut command = Command::new(&argv[0]);
        command.args(&argv[1..]);
        command
    }

    /// Run the step, prefixed with `elevate`, and wait for it.
    pub fn run(&self, elevate: &[&str]) -> io::Result<()> {
        let mut command = self.command(elevate);
        command.stdout(Stdio::null());
        command.stdin(if self.stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        });
        let mut child = command.spawn()?;
        if let Some(text) = &self.stdin {
            let mut stdin = child.stdin.take().expect("piped stdin");
            stdin.write_all(text.as_bytes())?;
        }
        let status = child.wait()?;
        if !status.success() && !self.tolerate_failure {
            return Err(io::Error::other(format!("`{self}` failed: {status}")));
        }
        Ok(())
    }
}

/// The command line, quoted for a POSIX shell, then any standard input.
impl fmt::Display for Step {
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
        // A here-string adds the final newline. Bash and zsh read $'...'.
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

/// Root steps, in order. An empty plan has nothing left to do.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    pub steps: Vec<Step>,
    /// Anything the user should know before agreeing, such as a reboot.
    pub notes: Vec<String>,
}

impl Plan {
    pub fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }

    /// Run every step in order with `elevate` in front, stopping at the
    /// first failure. Run it only after the user agreed to this plan.
    pub fn run(&self, elevate: &[&str]) -> io::Result<()> {
        for step in &self.steps {
            step.run(elevate)?;
        }
        Ok(())
    }
}

/// What [setup] and [teardown] need to know about the host.
#[derive(Debug, Clone, Default)]
#[doc(hidden)]
pub struct Host {
    pub uid: u32,
    pub gid: u32,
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
    pub filevault: bool,
    pub synthetic: Option<String>,
    pub fstab: Option<String>,
    /// The volume mounted at `/nix`: its device and name.
    pub nix_volume: Option<(String, String)>,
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
            root: PathBuf::from("/"),
            macos,
        })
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
        let read = |path: &str| match std::fs::read_to_string(path) {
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
        // Only a volume mounted exactly at /nix counts, not the boot volume
        // that holds an empty /nix directory.
        let nix_volume = match info("/nix")? {
            Some(plist) if plist_string(&plist, "MountPoint").as_deref() == Some("/nix") => {
                plist_string(&plist, "DeviceIdentifier").zip(plist_string(&plist, "VolumeName"))
            }
            _ => None,
        };
        let filevault = Command::new("/usr/bin/fdesetup")
            .arg("isactive")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .is_ok_and(|output| output.stdout.trim_ascii() == b"true");
        Ok(Self {
            container,
            filevault,
            synthetic: read(SYNTHETIC)?,
            fstab: read(FSTAB)?,
            nix_volume,
        })
    }
}

/// The string value right after `<key>key</key>` in a plist.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(super) fn plist_string(plist: &str, key: &str) -> Option<String> {
    let rest = &plist[plist.find(&format!("<key>{key}</key>"))? + key.len() + 11..];
    let rest = rest.trim_start().strip_prefix("<string>")?;
    Some(rest[..rest.find("</string>")?].to_owned())
}

/// Plan the setup of the system store on this host for the current user.
/// Returns an empty plan if it is already set up. Refuses any sign of a Nix
/// installation and a `/nix` that mise-pkg did not create.
pub fn setup() -> Result<Plan, Refusal> {
    let host = Host::current().map_err(|source| Refusal::Io {
        path: "/".into(),
        source,
    })?;
    setup_for(&host)
}

/// Plan the removal of the system store and everything [setup] added.
/// This deletes every object in the store.
pub fn teardown() -> Result<Plan, Refusal> {
    let host = Host::current().map_err(|source| Refusal::Io {
        path: "/".into(),
        source,
    })?;
    teardown_for(&host)
}

#[doc(hidden)]
pub fn setup_for(host: &Host) -> Result<Plan, Refusal> {
    if host.uid == 0 {
        return Err(Refusal::Unsafe {
            path: STORE.into(),
            reason: "set it up for a regular user, not root".into(),
        });
    }
    if let Some(evidence) = nix_installation(&host.root)? {
        return Err(Refusal::NixInstallation { evidence });
    }
    if SystemStore::open_for(&host.root, host.uid).is_ok() {
        return Ok(Plan::default());
    }
    if host.exists("/nix") {
        return Err(Refusal::NotOurs {
            path: "/nix".into(),
            reason: "it already exists. Remove it, or run the mise-pkg teardown if a \
                     setup was interrupted"
                .into(),
        });
    }
    let mut plan = Plan::default();
    if let Some(mac) = &host.macos {
        mac_volume(&mut plan, mac)?;
    } else {
        plan.steps.push(Step::new(
            "create /nix, owned by root",
            "/bin/mkdir",
            &["-m", "0755", "/nix"],
        ));
    }
    let owner = format!("{}:{}", host.uid, host.gid);
    plan.steps.extend([
        Step::new(
            format!(
                "record that mise-pkg set up /nix/store for uid {}",
                host.uid
            ),
            "/usr/bin/tee",
            &[MARKER],
        )
        .with_stdin(marker_text(host.uid)),
        Step::new(
            "let everyone read the marker",
            "/bin/chmod",
            &["0644", MARKER],
        ),
        Step::new(
            "create /nix/store, private to its owner",
            "/bin/mkdir",
            &["-m", "0700", STORE],
        ),
        Step::new(
            format!("give /nix/store to uid {}", host.uid),
            "/usr/sbin/chown",
            &[&owner, STORE],
        ),
    ]);
    if host.macos.is_none() {
        // chown lives in /bin on some distributions and /usr/sbin on others.
        let step = plan.steps.last_mut().unwrap();
        step.program = "/bin/chown".into();
    }
    Ok(plan)
}

fn mac_volume(plan: &mut Plan, mac: &MacHost) -> Result<(), Refusal> {
    if mac.filevault {
        return Err(Refusal::Unsafe {
            path: "/nix".into(),
            reason: "FileVault is on. An unencrypted store volume would sit outside \
                     its protection, and mise-pkg cannot yet unlock an encrypted one \
                     at boot"
                .into(),
        });
    }
    if mac.synthetic.as_deref().is_some_and(names_nix) {
        return Err(Refusal::NotOurs {
            path: SYNTHETIC.into(),
            reason: "it already names nix, perhaps for a Nix installation awaiting a \
                     reboot"
                .into(),
        });
    }
    if mac.fstab.as_deref().is_some_and(mounts_nix) {
        return Err(Refusal::NotOurs {
            path: FSTAB.into(),
            reason: "it already mounts a volume at /nix".into(),
        });
    }
    let synthetic = match mac.synthetic.as_deref() {
        Some(text) if !text.is_empty() && !text.ends_with('\n') => "\nnix\n",
        _ => "nix\n",
    };
    let fstab = match mac.fstab.as_deref() {
        Some(text) if !text.is_empty() && !text.ends_with('\n') => format!("\n{FSTAB_LINE}\n"),
        _ => format!("{FSTAB_LINE}\n"),
    };
    let mut stitch = Step::new(
        "create the /nix mount point now instead of at the next boot",
        APFS_UTIL,
        &["-t"],
    );
    // It reports a status even when it created the mount point. The
    // volume step after it fails if /nix is still missing.
    stitch.tolerate_failure = true;
    plan.steps.extend([
        Step::new(
            "ask macOS to create an empty /nix mount point at boot",
            "/usr/bin/tee",
            &["-a", SYNTHETIC],
        )
        .with_stdin(synthetic),
        stitch,
        Step::new(
            "mount the volume at /nix at boot, hidden from the Finder",
            "/usr/bin/tee",
            &["-a", FSTAB],
        )
        .with_stdin(fstab),
        Step::new(
            format!(
                "add the APFS volume {VOLUME} to {} and mount it at /nix",
                mac.container
            ),
            DISKUTIL,
            &[
                "apfs",
                "addVolume",
                &mac.container,
                "APFS",
                VOLUME,
                "-mountpoint",
                "/nix",
            ],
        ),
        Step::new(
            "honor file ownership on the volume",
            DISKUTIL,
            &["enableOwnership", "/nix"],
        ),
        Step::new(
            "turn off Spotlight indexing of the volume",
            "/usr/bin/mdutil",
            &["-i", "off", "-d", "/nix"],
        ),
        Step::new(
            "keep Spotlight from indexing the volume again",
            "/usr/bin/touch",
            &["/nix/.metadata_never_index"],
        ),
        Step::new(
            "give /nix to root",
            "/usr/sbin/chown",
            &["root:wheel", "/nix"],
        ),
        Step::new(
            "make /nix read-only for others",
            "/bin/chmod",
            &["0755", "/nix"],
        ),
    ]);
    plan.notes.push(format!(
        "This adds `nix` to {SYNTHETIC} and an entry for {VOLUME} to {FSTAB}. The volume \
         shows in the Finder until the next reboot."
    ));
    Ok(())
}

#[doc(hidden)]
pub fn teardown_for(host: &Host) -> Result<Plan, Refusal> {
    if let Some(evidence) = nix_installation(&host.root)? {
        return Err(Refusal::NixInstallation { evidence });
    }
    let mut plan = Plan::default();
    let ours = match SystemStore::open_for(&host.root, host.uid) {
        Ok(_) => true,
        Err(Refusal::Missing { .. }) => false,
        // Only a marker for this user proves a /nix/store is ours to delete.
        Err(Refusal::Foreign { .. } | Refusal::Unsafe { .. })
            if super::check_marker(&host.at(MARKER), host.uid).is_ok() =>
        {
            true
        }
        Err(Refusal::NotOurs { .. }) if !host.exists(STORE) => false,
        Err(refusal) => return Err(refusal),
    };
    match &host.macos {
        Some(mac) => mac_teardown(&mut plan, host, mac, ours)?,
        None => {
            if ours && host.exists(STORE) {
                plan.steps.push(Step::new(
                    "delete /nix/store and every object in it",
                    "/bin/rm",
                    &["-rf", "--one-file-system", STORE],
                ));
            }
            if host.exists(MARKER) {
                plan.steps
                    .push(Step::new("remove the marker", "/bin/rm", &["-f", MARKER]));
            }
            if host.exists("/nix") {
                // Fails, leaving /nix, if anything else is in it.
                plan.steps
                    .push(Step::new("remove /nix if empty", "/bin/rmdir", &["/nix"]));
            }
        }
    }
    Ok(plan)
}

fn mac_teardown(plan: &mut Plan, host: &Host, mac: &MacHost, ours: bool) -> Result<(), Refusal> {
    match &mac.nix_volume {
        Some((device, name)) if name == VOLUME => {
            if !ours && host.exists(MARKER) {
                return Err(Refusal::NotOurs {
                    path: MARKER.into(),
                    reason: "the volume's marker names another user".into(),
                });
            }
            plan.steps.push(Step::new(
                format!("delete the APFS volume {VOLUME} ({device}) and every object in it"),
                DISKUTIL,
                &["apfs", "deleteVolume", device],
            ));
        }
        Some((_, name)) => {
            return Err(Refusal::NotOurs {
                path: "/nix".into(),
                reason: format!("the volume mounted there is {name}, not {VOLUME}"),
            });
        }
        None if ours => {
            return Err(Refusal::NotOurs {
                path: "/nix".into(),
                reason: format!("the store is not on the {VOLUME} volume"),
            });
        }
        None => {}
    }
    let fstab_ours = mac
        .fstab
        .as_deref()
        .is_some_and(|text| text.lines().any(|line| line.trim() == FSTAB_LINE));
    if let Some(text) = mac.fstab.as_deref().filter(|_| fstab_ours) {
        plan.steps
            .push(rewrite(FSTAB, text, |line| line.trim() == FSTAB_LINE));
    }
    // The synthetic entry is ours only next to our volume or mount entry.
    let attributable = fstab_ours || mac.nix_volume.is_some();
    if let Some(text) = mac
        .synthetic
        .as_deref()
        .filter(|text| attributable && names_nix(text))
    {
        plan.steps
            .push(rewrite(SYNTHETIC, text, |line| line.trim_end() == "nix"));
        plan.notes
            .push("The empty /nix mount point disappears at the next reboot.".into());
    }
    Ok(())
}

/// A step that rewrites `path` without the lines `drop` selects, or
/// removes the file if nothing else is left in it.
fn rewrite(path: &str, text: &str, drop: impl Fn(&str) -> bool) -> Step {
    let kept: String = text
        .split_inclusive('\n')
        .filter(|line| !drop(line.trim_end_matches('\n')))
        .collect();
    if kept.trim().is_empty() {
        Step::new(format!("remove {path}"), "/bin/rm", &["-f", path])
    } else {
        Step::new(
            format!("remove the mise-pkg entry from {path}"),
            "/usr/bin/tee",
            &[path],
        )
        .with_stdin(kept)
    }
}

/// Whether synthetic.conf creates `/nix`, as a directory or a link.
fn names_nix(text: &str) -> bool {
    text.lines()
        .filter(|line| !line.starts_with('#'))
        .any(|line| {
            line.split('\t')
                .next()
                .is_some_and(|name| name.trim() == "nix")
        })
}

/// Whether an fstab entry mounts something at `/nix`.
fn mounts_nix(text: &str) -> bool {
    text.lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .any(|line| line.split_whitespace().nth(1) == Some("/nix"))
}

impl Host {
    /// A fake host rooted at `root`, for tests.
    #[doc(hidden)]
    pub fn at_root(root: &Path, uid: u32, gid: u32, macos: Option<MacHost>) -> Self {
        Self {
            uid,
            gid,
            root: root.to_owned(),
            macos,
        }
    }
}
