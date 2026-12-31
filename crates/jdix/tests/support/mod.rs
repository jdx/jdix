//! A synthetic flake, a signed `file://` binary cache and an isolated
//! environment for running the built `jdix` end to end. Nothing here needs
//! Nix, the network or a build sandbox: the flake's packages are only ever
//! substituted from the cache these helpers write.

use ed25519_dalek::{Signer, SigningKey};
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

mod watchdog;
pub use watchdog::Watchdog;

/// The key the cache signs with and jdix trusts.
pub const TRUSTED: [u8; 32] = [7; 32];
/// A key jdix does not trust.
pub const UNTRUSTED: [u8; 32] = [9; 32];
pub const KEY_NAME: &str = "test-1";

/// The line `bin/hello` prints, before its arguments.
pub const HELLO: &str = "hello from jdix";

// Relocated paths keep the length of `/nix/store/<hash>-<name>`, so the
// private prefix must fit within it. A long name leaves room for the long
// temporary directories macOS uses.
const PAD: &str = "jdix-fixture-padded-so-relocated-paths-fit-under-long-temporary-directories";

/// Say that a test stops early because this host lacks something. That is an
/// error with `JDIX_TEST_REQUIRE_SETUP` set, for a host that has everything.
#[track_caller]
pub fn skipped(reason: &str) {
    assert!(
        std::env::var_os("JDIX_TEST_REQUIRE_SETUP").is_none(),
        "cannot run here: {reason}"
    );
    eprintln!("skipped: {reason}");
}

/// The Nix system string of this host, as jdix computes it.
pub fn system() -> String {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    format!("{}-{os}", std::env::consts::ARCH)
}

const FLAKE: &str = r#"{
  outputs = { self }:
    let
      system = "@SYSTEM@";
      # Never built: every test substitutes these from a signed cache.
      mk = name: attrs: derivation ({
        inherit name system;
        builder = "/bin/sh";
        args = [ "-c" "exit 1" ];
      } // attrs);
      hello = mk "hello-@PAD@" { };
      fail = mk "fail-@PAD@" { pname = "fail"; };
    in {
      packages.${system} = {
        inherit hello fail;
        default = hello;
      };
      apps.${system}.hello = {
        type = "app";
        program = "${hello}/bin/hello";
      };
      number = 42;
      greeting = "hi";
      set = { a = 1; b = [ true null "x" ]; };
    };
}
"#;

/// Directories for one test, and its time limit. Dropping it removes
/// everything.
pub struct Fixture {
    _watchdog: Watchdog,
    _base: tempfile::TempDir,
    /// The canonical base directory.
    pub base: PathBuf,
    /// The flake directory, canonical.
    pub flake: PathBuf,
    /// JDIX_ROOT. jdix creates it.
    pub root: PathBuf,
    /// The `file://` binary cache.
    pub cache: PathBuf,
    /// The key trusted through NIX_CONFIG.
    pub trusted: SigningKey,
    pub home: PathBuf,
    pub config: PathBuf,
}

/// Let nobody else write to these.
pub fn private(paths: &[&Path]) {
    use std::os::unix::fs::PermissionsExt;
    for path in paths {
        let mode = if path.is_dir() { 0o755 } else { 0o644 };
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }
}

/// Where a test keeps its files. A command that puts a package in jdix's store
/// waits until the file system has written everything, also what other programs
/// write. On a disk that is still writing a build, one such wait can take most
/// of a minute. Without enough memory for that, or permission to run programs
/// there, the usual directory.
pub fn memory() -> PathBuf {
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::{StatVfsMountFlags, statvfs};
        let shm = PathBuf::from("/dev/shm");
        if let Ok(stat) = statvfs(&shm)
            && !stat.f_flag.contains(StatVfsMountFlags::NOEXEC)
            && stat.f_bavail.saturating_mul(stat.f_frsize) >= 1 << 30
            && tempfile::tempdir_in(&shm).is_ok()
        {
            return shm;
        }
    }
    std::env::temp_dir()
}

