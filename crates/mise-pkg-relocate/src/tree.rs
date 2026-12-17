use crate::{Report, binary, invalid, paths::Paths, unsupported};
use sha2::{Digest, Sha256};
use std::fs::{self, File, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::Path;

mod existing;
pub(crate) use existing::Existing;
#[cfg(target_os = "linux")]
mod sync;

pub fn check_prefix(path: &Path) -> io::Result<()> {
    let uid = rustix::process::geteuid().as_raw();
    if path.starts_with("/nix") || path.canonicalize()?.as_os_str() != path.as_os_str() {
        return Err(invalid(
            "use a canonical directory without symlink components",
        ));
    }
    for dir in path.ancestors() {
        let meta = dir.symlink_metadata()?;
        let owned = meta.uid() == uid;
        let sticky = meta.mode() & 0o1000 != 0;
        if !meta.is_dir()
            || (!owned && meta.uid() != 0)
            || (!sticky && meta.mode() & 0o022 != 0)
            || (dir == path && (!owned || meta.mode() & 0o777 != 0o700))
        {
            return Err(invalid(format!("insecure directory {}", dir.display())));
        }
    }
    Ok(())
}

pub fn check_private(path: &Path) -> io::Result<()> {
    check_prefix(path)?;
    if path.read_dir()?.next().transpose()?.is_some() {
        return Err(invalid(format!(
            "directory is not empty: {}",
            path.display()
        )));
    }
    Ok(())
}

// Even full-length macOS paths keep this well below ARG_MAX.
#[cfg(target_os = "macos")]
const VERIFY_BATCH: usize = 32;

#[derive(Default)]
pub struct CopyState {
    pub report: Report,
    pub(crate) existing: Option<Existing>,
    #[cfg(target_os = "linux")]
    writes: sync::Writes,
    #[cfg(target_os = "macos")]
    pending: Vec<std::path::PathBuf>,
    #[cfg(target_os = "macos")]
    pub(super) scratch: bool,
}

impl CopyState {
    // Signing and entitlement comparison are per image. Strict verification
    // accepts multiple paths, so amortize process startup across the closure.
    #[cfg(target_os = "macos")]
    fn queue_check(&mut self, path: &Path) -> io::Result<()> {
        self.pending.push(path.to_owned());
        if self.pending.len() == VERIFY_BATCH {
            binary::verify(&self.pending)?;
            self.pending.clear();
        }
        Ok(())
    }

    fn finish_file(
        &mut self,
        input: &Path,
        output: &Path,
        mut data: Vec<u8>,
        executable: bool,
        sign: bool,
    ) -> io::Result<[u8; 32]> {
        let mode = if executable { 0o755 } else { 0o644 };
        if let Some(existing) = self.existing {
            if sign {
                return Err(unsupported("cannot reproduce a signed Mach-O image"));
            }
            existing.file(output, mode, &data)?;
        } else {
            let mut file = File::create_new(output)?;
            file.write_all(&data)?;
            file.set_permissions(Permissions::from_mode(mode))?;
            #[cfg(target_os = "linux")]
            self.writes.sync(file)?;
            #[cfg(not(target_os = "linux"))]
            self.sync_file(file)?;
            if sign {
                drop(data);
                data = binary::sign(input, output)?;
                #[cfg(target_os = "macos")]
                self.queue_check(output)?;
                self.report.macho_files_signed += 1;
            }
        }
        Ok(file_digest(executable)
            .chain_update(&data)
            .finalize()
            .into())
    }

    #[cfg(not(target_os = "linux"))]
    fn sync_file(&self, file: File) -> io::Result<()> {
        // On macOS both File::sync_all and File::sync_data request
        // F_FULLFSYNC. Scratch never survives a restart as usable state.
        // Still surface writeback errors and close the file before signing.
        #[cfg(target_os = "macos")]
        if self.scratch {
            return Ok(rustix::io::retry_on_intr(|| rustix::fs::fsync(&file))?);
        }
        file.sync_all()
    }

    pub fn finish(self) -> io::Result<Report> {
        #[cfg(target_os = "macos")]
        if !self.pending.is_empty() {
            binary::verify(&self.pending)?;
        }
        #[cfg(target_os = "linux")]
        self.writes.finish()?;
        Ok(self.report)
    }
}

// A node's digest commits to its type and payload. Directories contain a
// sorted sequence of length-prefixed raw names and fixed-width child digests.
// `source` is the object's declared store path, independent of where its
// unrelocated tree happens to be.
pub fn copy(
    input: &Path,
    output: &Path,
    paths: &Paths,
    source: &str,
    state: &mut CopyState,
    depth: usize,
) -> io::Result<[u8; 32]> {
    if depth > 256 {
        return Err(unsupported("tree is too deep"));
    }
    let meta = input.symlink_metadata()?;
    if meta.is_dir() {
        if let Some(existing) = state.existing {
            existing.directory(output)?;
        } else {
            fs::create_dir(output)?;
            // Creation modes are filtered through the caller's umask.
            fs::set_permissions(output, Permissions::from_mode(0o700))?;
        }
        directory_digest(input, state.existing.map(|_| output), |name| {
            copy(
                &input.join(name),
                &output.join(name),
                paths,
                source,
                state,
                depth + 1,
            )
        })
    } else if meta.is_symlink() {
        let old = fs::read_link(input)?;
        let target = paths.link(&old, depth)?;
        if let Some(existing) = state.existing {
            existing.link(output, &target)?;
        } else {
            symlink(&target, output)?;
        }
        state.report.links_changed += usize::from(old != target);
        Ok(link_digest(&target))
    } else if meta.is_file() {
        let executable = meta.mode() & 0o111 != 0;
        // Scanning and validating the embedded binary tables needs the whole
        // file. Avoid unbounded allocations for unexpectedly large artifacts.
        let mut data = read_file(input, INPUT_LIMIT)?;
        let sign = if !executable && depth == 4 && crate::terminfo::candidate(input, &data) {
            crate::terminfo::rewrite(input, &mut data, paths, source).map(|()| {
                state.report.terminfo_files_changed += 1;
                false
            })
        } else {
            binary::rewrite(&mut data, paths, &mut state.report)
        }
        .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", input.display())))?;
        state.finish_file(input, output, data, executable, sign)
    } else {
        Err(invalid("unexpected special file in extracted tree"))
    }
}

pub(super) const INPUT_LIMIT: u64 = 256 << 20;
// Allow headroom for per-page hashes, alignment and signature metadata.
// The verifier has no pre-signing size, so use the same absolute bound
// here and when reading the signed image for entitlement checks.
pub(super) const FINAL_LIMIT: u64 = INPUT_LIMIT + (16 << 20);

fn open_file(path: &Path, limit: u64) -> io::Result<(io::Take<File>, u64)> {
    let file = File::open(path)?;
    let size = file.metadata()?.len();
    if size > limit {
        return Err(unsupported(format!(
            "{} exceeds the {} MiB file limit",
            path.display(),
            limit >> 20
        )));
    }
    Ok((file.take(size + 1), size))
}

pub(super) fn read_file(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let (mut file, size) = open_file(path, limit)?;
    let mut bytes = Vec::with_capacity(size as usize + 1);
    if file.read_to_end(&mut bytes)? as u64 != size {
        return Err(invalid("file size changed during relocation"));
    }
    Ok(bytes)
}

fn file_digest(executable: bool) -> Sha256 {
    Sha256::new()
        .chain_update(b"file\0")
        .chain_update([u8::from(executable)])
}

fn link_digest(target: &Path) -> [u8; 32] {
    Sha256::new()
        .chain_update(b"link\0")
        .chain_update(target.as_os_str().as_bytes())
        .finalize()
        .into()
}

fn directory_digest(
    dir: &Path,
    compare: Option<&Path>,
    mut child: impl FnMut(&std::ffi::OsStr) -> io::Result<[u8; 32]>,
) -> io::Result<[u8; 32]> {
    let mut hash = Sha256::new().chain_update(b"directory\0");
    let mut names = dir
        .read_dir()?
        .map(|r| r.map(|e| e.file_name()))
        .collect::<io::Result<Vec<_>>>()?;
    if let Some(other) = compare {
        existing::names(other, names.iter().map(|name| name.as_os_str()))?;
    }
    names.sort();
    for name in names {
        hash.update((name.len() as u64).to_be_bytes());
        hash.update(name.as_bytes());
        hash.update(child(&name)?);
    }
    Ok(hash.finalize().into())
}

/// Recompute the receipt digest without following links or transforming files.
pub fn digest(path: &Path, depth: usize) -> io::Result<[u8; 32]> {
    if depth > 256 {
        return Err(unsupported("tree is too deep"));
    }
    let meta = path.symlink_metadata()?;
    if meta.is_dir() {
        directory_digest(path, None, |name| digest(&path.join(name), depth + 1))
    } else if meta.is_symlink() {
        Ok(link_digest(&fs::read_link(path)?))
    } else if meta.is_file() {
        let (mut file, size) = open_file(path, FINAL_LIMIT)?;
        let mut hash = file_digest(meta.mode() & 0o111 != 0);
        if io::copy(&mut file, &mut hash)? != size {
            return Err(invalid("file size changed during verification"));
        }
        Ok(hash.finalize().into())
    } else {
        Err(invalid("unexpected file in relocated tree"))
    }
}

#[test]
fn signature_growth_is_bounded_separately_from_input_size() -> io::Result<()> {
    // Sparse lengths exercise the real open checks without a large read.
    let file = tempfile::NamedTempFile::new()?;
    let path = file.path();
    let input = 256 << 20;
    file.as_file().set_len(input)?;
    assert_eq!(open_file(path, INPUT_LIMIT)?.1, input);
    file.as_file().set_len(input + 1)?;
    assert_eq!(
        read_file(path, INPUT_LIMIT).unwrap_err().kind(),
        io::ErrorKind::Unsupported
    );
    assert_eq!(open_file(path, FINAL_LIMIT)?.1, input + 1);
    file.as_file().set_len(FINAL_LIMIT)?;
    assert_eq!(open_file(path, FINAL_LIMIT)?.1, FINAL_LIMIT);
    file.as_file().set_len(FINAL_LIMIT + 1)?;
    assert_eq!(
        digest(path, 0).unwrap_err().kind(),
        io::ErrorKind::Unsupported
    );
    Ok(())
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn rejects_damage_in_full_and_partial_signature_batches() {
    use std::process::Command;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("fixture.c");
    let image = dir.path().join("fixture");
    fs::write(&file, "int main(void) { return 0; }").unwrap();
    assert!(
        Command::new("/usr/bin/cc")
            .arg(&file)
            .arg("-o")
            .arg(&image)
            .status()
            .unwrap()
            .success()
    );
    let signed = dir.path().join("signed");
    fs::copy(&image, &signed).unwrap();
    binary::sign(&image, &signed).unwrap();

    let mut state = CopyState::default();
    for _ in 0..VERIFY_BATCH {
        state.queue_check(&signed).unwrap();
    }
    assert!(state.pending.is_empty());
    let damaged = dir.path().join("damaged");
    fs::copy(&signed, &damaged).unwrap();
    for path in [&signed, &damaged, &signed] {
        state.queue_check(path).unwrap();
    }
    fs::write(&damaged, b"truncated").unwrap();
    assert!(state.finish().is_err());

    let mut full = CopyState::default();
    full.queue_check(&damaged).unwrap();
    for _ in 1..VERIFY_BATCH - 1 {
        full.queue_check(&signed).unwrap();
    }
    assert!(full.queue_check(&signed).is_err());
}
