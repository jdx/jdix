//! Archive pins from https://releases.nixos.org/nix/nix-2.36.0/install
//! (read as data). When updating, authenticate the new archive before computing
//! the separate store digest described in `store_digest`. Neither digest may
//! come from the transport or a local receipt at runtime.
use super::NixRuntime;
use rustix::fs::{CWD, RenameFlags, renameat_with};
use rustix::process::geteuid;
use sha2::{Digest, Sha256};
use std::fs::{self, DirBuilder, File, Metadata};
use std::io::{self, Error, ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Component, Path};

mod store;
use store::{extract, store_digest};

const VERSION: &str = "2.36.0";

struct Release<'a> {
    system: &'a str,
    size: usize,
    archive_sha256: &'a str,
    store_sha256: &'a str,
    executable: &'a str,
}

#[cfg(any(test, target_arch = "x86_64"))]
const X86_64: Release = Release {
    system: "x86_64-linux",
    size: 28_522_676,
    archive_sha256: "c4d1aed088f62aa729823cffa3269e880de6ce6102fecb8909f2821eedb2f2eb",
    store_sha256: "a2c8b02b66dad7d75e951bf2d912528982adf1e8c8e519cb634c47561fcdd87b",
    executable: "wmva6d5hsanyh2lbl08fcc5a3xhn1szq-nix-2.36.0/bin/nix",
};

#[cfg(any(test, target_arch = "aarch64"))]
const AARCH64: Release = Release {
    system: "aarch64-linux",
    size: 25_975_800,
    archive_sha256: "ee696971de946d311699f6dd639cccc8c6734aec9a061b8e205de0ce6515e5ae",
    store_sha256: "bdd9d73b16a5e8471bf9cc4edbc35fc295017f49cbc0d7cbe04328539b4b0bfa",
    executable: "r86n2x9d817xjk96ljx8hpa72cpn3bxm-nix-2.36.0/bin/nix",
};

impl NixRuntime {
    /// Provision official Nix 2.36.0 for the Linux host architecture. Supply an
    /// absolute private cache directory (created 0700 if absent) under existing
    /// trusted parents. The immediate parent must be readable for directory
    /// sync. Keep the cache private and unchanged throughout the runtime's
    /// lifetime. Processes running as this user must be trusted.
    ///
    /// On a miss, `fetch` receives the pinned HTTPS URL. Set transport timeouts
    /// and restrict redirects to trusted origins. The bounded response is checked
    /// against the built-in SHA-256 before extraction. A hit verifies the receipt
    /// and entire store offline. Corruption fails closed without calling `fetch`
    /// or replacing files. Planning still requires Bubblewrap.
    ///
    /// A pre-fetched archive also works on a fully offline host.
    ///
    /// ```no_run
    /// use jdix_nix_runtime::NixRuntime;
    /// use std::{fs::File, path::Path};
    /// # fn example(cache: &Path, archive: &Path, source: &Path) -> std::io::Result<()> {
    /// let runtime = NixRuntime::provision_linux(cache, |_| File::open(archive))?;
    /// let plan = runtime.plan(source, "x86_64-linux", "default")?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn provision_linux<R: Read>(
        cache: &Path,
        fetch: impl FnOnce(&str) -> io::Result<R>,
    ) -> io::Result<Self> {
        #[cfg(target_arch = "x86_64")]
        let release = X86_64;
        #[cfg(target_arch = "aarch64")]
        let release = AARCH64;
        release.provision(cache, fetch)
    }
}