/// The directories in the store are read-only, which would keep `TempDir` from
/// removing them.
impl Drop for Fixture {
    fn drop(&mut self) {
        let mut dirs = vec![self.base.clone()];
        while let Some(dir) = dirs.pop() {
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            // This is not true for a link to a directory.
            let is_dir = |entry: &fs::DirEntry| entry.file_type().is_ok_and(|kind| kind.is_dir());
            dirs.extend(entries.flatten().filter(is_dir).map(|entry| entry.path()));
        }
    }
}

impl Fixture {
    /// A flake and an empty cache directory, in [memory].
    pub fn new() -> Self {
        Self::new_in(&memory(), Watchdog::start())
    }

    /// [Self::new] in the usual temporary directory, for a test about that.
    /// The test has more time, because it can wait for other programs' writes,
    /// but less than nextest allows, so that the message names it.
    pub fn on_disk() -> Self {
        Self::new_in(&std::env::temp_dir(), Watchdog::start_with(150))
    }

    fn new_in(parent: &Path, watchdog: Watchdog) -> Self {
        // Outside any Git worktree, so the flake is a `path:` flake. Private,
        // because relocation refuses a prefix below a group-writable directory.
        let dir = tempfile::Builder::new()
            .prefix("jdix-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(parent)
            .unwrap();
        let base = dir.path().canonicalize().unwrap();
        let flake = base.join("flake");
        let cache = base.join("cache");
        let home = base.join("home");
        let config = base.join("config");
        for d in [&flake, &cache, &home, &config, &base.join("tmp")] {
            fs::create_dir(d).unwrap();
        }
        let text = FLAKE.replace("@SYSTEM@", &system()).replace("@PAD@", PAD);
        fs::write(flake.join("flake.nix"), text).unwrap();
        // Whatever the umask is: others who can write are named in messages.
        private(&[&flake, &flake.join("flake.nix")]);
        Self {
            _watchdog: watchdog,
            _base: dir,
            root: base.join("root"),
            base,
            flake,
            cache,
            trusted: SigningKey::from_bytes(&TRUSTED),
            home,
            config,
        }
    }

    /// A flake whose packages are all in the cache.
    pub fn cached() -> Self {
        Self::new().with_packages()
    }

    /// Put the flake's packages in the cache.
    pub fn with_packages(self) -> Self {
        self.publish("hello", &hello_tree(), &self.trusted);
        self.publish("fail", &fail_tree(), &self.trusted);
        self
    }

    pub fn flake_url(&self) -> String {
        format!("path:{}", self.flake.display())
    }

    /// `jdix` in the flake directory with an isolated environment.
    pub fn jdix(&self) -> Command {
        self.command(env!("CARGO_BIN_EXE_jdix"))
    }

    /// The Nix shim without a symlink: `jdix nix ...`.
    pub fn shim(&self) -> Command {
        let mut command = self.jdix();
        command.arg("nix");
        command
    }

    /// The binary through a `nix` symlink.
    pub fn nix(&self) -> Command {
        let bin = self.base.join("bin");
        let link = bin.join("nix");
        if !link.exists() {
            fs::create_dir_all(&bin).unwrap();
            symlink(env!("CARGO_BIN_EXE_jdix"), &link).unwrap();
        }
        self.command(link)
    }

    /// `program` with the isolated environment `jdix` gets. Its stdin is
    /// empty, never the terminal the tests may run in.
    pub fn command(&self, program: impl AsRef<OsStr>) -> Command {
        let public = base64(self.trusted.verifying_key().as_bytes());
        let mut command = Command::new(program);
        command
            .current_dir(&self.flake)
            .stdin(Stdio::null())
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &self.home)
            // A shell that jdix starts leaves a directory there.
            .env("TMPDIR", self.base.join("tmp"))
            .env("XDG_CACHE_HOME", self.base.join("xdg-cache"))
            .env("XDG_DATA_HOME", self.base.join("xdg-data"))
            .env("XDG_STATE_HOME", self.base.join("xdg-state"))
            .env("XDG_CONFIG_HOME", &self.config)
            .env("XDG_CONFIG_DIRS", &self.config)
            .env("NIX_CONF_DIR", &self.config)
            .env("JDIX_ROOT", &self.root)
            // Exact stderr: no progress lines, however slow the host.
            .env("JDIX_PROGRESS", "0")
            .env(
                "NIX_CONFIG",
                format!(
                    "substituters = file://{}\ntrusted-public-keys = {KEY_NAME}:{public}\n",
                    self.cache.display()
                ),
            );
        command
    }

