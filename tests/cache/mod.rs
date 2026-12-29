//! A synthetic signed package in a binary cache, for tests of installs.

use ed25519_dalek::{Signer, SigningKey};
use jdix_lib::nix::{Client, gc::Registry, install};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, Cursor};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::Path;

fn nix32(bytes: &[u8]) -> String {
    const ALPHABET: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";
    let len = (bytes.len() * 8 - 1) / 5 + 1;
    (0..len)
        .rev()
        .map(|n| {
            let (i, j) = (n * 5 / 8, n * 5 % 8);
            let high = bytes.get(i + 1).map_or(0, |b| (*b as u16) << (8 - j));
            ALPHABET[(((bytes[i] as u16) >> j | high) & 0x1f) as usize] as char
        })
        .collect()
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | (*b as u32) << (16 - 8 * i));
        for i in 0..4 {
            out.push(if i <= chunk.len() {
                ALPHABET[(n >> (18 - 6 * i) & 0x3f) as usize] as char
            } else {
                '='
            });
        }
    }
    out
}

/// A binary cache with one signed package, which has no references.
pub struct Cache {
    root: &'static str,
    pub client: Client,
    info: String,
    nar: Vec<u8>,
}

impl Cache {
    pub fn new(root: &'static str, nar: Vec<u8>) -> Self {
        let signer = SigningKey::from_bytes(&[9; 32]);
        let key = format!("test:{}", base64(signer.verifying_key().as_bytes()));
        let hash = format!("sha256:{}", nix32(&Sha256::digest(&nar)));
        let size = nar.len();
        let signature = signer.sign(format!("1;{root};{hash};{size};").as_bytes());
        let info = format!(
            "StorePath: {root}\nReferences: \nNarHash: {hash}\nNarSize: {size}\n\
             FileSize: {size}\nFileHash: {hash}\nCompression: none\n\
             URL: nar/{}.nar\nSig: test:{}\n",
            &hash[7..],
            base64(&signature.to_bytes())
        );
        Self {
            root,
            client: Client::new(&key).unwrap(),
            info,
            nar,
        }
    }

    pub fn fetch(&self, key: &str) -> io::Result<Cursor<Vec<u8>>> {
        Ok(Cursor::new(if key.starts_with("nar/") {
            self.nar.clone()
        } else {
            self.info.clone().into_bytes()
        }))
    }

    // As mise does: lease and prove the closure through the registry, then
    // publish the prefix.
    pub fn install(
        &self,
        registry: &Registry,
        store: &Path,
        prefix: &Path,
    ) -> Result<jdix_lib::nix::Report, String> {
        let _lease = registry
            .install(&self.client, self.root, |key| self.fetch(key))
            .map_err(|e| e.to_string())?;
        // A failed install leaves its reserved prefix empty for a retry.
        if !prefix.exists() {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(prefix)
                .map_err(|e| e.to_string())?;
        }
        install(&self.client, self.root, store, prefix, |key| {
            self.fetch(key)
        })
        .map_err(|e| e.to_string())
    }
}

// Restore owner access to directories only. Linked files are shared with
// the store and keep their mode.
pub fn remove_prefix(path: &Path) -> io::Result<()> {
    if path.symlink_metadata()?.is_dir() {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        for entry in fs::read_dir(path)? {
            remove_prefix(&entry?.path())?;
        }
        fs::remove_dir(path)
    } else {
        fs::remove_file(path)
    }
}

// Filesystems known to lack reflinks, where unchanged files must be linked.
#[cfg(target_os = "linux")]
pub fn links_expected(path: &Path) -> bool {
    const EXT4: u64 = 0xEF53;
    const TMPFS: u64 = 0x0102_1994;
    let kind = rustix::fs::statfs(path).unwrap().f_type as u64;
    matches!(kind, EXT4 | TMPFS)
}
