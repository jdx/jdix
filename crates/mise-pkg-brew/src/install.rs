use crate::{Bottle, invalid};
use mise_pkg_core::PackageEnvironment;
use rustix::fs::{CWD, RenameFlags, renameat_with};
use std::fs;
use std::io;
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::{Path, PathBuf};

mod archive;
mod elf;
mod manifest;

/// Local, relocated output. Only the caller's original bottle and manifest
/// digests identify upstream bytes. Never serialize these paths into a lock.
#[derive(Debug)]
pub struct Installed {
    pub prefix: PathBuf,
    /// Candidate discovery paths. Before using these paths for a build, the
    /// caller must verify that its scoped pkg-config resolves the expected
    /// module and version and selects headers and libraries from this prefix.
    pub environment: PackageEnvironment,
}

impl Bottle {
    /// Install a dependency-free x86-64 Linux development library from a trusted
    /// plan or lock. Supply the raw OCI image index and gzipped tarball. Both
    /// must match their pinned SHA-256 before extraction.
    ///
    /// The caller specifies the target's glibc (major, minor) and guarantees a
    /// Core 2 or newer CPU. Cross-staging does not inspect the build host.
    /// Only unrevisioned, unrebuilt bottles with no binary patch list,
    /// simple sibling links and supported pkg-config/ELF edits are accepted.
    ///
    /// Supply a new absolute prefix under a trusted, private user-owned directory.
    /// A successful call publishes the complete prefix in one no-replace rename.
    /// Existing paths are never reused. No Brew commands or hooks run.
    ///
    /// Success verifies artifact identity and stages the files. The installer
    /// does not execute pkg-config or interpret arbitrary flags in .pc files.
    /// Check discovery separately as described on [Installed::environment]
    /// before activating the package. In particular, a pinned .pc file can
    /// contain absolute paths outside this prefix.
    pub fn install_linux_x86_64(
        &self,
        manifest: &[u8],
        archive: &[u8],
        glibc: (u32, u32),
        prefix: &Path,
    ) -> io::Result<Installed> {
        let tab = manifest::verify(self, manifest, archive, glibc)?;
        let parent = prefix
            .parent()
            .filter(|_| prefix.is_absolute() && prefix.file_name().is_some())
            .ok_or_else(|| invalid("expected an absolute installation prefix"))?;
        // Both pkg-config and CMake consume path lists. CMake additionally
        // treats semicolons as list separators on Unix.
        if prefix
            .as_os_str()
            .as_encoded_bytes()
            .iter()
            .any(|b| matches!(b, b':' | b';'))
        {
            return Err(invalid("ambiguous package discovery path"));
        }
        let meta = parent.symlink_metadata()?;
        if !meta.is_dir()
            || meta.uid() != rustix::process::geteuid().as_raw()
            || meta.mode() & 0o077 != 0
        {
            return Err(invalid("expected a private, user-owned parent directory"));
        }
        let stage = tempfile::Builder::new()
            .prefix(".brew-")
            .tempdir_in(parent)?;
        let cellar = stage.path().join("Cellar");
        fs::create_dir(&cellar)?;
        let keg = Path::new(&self.name).join(&self.version);
        archive::extract(&cellar, &keg, archive, tab)?;
        let opt = stage.path().join("opt");
        fs::create_dir(&opt)?;
        symlink(Path::new("../Cellar").join(&keg), opt.join(&self.name))?;

        let path = prefix.join("opt").join(&self.name);
        let lib = path.join("lib");
        let environment = PackageEnvironment {
            include_dirs: vec![path.join("include")],
            library_dirs: vec![lib.clone()],
            pkg_config_dirs: vec![lib.join("pkgconfig")],
            runtime_dirs: vec![lib],
            cmake_prefixes: vec![path],
        };
        renameat_with(CWD, stage.path(), CWD, prefix, RenameFlags::NOREPLACE)?;
        Ok(Installed {
            prefix: prefix.into(),
            environment,
        })
    }
}