    /// Evaluate `attr` of the flake to a string.
    pub fn eval_raw(&self, attr: &str) -> String {
        let out = self.jdix().args(["eval", "--raw", attr]).output().unwrap();
        assert_success(&out);
        String::from_utf8(out.stdout).unwrap()
    }

    /// The logical output path of package `name`.
    pub fn out_path(&self, name: &str) -> String {
        self.eval_raw(&format!(".#{name}.outPath"))
    }

    /// Put package `name`'s output in the cache as `tree`, signed by `key`.
    pub fn publish(&self, name: &str, tree: &Node, key: &SigningKey) {
        self.publish_to(&self.cache, name, tree, key, KEY_NAME);
    }

    /// Like [Self::publish], into another cache under another key name.
    pub fn publish_to(
        &self,
        cache: &Path,
        name: &str,
        tree: &Node,
        key: &SigningKey,
        key_name: &str,
    ) {
        publish_path(cache, &self.out_path(name), tree, key, key_name);
    }

    /// The kept prefixes under the root: two-character directories.
    pub fn prefixes(&self) -> Vec<PathBuf> {
        let mut found: Vec<PathBuf> = match fs::read_dir(&self.root) {
            Ok(entries) => entries
                .map(|e| e.unwrap().path())
                .filter(|p| p.is_dir() && p.file_name().unwrap().len() <= 4)
                .collect(),
            Err(_) => Vec::new(),
        };
        found.sort();
        found
    }

    /// The canonical root, as jdix reports realised paths.
    pub fn canonical_root(&self) -> PathBuf {
        self.root.canonicalize().unwrap()
    }
}

/// Put `tree` in `cache` as `store_path`, signed by `key`.
pub fn publish_path(cache: &Path, store_path: &str, tree: &Node, key: &SigningKey, key_name: &str) {
    publish_with(cache, store_path, &[], tree, key, key_name);
}

/// [publish_path] of an object that refers to `references`, in order.
pub fn publish_with(
    cache: &Path,
    store_path: &str,
    references: &[&str],
    tree: &Node,
    key: &SigningKey,
    key_name: &str,
) {
    let nar = nar(tree);
    let nar_hash = format!("sha256:{}", nix32(&Sha256::digest(&nar)));
    let fingerprint = format!(
        "1;{store_path};{nar_hash};{};{}",
        nar.len(),
        references.join(",")
    );
    let signature = base64(&key.sign(fingerprint.as_bytes()).to_bytes());
    let url = format!("nar/{}.nar", &nar_hash["sha256:".len()..]);
    let narinfo = format!(
        "StorePath: {store_path}\nURL: {url}\nCompression: none\n\
         FileHash: {nar_hash}\nFileSize: {size}\nNarHash: {nar_hash}\n\
         NarSize: {size}\nReferences: {names}\nSig: {key_name}:{signature}\n",
        size = nar.len(),
        names = references.join(" ").replace("/nix/store/", ""),
    );
    let hash = &store_path["/nix/store/".len().."/nix/store/".len() + 32];
    fs::create_dir_all(cache.join("nar")).unwrap();
    fs::write(cache.join(url), nar).unwrap();
    fs::write(cache.join(format!("{hash}.narinfo")), narinfo).unwrap();
}

/// The archive of a file tree.
pub fn nar(tree: &Node) -> Vec<u8> {
    let mut nar = Vec::new();
    string(&mut nar, b"nix-archive-1");
    encode(&mut nar, tree);
    nar
}