impl Release<'_> {
    fn provision<R: Read>(
        &self,
        cache: &Path,
        fetch: impl FnOnce(&str) -> io::Result<R>,
    ) -> io::Result<NixRuntime> {
        // Rebuild to remove trailing slashes before checking for symlinks.
        let cache = cache.components().collect::<std::path::PathBuf>();
        prepare_cache(&cache)?;
        let dest = cache.join(self.archive_sha256);
        match dest.symlink_metadata() {
            Ok(_) => {
                self.verify(&dest)?;
                return self.runtime(&cache);
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }

        let prefix = format!("nix-{VERSION}-{}", self.system);
        let url = format!("https://releases.nixos.org/nix/nix-{VERSION}/{prefix}.tar.xz");
        let mut bytes = Vec::with_capacity(self.size + 1);
        fetch(&url)?
            .take(self.size as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() != self.size || hex_encode(&Sha256::digest(&bytes)) != self.archive_sha256 {
            return Err(invalid("Nix runtime archive size or SHA-256 mismatch"));
        }

        let stage = tempfile::Builder::new()
            .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .tempdir_in(&cache)?;
        extract(&bytes, &prefix, &stage.path().join("store"))?;
        let mut receipt = create_file(&stage.path().join("receipt.json"), 0o400)?;
        receipt.write_all(&self.receipt())?;
        receipt.sync_all()?;
        File::open(stage.path())?.sync_all()?;
        self.verify(stage.path())?;

        // A concurrent winner must pass the same checks. Never overwrite even
        // an empty or damaged installation left at the digest path.
        match renameat_with(CWD, stage.path(), CWD, &dest, RenameFlags::NOREPLACE) {
            Ok(()) => {
                let _ = stage.keep();
            }
            Err(rustix::io::Errno::EXIST) => self.verify(&dest)?,
            Err(e) => return Err(e.into()),
        }
        self.runtime(&cache)
    }

    fn receipt(&self) -> Vec<u8> {
        serde_json::json!({
            // Sorted even if a downstream crate enables serde_json/preserve_order.
            "archive_sha256": self.archive_sha256,
            "executable": self.executable,
            "schema": 1,
            "store_sha256": self.store_sha256,
            "system": self.system,
            "version": VERSION,
        })
        .to_string()
        .into_bytes()
    }

    fn verify(&self, dest: &Path) -> io::Result<()> {
        private_dir(dest)?;
        let receipt = dest.join("receipt.json");
        let meta = receipt.symlink_metadata()?;
        let expected = self.receipt();
        if !private_file(&meta, 0o400)
            || meta.len() != expected.len() as u64
            || fs::read(receipt)? != expected
        {
            return Err(invalid("invalid private Nix runtime receipt"));
        }
        let store = dest.join("store");
        if store_digest(&store)? != self.store_sha256
            || !private_file(&store.join(self.executable).symlink_metadata()?, 0o500)
        {
            return Err(invalid("private Nix runtime store mismatch"));
        }
        Ok(())
    }

    fn runtime(&self, cache: &Path) -> io::Result<NixRuntime> {
        // Even a cache hit may have observed a concurrent rename before the
        // publisher could persist it.
        File::open(cache)?.sync_all()?;
        let store = cache.join(self.archive_sha256).join("store");
        NixRuntime::new(store.join(self.executable))?.with_linux_store(&store)
    }
}

fn prepare_cache(cache: &Path) -> io::Result<()> {
    if !cache.is_absolute()
        || cache.file_name().is_none()
        || cache.components().any(|c| c == Component::ParentDir)
    {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "expected an absolute private cache path",
        ));
    }
    let uid = geteuid().as_raw();
    for parent in cache
        .ancestors()
        .skip(1)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
    {
        let meta = parent.symlink_metadata()?;
        // Allow root's sticky /tmp. Reject links and ancestors replaceable by
        // other users before creating anything in the requested location.
        if !meta.is_dir()
            || (meta.uid() != 0 && meta.uid() != uid)
            || (meta.mode() & 0o022 != 0 && meta.mode() & 0o1000 == 0)
        {
            return Err(invalid("untrusted Nix runtime cache parent"));
        }
    }
    match DirBuilder::new().mode(0o700).create(cache) {
        Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    private_dir(cache)?;
    // A concurrent creator or interrupted first attempt may not have synced
    // the parent's new entry, even when mkdir reports AlreadyExists.
    File::open(cache.parent().expect("validated absolute non-root cache"))?.sync_all()
}

fn private_dir(path: &Path) -> io::Result<()> {
    let meta = path.symlink_metadata()?;
    if !meta.is_dir() || meta.uid() != geteuid().as_raw() || meta.mode() & 0o7777 != 0o700 {
        return Err(invalid("expected a private 0700 Nix runtime directory"));
    }
    Ok(())
}

fn private_file(meta: &Metadata, mode: u32) -> bool {
    meta.is_file()
        && meta.uid() == geteuid().as_raw()
        && meta.nlink() == 1
        && meta.mode() & 0o7777 == mode
}

fn create_file(path: &Path, mode: u32) -> io::Result<File> {
    File::options()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)
}

fn invalid(message: &'static str) -> Error {
    Error::new(ErrorKind::InvalidData, message)
}

struct HashWriter<'a>(&'a mut Sha256);

impl io::Write for HashWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
mod tests;