/// A store object's file tree.
pub enum Node {
    File(Vec<u8>, bool),
    Dir(Vec<(&'static str, Node)>),
    Link(&'static str),
}

/// `bin/hello`: prints [HELLO] and its arguments.
pub fn hello_tree() -> Node {
    let script = format!("#!/bin/sh\necho \"{HELLO}\" \"$@\"\n");
    Node::Dir(vec![(
        "bin",
        Node::Dir(vec![
            ("hello", Node::File(script.into_bytes(), true)),
            (
                "other",
                Node::File(b"#!/bin/sh\necho other\n".to_vec(), true),
            ),
        ]),
    )])
}

/// `bin/fail`: exits 3.
pub fn fail_tree() -> Node {
    Node::Dir(vec![(
        "bin",
        Node::Dir(vec![(
            "fail",
            Node::File(b"#!/bin/sh\necho failing >&2\nexit 3\n".to_vec(), true),
        )]),
    )])
}

// The NAR format: length-prefixed strings padded to 8 bytes, directory
// entries sorted by name.
fn string(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    out.extend_from_slice(bytes);
    out.resize(out.len().next_multiple_of(8), 0);
}

fn encode(out: &mut Vec<u8>, node: &Node) {
    string(out, b"(");
    string(out, b"type");
    match node {
        Node::File(contents, executable) => {
            string(out, b"regular");
            if *executable {
                string(out, b"executable");
                string(out, b"");
            }
            string(out, b"contents");
            string(out, contents);
        }
        Node::Dir(entries) => {
            string(out, b"directory");
            let mut sorted: Vec<_> = entries.iter().collect();
            sorted.sort_by_key(|(name, _)| *name);
            for (name, child) in sorted {
                string(out, b"entry");
                string(out, b"(");
                string(out, b"name");
                string(out, name.as_bytes());
                string(out, b"node");
                encode(out, child);
                string(out, b")");
            }
        }
        Node::Link(target) => {
            string(out, b"symlink");
            string(out, b"target");
            string(out, target.as_bytes());
        }
    }
    string(out, b")");
}

/// Nix's base-32: the digest read as a little-endian number, most
/// significant 5-bit group first.
pub fn nix32(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 32] = b"0123456789abcdfghijklmnpqrsvwxyz";
    let groups = (bytes.len() * 8).div_ceil(5);
    (0..groups)
        .rev()
        .map(|g| {
            let bit = g * 5;
            let (i, shift) = (bit / 8, bit % 8);
            let mut value = u16::from(bytes[i]) >> shift;
            if let Some(next) = bytes.get(i + 1) {
                value |= u16::from(*next) << (8 - shift);
            }
            DIGITS[usize::from(value & 0x1f)] as char
        })
        .collect()
}

/// Standard base64 with padding.
pub fn base64(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(DIGITS[(n >> (18 - 6 * i) & 0x3f) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

pub fn stdout(out: &Output) -> String {
    String::from_utf8(out.stdout.clone()).unwrap()
}

pub fn stderr(out: &Output) -> String {
    String::from_utf8(out.stderr.clone()).unwrap()
}

#[track_caller]
pub fn assert_success(out: &Output) {
    assert!(
        out.status.success(),
        "exit {:?}\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        stdout(out),
        stderr(out)
    );
}

/// Assert a failure with exit status `code` and exactly `message` on stderr.
#[track_caller]
pub fn assert_failure(out: &Output, code: i32, message: &str) {
    assert_eq!(
        (
            out.status.code(),
            stderr(out).as_str(),
            stdout(out).as_str()
        ),
        (Some(code), message, ""),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodings() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
        // Nix's base-32 of the empty string's SHA-256.
        assert_eq!(
            nix32(&Sha256::digest(b"")),
            "0mdqa9w1p6cmli6976v4wi0sw9r4p5prkj7lzfd1877wk11c9c73"
        );
    }
}
