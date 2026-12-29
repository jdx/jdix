use crate::{
    Report, binary, invalid,
    paths::{self, Paths},
    threads::{self, Job},
    unsupported,
};
use jdix_core::tree::{identity, reopen_parent};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, Permissions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Component, Path, PathBuf};
#[cfg(target_os = "linux")]
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(target_os = "macos")]
mod clone;
mod context;
mod existing;
mod fontconfig;
pub(crate) mod racket;
pub(crate) use existing::{Checks, Existing, check_host};
#[cfg(test)]
pub(crate) use existing::{HOST_REFUSES, LABELED, REFUSED_BY_HOST};
pub(crate) use fontconfig::directory_time;
#[cfg(target_os = "linux")]
mod beside;
#[cfg(target_os = "linux")]
pub(crate) mod sync;

pub fn check_prefix(path: &Path) -> io::Result<()> {
    check_mode(path, |mode| mode == 0o700)
}

/// [check_prefix] for a directory that its owner may not list either.
pub(crate) fn check_pool(path: &Path) -> io::Result<()> {
    check_mode(path, |mode| [0o700, 0o300].contains(&mode))
}

fn check_mode(path: &Path, right: impl Fn(u32) -> bool) -> io::Result<()> {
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
            || (dir == path && (!owned || !right(meta.mode() & 0o777)))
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
    pub(crate) roots: std::sync::Arc<BTreeMap<String, PathBuf>>,
    pub(crate) existing: Option<Existing>,
    /// Comparisons with an existing tree, run while the walk goes on.
    pub(crate) checks: Option<Checks>,
    /// Only what this version refuses is of interest, as for [crate::refused_trees].
    pub(crate) only_refusals: bool,
    pub(crate) font_caches: fontconfig::Links,
    /// For the current object.
    pub(crate) r_work: std::sync::Arc<binary::rdb::Work>,
    #[cfg(target_os = "linux")]
    writes: sync::Writes,
    #[cfg(target_os = "macos")]
    pending: Vec<std::path::PathBuf>,
    // The last full batch of [Self::pending], still being verified.
    #[cfg(target_os = "macos")]
    verifying: Option<binary::Verifying>,
    #[cfg(target_os = "macos")]
    pub(super) scratch: bool,
    // A private directory for signing copies: the relocation output.
    #[cfg(target_os = "macos")]
    pub(crate) stage: std::path::PathBuf,
    // A durable file was synced and still needs a device cache flush.
    #[cfg(target_os = "macos")]
    flush: bool,
    // The current object's directories to clone whole.
    #[cfg(target_os = "macos")]
    unchanged: clone::Unchanged,
    // Set once the filesystem refuses to clone a directory.
    #[cfg(target_os = "macos")]
    no_tree_clone: bool,
    // Set once the filesystem refuses to clone, so unchanged files are not
    // compared against their input again.
    #[cfg(target_os = "linux")]
    no_clone: std::sync::Arc<std::sync::atomic::AtomicBool>,
    // What the copies of files beside the walk return.
    #[cfg(target_os = "linux")]
    beside: beside::Beside,
    // Hard-link unchanged read-only inputs that cannot be cloned.
    #[cfg(target_os = "linux")]
    pub(crate) link: bool,
    // The store paths whose files may be linked, if any may.
    #[cfg(target_os = "linux")]
    pub(crate) linkable: Option<std::collections::HashSet<String>>,
}

impl CopyState {
    /// Start a copy into `output`, the directory that will hold every
    /// tree, before anything is written to it.
    #[cfg(target_os = "linux")]
    pub(crate) fn begin(&mut self, output: &Path) -> io::Result<()> {
        self.writes.begin(output)
    }

    // Strict verification spans directories, independent of signing groups.
    // A full batch is verified while the copy continues, and its result is
    // taken before the next batch starts or the copy finishes.
    #[cfg(target_os = "macos")]
    fn queue_check(&mut self, path: &Path) -> io::Result<()> {
        self.pending.push(path.to_owned());
        if self.pending.len() == VERIFY_BATCH {
            self.checked()?;
            self.verifying = Some(binary::Verifying::start(&self.pending, &self.stage)?);
            self.pending.clear();
        }
        Ok(())
    }

    /// The result of the batch [Self::queue_check] is verifying, if any.
    #[cfg(target_os = "macos")]
    fn checked(&mut self) -> io::Result<()> {
        match self.verifying.take() {
            Some(verifying) => verifying.wait(),
            None => Ok(()),
        }
    }

    /// Whether what follows is [Existing::skipped].
    fn skip(&mut self, skipped: bool) {
        if let Some(existing) = &mut self.existing {
            existing.skipped = skipped;
        }
    }

    /// The result of a comparison with an existing tree. Unless it is an error, the walk
    /// goes on.
    fn compared(&mut self, result: io::Result<()>) -> io::Result<()> {
        match &mut self.checks {
            Some(checks) => checks.compared(result),
            None => result,
        }
    }

    /// Compare the existing file at `output` with `data`, on the threads of
    /// [Self::checks] when there are any.
    fn compare(
        &mut self,
        existing: Existing,
        input: &Path,
        output: &Path,
        executable: bool,
        data: Vec<u8>,
    ) -> io::Result<Copied> {
        let copied = Copied::file(executable, &data);
        let mode = sealed_mode(executable);
        match &mut self.checks {
            Some(checks) => checks.file(existing, input, output, mode, data)?,
            None => existing.file(input, output, mode, &data)?,
        }
        Ok(copied)
    }

    /// Compare the existing file at `output` with `data`, in which relocation
    /// recorded checksums again, or with the one other form that jdix 1.2 and
    /// 1.3 wrote: the same bytes with every one of those fields as it was,
    /// signed alike. Returns the digest of the form that is there.
    fn compare_checksums(
        &mut self,
        existing: Existing,
        input: &Path,
        output: &Path,
        executable: bool,
        mut data: Vec<u8>,
        rewritten: binary::Rewritten,
    ) -> io::Result<Copied> {
        let mode = sealed_mode(executable);
        // The bytes decide the digest, so this does not wait in the queue.
        let at = self.checks.as_mut().map(Checks::reserve);
        let compare = |data: &[u8]| -> io::Result<io::Result<Copied>> {
            let signed = match rewritten.sign {
                true => Some(signed(input, output, data)?),
                false => None,
            };
            let expected = signed.as_deref().unwrap_or(data);
            let compared = existing.file(input, output, mode, expected);
            Ok(compared.map(|()| Copied::file(executable, expected)))
        };
        let error = match compare(&data)? {
            Ok(copied) => return Ok(copied),
            Err(error) => error,
        };
        for checksum in &rewritten.checksums {
            checksum.undo(&mut data);
        }
        if let Ok(copied) = compare(&data)? {
            return Ok(copied);
        }
        // Report it in walk order with the queued comparisons.
        let stop = match (at, &self.checks) {
            (Some(at), Some(checks)) => checks.fail(at, error),
            _ => Some(error),
        };
        stop.map_or_else(|| Ok(Copied::file(executable, &data)), Err)
    }

    fn finish_file(
        &mut self,
        input: &Path,
        output: &Path,
        mut data: Vec<u8>,
        executable: bool,
        rewritten: binary::Rewritten,
    ) -> io::Result<Copied> {
        let binary::Rewritten { sign, words, .. } = rewritten;
        // Cheap: a mount ID and a shared label.
        if let Some(existing) = self.existing.clone() {
            if !rewritten.checksums.is_empty() {
                self.report.macho_files_signed += usize::from(sign);
                return self
                    .compare_checksums(existing, input, output, executable, data, rewritten);
            }
            if sign {
                let name = output
                    .file_name()
                    .ok_or_else(|| invalid("expected a named Mach-O image"))?;
                self.report.macho_files_signed += 1;
                #[cfg(target_os = "macos")]
                if binary::sign_in_place(input, &mut data)? {
                    return self.compare(existing, input, output, executable, data);
                }
                #[cfg(target_os = "macos")]
                if let Some(staged) = binary::Staged::prepare(input, name, &data)? {
                    // Compared after the group is signed, in this place in
                    // walk order.
                    let at = self.checks.as_mut().map(Checks::reserve);
                    return Ok(Copied::Reused(Box::new(Reused {
                        staged,
                        input: input.to_owned(),
                        output: output.to_owned(),
                        executable,
                        at,
                    })));
                }
                data = binary::signed_copy(input, name, &data)?;
            }
            return self.compare(existing, input, output, executable, data);
        } else {
            // Signing rewrites the file. [seal] removes write access once the
            // entire relocation has been checked.
            let mode = if executable { 0o755 } else { 0o644 };
            // An image signed in place is written once, already signed.
            #[cfg(target_os = "macos")]
            let signed = sign && binary::sign_in_place(input, &mut data)?;
            #[cfg(not(target_os = "macos"))]
            let signed = false;
            let codesign = sign && !signed;
            let cloned = match sign {
                false => self.clone_unchanged(input, output, &data)?,
                true => None,
            };
            #[cfg(target_os = "linux")]
            let cloned = match cloned {
                // A refused clone: remove the empty file it left.
                Some((file, false)) if self.link => {
                    drop(file);
                    fs::remove_file(output)?;
                    if self.link_unchanged(input, output, &data, executable)? {
                        return Ok(Copied::file(executable, &data));
                    }
                    None
                }
                // Without reflinks the contents were not compared yet.
                None if !sign && self.link && self.no_clone.load(Relaxed) => {
                    if self.link_unchanged(input, output, &data, executable)? {
                        return Ok(Copied::file(executable, &data));
                    }
                    None
                }
                cloned => cloned,
            };
            let (mut file, filled) = match cloned {
                Some(created) => created,
                None => (File::create_new(output)?, false),
            };
            if !filled {
                file.write_all(&data)?;
            }
            if words {
                let time = Duration::from_secs(binary::RENAMED_MTIME.into());
                file.set_modified(UNIX_EPOCH + time)?;
            }
            file.set_permissions(Permissions::from_mode(mode))?;
            #[cfg(target_os = "linux")]
            self.writes.sync(file)?;
            #[cfg(not(target_os = "linux"))]
            self.sync_file(file)?;
            #[cfg(target_os = "macos")]
            if signed {
                self.report.macho_files_signed += 1;
                self.queue_check(output)?;
            }
            if codesign {
                drop(data);
                self.report.macho_files_signed += 1;
                #[cfg(target_os = "macos")]
                if self.scratch
                    && let Some(image) = binary::Unsigned::prepare(input, output)?
                {
                    return Ok(Copied::Image(image, executable));
                }
                #[cfg(target_os = "macos")]
                let stage = &self.stage;
                #[cfg(not(target_os = "macos"))]
                let stage = Path::new("");
                data = binary::sign(input, output, stage)?;
                #[cfg(target_os = "macos")]
                self.queue_check(output)?;
            }
        }
        Ok(Copied::file(executable, &data))
    }

    /// Share the input's blocks when relocation left a file's bytes as they
    /// were: FICLONE on Linux (btrfs, XFS and others with reflinks) and
    /// clonefile on macOS (APFS). The output is a new inode with its own
    /// mode, so a later change to either file never reaches the other.
    /// Returns the created output and whether it already holds `data`, or
    /// None to write it. Without clone support this costs one failed call.
    #[cfg(target_os = "linux")]
    fn clone_unchanged(
        &mut self,
        input: &Path,
        output: &Path,
        data: &[u8],
    ) -> io::Result<Option<(File, bool)>> {
        use rustix::io::Errno;
        if self.no_clone.load(Relaxed) || !same_contents(input, data)? {
            return Ok(None);
        }
        let file = File::create_new(output)?;
        match rustix::fs::ioctl_ficlone(&file, File::open(input)?) {
            Ok(()) => {
                count_clone();
                return Ok(Some((file, true)));
            }
            // The output filesystem has no reflinks.
            Err(Errno::OPNOTSUPP | Errno::NOTTY | Errno::NOSYS) => {
                self.no_clone.store(true, Relaxed);
            }
            // This file only: an input on another filesystem, or one the
            // filesystem cannot share.
            Err(Errno::XDEV | Errno::INVAL | Errno::PERM | Errno::ACCESS | Errno::TXTBSY) => {}
            Err(e) => return Err(e.into()),
        }
        // A refused clone leaves the new file empty. Write it in full.
        if file.metadata()?.len() != 0 {
            file.set_len(0)?;
        }
        Ok(Some((file, false)))
    }

    /// Hard-link an unchanged input instead of copying it, for a caller
    /// that owns the input store and the prefix and has opted in. Only a
    /// regular input this user owns, already in its final read-only mode
    /// and holding exactly `data`, is linked. Any refusal, such as another
    /// filesystem or too many links, leaves `output` absent for a copy.
    /// An input replaced between the check and the link is an error.
    /// Returns whether `output` is now a link.
    #[cfg(target_os = "linux")]
    fn link_unchanged(
        &mut self,
        input: &Path,
        output: &Path,
        data: &[u8],
        executable: bool,
    ) -> io::Result<bool> {
        use rustix::fs::{AtFlags, CWD, Mode, OFlags, fstat, linkat, open};
        let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
        let Ok(fd) = open(input, flags, Mode::empty()) else {
            return Ok(false);
        };
        let stat = fstat(&fd)?;
        if rustix::fs::FileType::from_raw_mode(stat.st_mode) != rustix::fs::FileType::RegularFile
            || stat.st_uid != rustix::process::geteuid().as_raw()
            || stat.st_mode & 0o7777 != sealed_mode(executable)
        {
            return Ok(false);
        }
        let mut file = File::from(fd);
        if !same_file_contents(&mut file, data)? {
            return Ok(false);
        }
        if linkat(CWD, input, CWD, output, AtFlags::empty()).is_err() {
            return Ok(false);
        }
        let linked = output.symlink_metadata()?;
        if (linked.dev(), linked.ino()) != (stat.st_dev, stat.st_ino) {
            fs::remove_file(output)?;
            return Err(invalid("linked input changed during relocation"));
        }
        self.writes.created();
        count_link();
        Ok(true)
    }

    #[cfg(target_os = "macos")]
    fn clone_unchanged(
        &mut self,
        input: &Path,
        output: &Path,
        data: &[u8],
    ) -> io::Result<Option<(File, bool)>> {
        // clonefile and copyfile carry the input's flags and extended
        // attributes, which a written file never has. Clone only a plain input.
        if !plain_file(&File::open(input)?) || !same_contents(input, data)? {
            return Ok(None);
        }
        // std::fs::copy tries fclonefileat first and copies otherwise. Either
        // way the output holds the input's bytes. It would replace an
        // existing file, which a fresh relocation tree never has.
        if output.symlink_metadata().is_ok() {
            return Err(io::Error::from(ErrorKind::AlreadyExists));
        }
        // Remove a copy that cannot be used, then write the bytes instead.
        let discard = || match fs::remove_file(output) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
            _ => Ok(None),
        };
        if fs::copy(input, output).is_err() {
            return discard();
        }
        // The clone keeps the input's mode. Changing the mode and syncing need
        // no write access, but a mode without owner read cannot be reopened.
        let Ok((file, len)) = File::open(output).and_then(|file| {
            let len = file.metadata()?.len();
            Ok((file, len))
        }) else {
            return discard();
        };
        if len != data.len() as u64 {
            return Err(invalid("cloned file changed during relocation"));
        }
        // An output that carries metadata or cannot be inspected is written
        // from the bytes instead.
        if !plain_file(&file) {
            drop(file);
            return discard();
        }
        count_clone();
        Ok(Some((file, true)))
    }

    // Other Unix systems write every file.
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn clone_unchanged(
        &mut self,
        _: &Path,
        _: &Path,
        _: &[u8],
    ) -> io::Result<Option<(File, bool)>> {
        Ok(None)
    }

    /// Clone `input` whole if the scan found relocation leaves it
    /// unchanged, returning its digest. See [clone].
    #[cfg(target_os = "macos")]
    fn clone_unchanged_entry(&mut self, input: &Path, output: &Path) -> io::Result<Option<Copied>> {
        let Some((digest, identity)) = self.unchanged.remove(input) else {
            return Ok(None);
        };
        if clone::entry(input, output, identity)? {
            self.created();
            return Ok(Some(Copied::Ready(digest)));
        }
        // Copy every remaining entry instead.
        self.no_tree_clone = true;
        self.unchanged.clear();
        Ok(None)
    }

    /// Relocate a file too large to read whole, holding only a chunk of it,
    /// a table or an archive member at a time. A format whose strings only a
    /// walk of the whole file delimits, or that needs signing again, is
    /// refused if relocation would change it.
    fn stream_file(
        &mut self,
        input: &Path,
        output: &Path,
        paths: &Paths,
        executable: bool,
        terminfo: bool,
        (mut reader, size): (io::Take<File>, u64),
    ) -> io::Result<Copied> {
        use std::os::unix::fs::FileExt;
        // Enough to tell a universal file from a Java class, and to find
        // CPython bytecode, whose strings only the whole-file walk delimits.
        let mut head = [0; HEAD];
        reader.get_ref().read_exact_at(&mut head, 0)?;
        let limit = input_limit() >> 20;
        let too_large =
            |kind: &str| unsupported(format!("{kind} exceeds the {limit} MiB file limit"));
        if binary::python_bytecode(&head)
            || paths.renames_store() && binary::trusted_python_bytecode(&head)
        {
            return Err(too_large("CPython bytecode"));
        }
        // Renaming the store directory refuses an image before it copies it.
        if paths.renames_store() && binary::is_macho(&head) {
            return Err(too_large("Mach-O image"));
        }
        // A dump's strings and instructions need the whole-file walk, which
        // reads zsh's tokens back as text and keeps instructions. The
        // stream sees only literal references, so look for tokenized ones.
        let wordcode = binary::zsh::is_wordcode(&head);
        if wordcode
            && binary::zsh::tokenized_reference(size, |at, buffer| {
                reader.get_ref().read_exact_at(buffer, at)
            })?
        {
            return Err(too_large("zsh wordcode with store references"));
        }
        // From the original bytes, which the rename could make look like one.
        let archive = binary::checksummed_archive(size, |at, buffer| {
            reader.get_ref().read_exact_at(buffer, at)
        })?;
        if !paths.renames_store() && binary::is_archive(&head) {
            binary::check_large_archive(reader.get_ref(), size, || {
                paths::first_reference(size, |at, buffer| {
                    reader.get_ref().read_exact_at(buffer, at)
                })
            })?;
        }
        if !paths.renames_store() {
            binary::check_large_strings(reader.get_ref(), size, paths)?;
        }
        let mut hash = file_digest(executable);
        let (renamed, file) = match &self.existing {
            Some(existing) => {
                let mode = sealed_mode(executable);
                let compared =
                    existing
                        .compare(input, output, mode, size)
                        .and_then(|mut compare| {
                            let renamed =
                                rename_stream(&mut reader, &mut compare, &mut hash, paths)?;
                            Ok((renamed, compare.finish()?))
                        });
                match compared {
                    Ok(compared) => compared,
                    // The checks below need the whole result, which isn't there.
                    Err(error) => {
                        self.compared(Err(error))?;
                        return Ok(Copied::Ready(hash.finalize().into()));
                    }
                }
            }
            None => {
                let mut options = File::options();
                let mut file = options
                    .read(true)
                    .write(true)
                    .create_new(true)
                    .open(output)?;
                let renamed = rename_stream(&mut reader, &mut file, &mut hash, paths)?;
                (renamed, file)
            }
        };
        if renamed.len != size {
            return Err(invalid("file size changed during relocation"));
        }
        if renamed.words {
            return Err(unsupported(format!(
                "shell script that names the store directory exceeds the {} MiB file limit",
                input_limit() >> 20
            )));
        }
        if renamed.changed {
            if let Some(kind) = archive {
                return Err(binary::stale_archive(kind));
            }
            if wordcode {
                return Err(too_large("zsh wordcode with store references"));
            }
            if !paths.renames_store() {
                if binary::is_macho(&head) {
                    return Err(too_large("Mach-O image with store references"));
                }
                if terminfo && crate::terminfo::is_record(input, &head) {
                    return Err(too_large("terminfo record with store references"));
                }
                binary::check_large(&file, size, &head, renamed.text)?;
            }
            // Its CRC-32s and its signature would have to be recorded again.
            // Only an unsigned archive that names the store just in its stub
            // has none to update, and PHP refuses to open an unsigned one
            // unless told otherwise, so the stream does not track positions.
            if binary::phar::is_archive(size, |at, buffer| {
                std::os::unix::fs::FileExt::read_exact_at(reader.get_ref(), buffer, at)
            })? {
                return Err(unsupported(format!(
                    "PHP archive with store references exceeds the {} MiB file limit",
                    input_limit() >> 20
                )));
            }
            binary::count_renamed(&renamed.head, || renamed.text, &mut self.report)?;
        }
        if self.existing.is_none() {
            let mode = if executable { 0o755 } else { 0o644 };
            file.set_permissions(Permissions::from_mode(mode))?;
            #[cfg(target_os = "linux")]
            self.writes.sync(file)?;
            #[cfg(not(target_os = "linux"))]
            self.sync_file(file)?;
        }
        Ok(Copied::Ready(hash.finalize().into()))
    }

    // On macOS both File::sync_all and File::sync_data request F_FULLFSYNC,
    // which flushes the whole device cache. Doing that per file dominated
    // warm reinstalls. Hand each file to the device here and flush its cache
    // once in [Self::finish]. Scratch never survives a restart as usable
    // state and needs no flush at all. Still surface writeback errors and
    // close the file before signing.
    #[cfg(target_os = "macos")]
    fn sync_file(&mut self, file: File) -> io::Result<()> {
        self.flush |= !self.scratch;
        Ok(rustix::io::retry_on_intr(|| rustix::fs::fsync(&file))?)
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn sync_file(&mut self, file: File) -> io::Result<()> {
        file.sync_all()
    }

    /// Note a directory or symbolic link created in a durable copy. Neither
    /// is synced, so only the device cache flush on macOS, or the one sync
    /// on Linux, in [Self::finish] makes it, and the mode sealing gives it,
    /// durable. A copy of only directories and links still needs that.
    fn created(&mut self) {
        #[cfg(target_os = "macos")]
        {
            self.flush |= !self.scratch;
        }
        #[cfg(target_os = "linux")]
        self.writes.created();
    }

    /// Wait until every file so far is copied and synced. The failure of one
    /// precedes `copied`'s own error, which the walk met later.
    #[cfg(target_os = "linux")]
    pub(crate) fn synced<T>(&mut self, paths: &Paths, copied: io::Result<T>) -> io::Result<T> {
        let failed = self.writes.failed();
        self.settle(paths, failed)?;
        copied
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) fn synced<T>(&mut self, _: &Paths, copied: io::Result<T>) -> io::Result<T> {
        copied
    }

    /// Name the object at `input` in the errors of its files.
    #[cfg(target_os = "linux")]
    pub(crate) fn object(&mut self, input: &Path) {
        self.writes.object(input);
        self.beside.object(input);
    }

    /// Complete the copy into `output`, the directory holding every tree.
    /// `then` runs on the completed copy before the one device cache flush
    /// on macOS, or the one sync on Linux, so what it changes, such as
    /// sealed modes and cleared ACLs, is as durable as the copy.
    pub(crate) fn finish(
        self,
        output: &Path,
        then: impl FnOnce(&Report) -> io::Result<()>,
    ) -> io::Result<Report> {
        #[cfg(target_os = "macos")]
        {
            if let Some(verifying) = self.verifying {
                verifying.wait()?;
            }
            if !self.pending.is_empty() {
                binary::verify(&self.pending, &self.stage)?;
            }
        }
        then(&self.report)?;
        #[cfg(target_os = "linux")]
        self.writes.finish()?;
        #[cfg(target_os = "macos")]
        if self.flush {
            flush_device(output)?;
        }
        #[cfg(not(target_os = "macos"))]
        let _ = output;
        Ok(self.report)
    }
}

/// Persist the device's volatile write cache. F_FULLFSYNC on any descriptor
/// asks the device to flush all of it, so one request after the per-file
/// syncs covers every file already handed to the device.
#[cfg(target_os = "macos")]
pub(crate) fn flush_device(dir: &Path) -> io::Result<()> {
    #[cfg(test)]
    {
        DEVICE_FLUSHES.with(|n| n.set(n.get() + 1));
        SEALED_UNFLUSHED.with(|n| n.set(0));
        if SKIP_SYNC.with(|skip| skip.get()) {
            return Ok(());
        }
    }
    let dir = File::open(dir)?;
    Ok(rustix::io::retry_on_intr(|| {
        rustix::fs::fcntl_fullfsync(&dir)
    })?)
}

#[cfg(all(test, target_os = "macos"))]
thread_local! {
    pub(crate) static DEVICE_FLUSHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    // Entries sealed since the last device cache flush.
    pub(crate) static SEALED_UNFLUSHED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// What a copy returns for the digest of an entry.
pub(crate) enum Copied {
    Ready([u8; 32]),
    /// A file whose copy may still run, on another thread.
    #[cfg(target_os = "linux")]
    Later(std::sync::Arc<std::sync::OnceLock<[u8; 32]>>),
    /// A directory with such files.
    #[cfg(target_os = "linux")]
    Directory(Vec<(OsString, Copied)>),
    #[cfg(target_os = "macos")]
    Image(binary::Unsigned, bool),
    #[cfg(target_os = "macos")]
    Reused(Box<Reused>),
}

/// An existing image to compare once a private copy of the expected bytes
/// is signed.
#[cfg(target_os = "macos")]
pub(crate) struct Reused {
    staged: binary::Staged,
    input: std::path::PathBuf,
    output: std::path::PathBuf,
    executable: bool,
    /// Its number in walk order among the comparisons of [CopyState::checks].
    at: Option<usize>,
}

impl Copied {
    fn file(executable: bool, bytes: &[u8]) -> Self {
        Self::Ready(
            file_digest(executable)
                .chain_update(bytes)
                .finalize()
                .into(),
        )
    }

    /// The digest, once [CopyState::synced] has returned.
    pub(crate) fn digest(self) -> io::Result<[u8; 32]> {
        match self {
            Self::Ready(hash) => Ok(hash),
            #[cfg(target_os = "linux")]
            Self::Later(hash) => {
                (hash.get().copied()).ok_or_else(|| io::Error::other("a file was not copied"))
            }
            #[cfg(target_os = "linux")]
            Self::Directory(entries) => {
                let mut hash = DirectoryDigest::new();
                for (name, node) in entries {
                    hash.add(&name, node.digest()?);
                }
                Ok(hash.finish())
            }
            #[cfg(target_os = "macos")]
            Self::Image(..) | Self::Reused(_) => Err(invalid("unsigned Mach-O in relocated tree")),
        }
    }
}

// Finish siblings together before committing any of their digests. Retain
// only paths and original slice identities, reading one signed file at a time.
#[cfg(target_os = "macos")]
fn sign_images(children: &mut [Copied], state: &mut CopyState) -> io::Result<()> {
    let mut images = Vec::new();
    let mut staged = Vec::new();
    for child in children.iter() {
        match child {
            Copied::Image(image, _) => images.push(image.path.as_path()),
            Copied::Reused(reused) => staged.push(reused.staged.path()),
            Copied::Ready(_) => {}
        }
    }
    if !images.is_empty() {
        binary::Unsigned::sign(&images, &state.stage)?;
    }
    if !staged.is_empty() {
        binary::Staged::sign(&staged.iter().map(|p| p.as_path()).collect::<Vec<_>>())?;
    }
    for child in children {
        match child {
            Copied::Image(image, executable) => {
                let bytes = image.read_signed()?;
                state.queue_check(&image.path)?;
                *child = Copied::file(*executable, &bytes);
            }
            Copied::Reused(reused) => {
                let bytes = reused.staged.read_signed()?;
                let existing = state
                    .existing
                    .as_ref()
                    .ok_or_else(|| invalid("expected an existing relocation"))?;
                let mode = sealed_mode(reused.executable);
                let compared = existing.file(&reused.input, &reused.output, mode, &bytes);
                if let Err(error) = compared {
                    // Report it in walk order with the queued comparisons.
                    let stop = match (reused.at, &state.checks) {
                        (Some(at), Some(checks)) => checks.fail(at, error),
                        _ => Some(error),
                    };
                    if let Some(stop) = stop {
                        return Err(stop);
                    }
                }
                *child = Copied::file(reused.executable, &bytes);
            }
            Copied::Ready(_) => {}
        }
    }
    Ok(())
}

/// `data` signed as relocation signs the image it writes to `output`.
fn signed(input: &Path, output: &Path, data: &[u8]) -> io::Result<Vec<u8>> {
    let name = output
        .file_name()
        .ok_or_else(|| invalid("expected a named Mach-O image"))?;
    #[cfg(target_os = "macos")]
    {
        let mut signed = data.to_vec();
        if binary::sign_in_place(input, &mut signed)? {
            return Ok(signed);
        }
    }
    binary::signed_copy(input, name, data)
}

fn sealed_mode(executable: bool) -> u32 {
    if executable { 0o555 } else { 0o444 }
}

/// Give every directory of a finished object tree the modification `time`.
pub(crate) fn set_times(path: &Path, time: SystemTime) -> io::Result<()> {
    #[cfg(test)]
    step()?;
    if !path.symlink_metadata()?.is_dir() {
        return Ok(());
    }
    let paths = path
        .read_dir()?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<io::Result<Vec<_>>>()?;
    for path in paths {
        set_times(&path, time)?;
    }
    File::open(path)?.set_modified(time)
}

#[cfg(test)]
thread_local! {
    /// After how many entries [set_times] and [seal] stop, as if killed.
    pub(crate) static STEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(usize::MAX) };
}

#[cfg(test)]
fn step() -> io::Result<()> {
    let left = STEPS.get().checked_sub(1);
    STEPS.set(left.ok_or_else(|| io::Error::other("stopped"))?);
    Ok(())
}

/// Remove write access from a finished object tree: directories 0555, files
/// 0444 or 0555. Programs such as CPython otherwise write caches back into
/// it. Links are never followed. A directory is changed after its entries.
pub(crate) fn seal(path: &Path) -> io::Result<()> {
    #[cfg(test)]
    step()?;
    #[cfg(all(test, target_os = "macos"))]
    SEALED_UNFLUSHED.with(|n| n.set(n.get() + 1));
    let meta = path.symlink_metadata()?;
    #[cfg(target_os = "macos")]
    clear_acl(path)?;
    let mode = if meta.is_dir() {
        // Keep only paths: an entry holds its listing open, and that at
        // every level would cost one descriptor per level.
        let paths = path
            .read_dir()?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<io::Result<Vec<_>>>()?;
        for path in paths {
            seal(&path)?;
        }
        0o555
    } else if meta.is_file() {
        sealed_mode(meta.mode() & 0o111 != 0)
    } else {
        return Ok(());
    };
    // A hard-linked file already has its sealed mode, and its inode is
    // shared with the store.
    if meta.mode() & 0o7777 == mode {
        return Ok(());
    }
    fs::set_permissions(path, Permissions::from_mode(mode))
}

/// Remove any extended ACL from `path`, a link itself rather than its
/// target. A directory with an inheritable ACL passes its entries on to
/// every directory, file and clone created in it, and changing modes leaves
/// them. Relocation sets no ACL, and reuse refuses any, so a tree relocated
/// under such a directory could never be reused. A filesystem without ACLs
/// has none to remove.
#[cfg(target_os = "macos")]
pub(crate) fn clear_acl(path: &Path) -> io::Result<()> {
    use exacl::AclOption;

    let unsupported = |e: &io::Error| {
        e.kind() == ErrorKind::Unsupported
            || e.raw_os_error() == Some(rustix::io::Errno::NOTSUP.raw_os_error())
    };
    match exacl::getfacl(path, AclOption::SYMLINK_ACL) {
        Ok(acl) if acl.is_empty() => Ok(()),
        Ok(_) => exacl::setfacl(&[path], &[], Some(AclOption::SYMLINK_ACL)),
        Err(e) if unsupported(&e) => Ok(()),
        Err(e) => Err(e),
    }
}

/// Run `f` with `slot` holding `child`, a directory just opened inside the
/// directory `slot` holds, and no other descriptor for that directory, so a
/// recursive walk holds one descriptor whatever its depth. Afterwards
/// `slot` holds the outer directory again, reopened through `..`. After an
/// error it may still hold `child`.
pub(crate) fn within<T>(
    slot: &mut std::os::fd::OwnedFd,
    child: std::os::fd::OwnedFd,
    f: impl FnOnce(&mut std::os::fd::OwnedFd) -> io::Result<T>,
) -> io::Result<T> {
    let id = identity(&rustix::fs::fstat(&*slot)?);
    drop(std::mem::replace(slot, child));
    let result = f(slot)?;
    *slot = reopen_parent(&*slot, id)?;
    Ok(result)
}

pub fn copy(
    input: &Path,
    output: &Path,
    paths: &Paths,
    source: &str,
    state: &mut CopyState,
) -> io::Result<Copied> {
    #[cfg(target_os = "macos")]
    if state.existing.is_none()
        && !state.no_tree_clone
        && input.symlink_metadata().is_ok_and(|meta| meta.is_dir())
    {
        #[cfg(test)]
        let off = NO_TREE_CLONES.with(|off| off.get());
        #[cfg(not(test))]
        let off = false;
        if !off {
            state.unchanged = clone::scan(input, paths, source, &state.roots);
        }
    }
    let node = copy_node(input, output, paths, source, state, 0);
    #[cfg(target_os = "macos")]
    state.unchanged.clear();
    let node = node?;
    // A file can also be the root of a store object.
    #[cfg(target_os = "macos")]
    let node = {
        let mut nodes = [node];
        sign_images(&mut nodes, state)?;
        let [node] = nodes;
        node
    };
    Ok(node)
}

// A node's digest commits to its type and payload. Directories contain a
// sorted sequence of length-prefixed raw names and fixed-width child digests.
// `source` is the object's declared store path, independent of where its
// unrelocated tree happens to be.
fn copy_node(
    input: &Path,
    output: &Path,
    paths: &Paths,
    source: &str,
    state: &mut CopyState,
    depth: usize,
) -> io::Result<Copied> {
    if depth > 256 {
        return Err(unsupported("tree is too deep"));
    }
    let meta = input.symlink_metadata()?;
    // The number of the first file copied after what the walk does here.
    #[cfg(target_os = "linux")]
    let at = state.writes.next();
    if meta.is_dir() {
        // A directory relocation leaves unchanged, cloned with its entries
        // in their sealed modes.
        #[cfg(target_os = "macos")]
        if let Some(copied) = state.clone_unchanged_entry(input, output)? {
            return Ok(copied);
        }
        let mut skipped = false;
        if let Some(existing) = &state.existing {
            let compared = existing.directory(output);
            skipped = existing.skipped;
            let failed = |e: &io::Error| e.kind() != io::ErrorKind::Unsupported;
            let skip = compared.as_ref().is_err_and(failed);
            state.compared(compared)?;
            state.skip(skipped || skip);
        } else {
            fs::create_dir(output)?;
            // Creation modes are filtered through the caller's umask.
            fs::set_permissions(output, Permissions::from_mode(0o700))?;
            #[cfg(target_os = "linux")]
            state.writes.created_dir(output);
            #[cfg(not(target_os = "linux"))]
            state.created();
        }
        let names = directory_names(input)?;
        let changes = name_changes(input, &names, depth, paths, source);
        #[cfg(target_os = "linux")]
        state.walked(paths, at, input);
        let (mut renames, fonts, added) =
            changes.map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", input.display())))?;
        state.font_caches.renamed(&fonts);
        renames.extend(fonts);
        let renames = &renames;
        let copied = copy_directory(
            input,
            output,
            depth,
            names,
            state,
            (renames, added),
            |name, state| {
                copy_node(
                    &input.join(name),
                    &output.join(copied_name(renames, name)),
                    paths,
                    source,
                    state,
                    depth + 1,
                )
            },
        );
        state.skip(skipped);
        copied
    } else if meta.is_symlink() {
        let link = || {
            check_linked_python_cache(input, depth, paths, source, &state.roots)?;
            check_linked_package(input, depth, paths, source, &state.roots)?;
            let old = fs::read_link(input)?;
            context::check_link(&old, paths, &state.roots)?;
            let new = fontconfig::link(input, &old, paths)?;
            let target = paths.link_at(input, new.as_deref().unwrap_or(&old), depth)?;
            Ok((old, new.is_none(), target))
        };
        let link: io::Result<_> = link();
        #[cfg(target_os = "linux")]
        state.walked(paths, at, input);
        let (old, kept, target) =
            link.map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", input.display())))?;
        if kept {
            state.font_caches.kept(input, &old);
        }
        if let Some(existing) = &state.existing {
            let compared = existing.link(output, &target);
            state.compared(compared)?;
        } else {
            symlink(&target, output)?;
            state.created();
        }
        state.report.links_changed += usize::from(old != target);
        Ok(Copied::Ready(link_digest(&target)))
    } else if meta.is_file() {
        #[cfg(target_os = "macos")]
        if let Some(copied) = state.clone_unchanged_entry(input, output)? {
            return Ok(copied);
        }
        let executable = meta.mode() & 0o111 != 0;
        let limit = input_limit();
        if meta.len() > limit {
            let most = match paths.renames_store() {
                true => u64::MAX,
                false => STREAM_LIMIT,
            };
            let opened = open_file(input, most)?;
            let copied = state.stream_file(
                input,
                output,
                paths,
                executable,
                !executable && depth == 4,
                opened,
            );
            #[cfg(target_os = "linux")]
            state.walked(paths, at, input);
            return copied
                .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", input.display())));
        }
        let file = FileCopy {
            input,
            output,
            paths,
            source,
            depth,
            executable,
        };
        #[cfg(target_os = "linux")]
        if state.writes.beside() {
            return state.copy_beside(file, meta.len());
        }
        file.run(state)
    } else {
        Err(invalid("unexpected special file in extracted tree"))
    }
}

/// The copy of one file that is read whole.
struct FileCopy<'a> {
    input: &'a Path,
    output: &'a Path,
    paths: &'a Paths,
    source: &'a str,
    depth: usize,
    executable: bool,
}

impl FileCopy<'_> {
    /// Reads and writes nothing else of the output, so copies can run in any
    /// order and beside each other.
    fn run(self, state: &mut CopyState) -> io::Result<Copied> {
        let Self {
            input,
            output,
            paths,
            source,
            depth,
            executable,
        } = self;
        let limit = input_limit();
        // Every format's checks run on a file read whole. Avoid unbounded
        // allocations for a larger one, whose checks fewer formats have.
        let mut data = read_file(input, limit)?;
        let terminfo = !executable && depth == 4 && crate::terminfo::candidate(input, &data);
        let rewritten = if terminfo && paths.renames_store() {
            // Renaming the store directory keeps every length, so terminfo
            // records need none of their prefix-mode checks. The candidate
            // check reads only two bytes, which can start a tar header.
            binary::archive_in(&data).and_then(|archive| {
                let changed = paths.rewrite(&mut data)?;
                if let (true, Some(kind)) = (changed, archive) {
                    return Err(binary::stale_archive(kind));
                }
                state.report.terminfo_files_changed += usize::from(changed);
                Ok(binary::Rewritten::default())
            })
        } else if terminfo {
            crate::terminfo::rewrite(input, &mut data, paths, source).map(|()| {
                state.report.terminfo_files_changed += 1;
                binary::Rewritten::default()
            })
        } else {
            // An earlier result decides how R's databases are compressed.
            let existing = state.existing.as_ref().filter(|there| !there.skipped);
            let existing = existing.map(|_| output);
            let work = (existing, Some(&*state.r_work));
            let report = &mut state.report;
            rewrite_whole(input, &mut data, depth, paths, source, report, work).and_then(
                |rewritten| {
                    // The folder of a package that is an object itself is the store.
                    if rewritten.package && depth > 0 {
                        check_package_folder(input)?;
                    }
                    Object::new(input, depth, paths, source, &state.roots)?.check_cache(&data)?;
                    Ok(rewritten)
                },
            )
        }
        .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", input.display())))?;
        state.finish_file(input, output, data, executable, rewritten)
    }
}

/// Rewrite `data`, the whole file at `input` in the object `source`. For the
/// databases of R and for Bazel, with an earlier result to verify, and what was
/// done for the package so far.
fn rewrite_whole(
    input: &Path,
    data: &mut Vec<u8>,
    depth: usize,
    paths: &Paths,
    source: &str,
    report: &mut Report,
    (existing, work): (Option<&Path>, Option<&binary::rdb::Work>),
) -> io::Result<binary::Rewritten> {
    if let Some(index) = r_index(input, depth)? {
        let existing = existing.and_then(|path| {
            let meta = path.symlink_metadata().ok()?;
            let same = meta.is_file() && meta.len() == data.len() as u64;
            same.then(|| read_file(path, meta.len()).ok()).flatten()
        });
        let existing = existing.as_deref();
        // A file made for it can be both. The change would leave the archive's checksums.
        let archive = binary::archive_in(data)?;
        if let Some(changed) = binary::rdb::rewrite(data, &index, source, paths, existing, work)? {
            if let (true, Some(kind)) = (changed, archive) {
                return Err(binary::stale_archive(kind));
            }
            report.archives_changed += usize::from(changed);
            return Ok(binary::Rewritten::changed(changed));
        }
    }
    // What is beside an object that is a file itself belongs to other objects.
    if depth > 0 && !paths.renames_store() && binary::wrapbuddy::rewrite(input, data, paths)? {
        return Ok(binary::Rewritten::changed(true));
    }
    if depth == 3
        && !paths.renames_store()
        && binary::wrapbuddy::rewrite_stub(input, source, data, paths)?
    {
        return Ok(binary::Rewritten::changed(true));
    }
    if !paths.renames_store() {
        let existing = || {
            let path = existing?;
            let whole = path.symlink_metadata().ok()?.is_file();
            whole.then(|| read_file(path, input_limit()).ok()).flatten()
        };
        if let Some(program) = binary::bazel::rewrite(data, paths, report, existing)? {
            *data = program;
            return Ok(binary::Rewritten::changed(true));
        }
    }
    let mut rewritten = binary::rewrite_file(data, paths, report, || {
        cache_source(input, depth, paths)?
            .map(|py| read_file(&py, input_limit()))
            .transpose()
    })?;
    if crate::purity::accept_canonical(input, data, depth, paths) && !rewritten.changed {
        report.text_files_changed += 1;
        rewritten.changed = true;
    }
    Ok(rewritten)
}

/// The index of the lazy-load database of R at `input`, from the `.rdx` file
/// beside it. `None` for any other file.
fn r_index(input: &Path, depth: usize) -> io::Result<Option<binary::rdb::Index>> {
    // What is beside an object that is a file itself belongs to other objects.
    if depth == 0 || input.extension() != Some("rdb".as_ref()) {
        return Ok(None);
    }
    let index = input.with_extension("rdx");
    match index.symlink_metadata() {
        Ok(meta) if meta.is_file() => {
            let file = io::BufReader::new(File::open(&index)?);
            Ok(Some(binary::rdb::Index::read(file)))
        }
        // Not followed, since it can lead out of the store.
        Ok(meta) if meta.is_symlink() => Ok(Some(binary::rdb::Index::Unknown)),
        Ok(_) => Ok(None),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Refuse the changed NuGet package at `input` in a folder that NuGet unpacked
/// it to. The files there with the hash of the package would no longer fit.
fn check_package_folder(input: &Path) -> io::Result<()> {
    let folder = input.parent().ok_or_else(|| invalid("invalid path"))?;
    for entry in fs::read_dir(folder)? {
        let mut name = entry?.file_name().into_encoded_bytes();
        name.make_ascii_lowercase();
        if name.ends_with(b".nupkg.sha512") || name == b".nupkg.metadata" {
            return Err(crate::unsupported(
                "store reference in an unpacked NuGet package with a recorded hash",
            ));
        }
    }
    Ok(())
}

/// [check_package_folder] for a link to a package that changes in its own
/// folder. The recorded hash is beside the link.
fn check_linked_package(
    link: &Path,
    depth: usize,
    paths: &Paths,
    source: &str,
    roots: &BTreeMap<String, PathBuf>,
) -> io::Result<()> {
    let is_package = |path: &Path| {
        path.extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("nupkg"))
    };
    // Renaming the store refuses to change a package.
    if depth == 0 || paths.renames_store() || !is_package(link) {
        return Ok(());
    }
    let Err(refused) = check_package_folder(link) else {
        return Ok(());
    };
    let object = Object::new(link, depth, paths, source, roots)?;
    let package = match object.follow(object.at) {
        Ok(Some(package)) => package,
        Ok(None) => return Ok(()),
        // Nothing outside the store changes. Anywhere else it isn't known.
        Err(e) if e.kind() == ErrorKind::Unsupported => {
            let outside = paths.leaves_store(&fs::read_link(link)?, depth);
            return if outside { Ok(()) } else { Err(refused) };
        }
        Err(e) => return Err(e),
    };
    let meta = package.symlink_metadata()?;
    // The copy of a larger archive refuses to change it.
    if meta.is_file() && meta.len() > input_limit() {
        return Ok(());
    }
    if meta.is_file() && !paths.rewrite(&mut read_file(&package, input_limit())?)? {
        return Ok(());
    }
    Err(refused)
}

// CPython reaches a cache through a link at its name or a linked
// `__pycache__` directory, but the linked files are relocated under their
// own names and keep their recorded hashes, and copied sources get new
// mtimes. In prefix mode, follow the link to its end, `D/<dir'>/__pycache__`,
// and accept it only when the source that CPython reads for each cache there,
// `E/<dir>/<stem>.py`, is absent or ends where `D/<dir'>/<stem>.py` does: that
// pair is relocated together. Refuse any other linked `__pycache__`. Where
// environments share a package directory, each cache is a link of its own:
// accept it when it ends at a cache of the same name in a `__pycache__` under
// the same rule for its one source, and otherwise only when relocation leaves
// its source alone. Renaming the store directory keeps every name, and a cache
// it changes records its source's new hash, so a link there reaches a
// consistent cache, unless the cache keeps a word that its source does not.
fn check_linked_python_cache(
    link: &Path,
    depth: usize,
    paths: &Paths,
    source: &str,
    roots: &BTreeMap<String, PathBuf>,
) -> io::Result<()> {
    if paths.renames_store() {
        return Object::new(link, depth, paths, source, roots)?.check_link();
    }
    if depth >= 1 && link.file_name() == Some("__pycache__".as_ref()) {
        return check_linked_pycache_dir(link, depth, paths, source, roots);
    }
    if linked_cache_keeps_source(link, depth, paths, source, roots)? {
        return Ok(());
    }
    if let Some(source) = python_source(link, depth)?
        && paths.rewrite(&mut read_file(&source, input_limit())?)?
    {
        return Err(unsupported(
            "linked CPython cache whose source is relocated",
        ));
    }
    Ok(())
}

/// Whether the link at `E/<dir>/__pycache__/<name>.pyc` ends at a cache of
/// that name in `D/<dir'>/__pycache__`, and its source is absent or ends where
/// `D/<dir'>/<stem>.py` does: CPython then reads the pair of `D`, which is
/// relocated together.
fn linked_cache_keeps_source(
    link: &Path,
    depth: usize,
    paths: &Paths,
    source: &str,
    roots: &BTreeMap<String, PathBuf>,
) -> io::Result<bool> {
    let object = Object::new(link, depth, paths, source, roots)?;
    let Some((py, name)) = cached_source(object.at) else {
        return Ok(false);
    };
    let Some(cache) = object.end(object.at, None)? else {
        return Ok(false);
    };
    let Some((dep_py, dep_name)) = cached_source(&cache.path) else {
        return Ok(false);
    };
    if cache.directory || !cache.is(fs::Metadata::is_file) || dep_name != name {
        return Ok(false);
    }
    object.reads_source_of(&cache, &py, &dep_py)
}

fn check_linked_pycache_dir(
    link: &Path,
    depth: usize,
    paths: &Paths,
    source: &str,
    roots: &BTreeMap<String, PathBuf>,
) -> io::Result<()> {
    let refused = || unsupported("linked __pycache__ directory");
    let object = Object::new(link, depth, paths, source, roots)?;
    let cache = object.end(object.at, None)?.ok_or_else(refused)?;
    // Another name would not make the files in there caches of their object.
    if cache.source == source
        || cache.path.file_name() != Some("__pycache__".as_ref())
        || !cache.is(fs::Metadata::is_dir)
    {
        return Err(refused());
    }
    let dir = object.at.parent().ok_or_else(refused)?;
    let dep_dir = cache.path.parent().ok_or_else(refused)?;
    let mut checked_stems = BTreeSet::new();
    for name in directory_names(&cache.root.join(&cache.path))? {
        let Some(stem) = python_cache_stem(name.as_bytes()) else {
            continue;
        };
        if !checked_stems.insert(stem.to_vec()) {
            continue;
        }
        let py = [stem, b".py"].concat();
        let py = OsStr::from_bytes(&py);
        if !object.reads_source_of(&cache, &dir.join(py), &dep_dir.join(py))? {
            return Err(refused());
        }
    }
    Ok(())
}

/// As many links as Linux follows in one path.
const MAX_LINKS: usize = 40;

/// Where a path in a store object ends once every link on the way is followed.
struct End<'a> {
    /// The declared store path of the object that it ends in, and its tree.
    source: &'a str,
    root: &'a Path,
    /// The path in there, without links. Empty for the object itself.
    path: PathBuf,
    /// None if nothing is there.
    meta: Option<fs::Metadata>,
    /// Whether a link to the end asks for a directory, with a `/`.
    directory: bool,
    /// Whether an object on the way is a link itself.
    linked_object: bool,
}

impl End<'_> {
    fn is(&self, kind: impl FnOnce(&fs::Metadata) -> bool) -> bool {
        self.meta.as_ref().is_some_and(kind)
    }
}

/// An entry of a store object, to check the CPython caches at it. When the
/// store directory is renamed, relocation also renames words of shell scripts,
/// but not the constants of the caches of a script that is a Python source
/// too. A cache that CPython would load regardless is refused, however links
/// lead to it and to its source.
struct Object<'a> {
    paths: &'a Paths,
    roots: &'a BTreeMap<String, PathBuf>,
    /// The declared store path of the object.
    source: &'a str,
    root: &'a Path,
    /// The entry's path in the object.
    at: &'a Path,
}

impl<'a> Object<'a> {
    fn new(
        input: &'a Path,
        depth: usize,
        paths: &'a Paths,
        source: &'a str,
        roots: &'a BTreeMap<String, PathBuf>,
    ) -> io::Result<Self> {
        let root = input
            .ancestors()
            .nth(depth)
            .ok_or_else(|| invalid("expected an entry of a store object"))?;
        Ok(Self {
            paths,
            roots,
            source,
            root,
            at: input.strip_prefix(root).map_err(io::Error::other)?,
        })
    }

    /// Check the regular file `data`, already relocated.
    fn check_cache(&self, data: &[u8]) -> io::Result<()> {
        if self.paths.renames_store()
            && let Some((py, _)) = cached_source(self.at)
            && binary::keeps_directory(data)
            && binary::matches_source_size(data, self.size(&py)?)
            && self.renames_words(&py)?
        {
            return Err(stale_constant());
        }
        Ok(())
    }

    /// Check a link to a cache or to a directory of them.
    fn check_link(&self) -> io::Result<()> {
        if let Some((py, _)) = cached_source(self.at) {
            if self.keeps_directory(self.at, &py)? && self.renames_words(&py)? {
                return Err(stale_constant());
            }
            return Ok(());
        }
        if self.at.file_name() != Some("__pycache__".as_ref()) {
            return Ok(());
        }
        // The caches may be out of reach, so begin with the sources.
        let dir = self.at.parent().unwrap_or(Path::new(""));
        let mut renamed = Vec::new();
        for name in directory_names(&self.root.join(dir))? {
            if let Some(stem) = name.as_bytes().strip_suffix(b".py")
                && self.renames_words(&dir.join(&name))?
            {
                renamed.push(stem.to_vec());
            }
        }
        if renamed.is_empty() {
            return Ok(());
        }
        let caches = match self.follow(self.at) {
            Ok(Some(caches)) if caches.is_dir() => caches,
            Ok(_) => return Ok(()),
            Err(e) if e.kind() == ErrorKind::Unsupported => return Err(stale_constant()),
            Err(e) => return Err(e),
        };
        for name in directory_names(&caches)? {
            if let Some(stem) = python_cache_stem(name.as_bytes())
                && renamed.iter().any(|renamed| renamed == stem)
                && let py = [stem, b".py"].concat()
                && self.keeps_directory(&self.at.join(&name), &dir.join(OsStr::from_bytes(&py)))?
            {
                return Err(stale_constant());
            }
        }
        Ok(())
    }

    /// Whether CPython would load the cache at `path` for the source `py` and
    /// find the old store directory in it, or this cannot tell.
    fn keeps_directory(&self, path: &Path, py: &Path) -> io::Result<bool> {
        let size = self.size(py)?;
        self.read(path, |mut data| {
            binary::will_keep_directory(&mut data, self.paths)
                && binary::matches_source_size(&data, size)
        })
    }

    /// The size of the file at `path`, which relocation keeps, if this can
    /// tell.
    fn size(&self, path: &Path) -> io::Result<Option<u64>> {
        match self.follow(path) {
            Ok(Some(file)) => Ok(Some(file.symlink_metadata()?.len())),
            Ok(None) => Ok(None),
            Err(e) if e.kind() == ErrorKind::Unsupported => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Whether relocation renames words of the source at `path`, or this
    /// cannot tell.
    fn renames_words(&self, path: &Path) -> io::Result<bool> {
        self.read(path, |mut data| {
            binary::rename_script(&mut data, self.paths)
        })
    }

    /// Check the file at `path`. One that is missing passes, as does one over
    /// the limit, which the copy itself refuses if it matters. One that this
    /// cannot follow fails.
    fn read(&self, path: &Path, check: impl FnOnce(Vec<u8>) -> bool) -> io::Result<bool> {
        let file = match self.follow(path) {
            Ok(Some(file)) => file,
            Ok(None) => return Ok(false),
            Err(e) if e.kind() == ErrorKind::Unsupported => return Ok(true),
            Err(e) => return Err(e),
        };
        let meta = file.symlink_metadata()?;
        if !meta.is_file() || meta.len() > input_limit() {
            return Ok(false);
        }
        Ok(check(read_file(&file, input_limit())?))
    }

    /// Follow every link on the way to `path` in this object, also into other
    /// objects of the closure. A missing path is None. A link that leaves the
    /// closure, or that this cannot follow, is unsupported.
    fn follow(&self, path: &Path) -> io::Result<Option<PathBuf>> {
        let end = self.reach(path, None)?;
        if end.linked_object {
            return Err(lost());
        }
        let Some(meta) = end.meta else {
            return Ok(None);
        };
        if end.directory && !meta.is_dir() {
            // The last link can name a whole object, which can be a file.
            return match end.path.as_os_str().is_empty() {
                true => Err(unsupported("a link to a file as if it were a directory")),
                false => Ok(None),
            };
        }
        Ok(Some(match end.path.as_os_str().is_empty() {
            true => end.root.to_owned(),
            false => end.root.join(end.path),
        }))
    }

    /// Like [Self::reach], but None for a link that this cannot follow.
    fn end(&self, path: &Path, stop: Option<(&str, &Path)>) -> io::Result<Option<End<'a>>> {
        match self.reach(path, stop) {
            Err(e) if e.kind() == ErrorKind::Unsupported => Ok(None),
            end => end.map(Some),
        }
    }

    /// Whether CPython, which reads the source `py` of this object for `cache`,
    /// finds none or the one that the cache belongs to, `dep_py` in its object.
    fn reads_source_of(&self, cache: &End<'a>, py: &Path, dep_py: &Path) -> io::Result<bool> {
        let meta = match self.root.join(py).symlink_metadata() {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(true),
            meta => meta?,
        };
        // A copy of the source gets a new mtime.
        if !meta.is_symlink() {
            return Ok(false);
        }
        let own = (cache.source, dep_py);
        let Some(read) = self.end(py, Some(own))? else {
            return Ok(false);
        };
        // The rest of the way is the same for both, wherever it leads.
        if (read.source, &*read.path) == own {
            return Ok(!read.directory);
        }
        let owner = Object {
            source: cache.source,
            root: cache.root,
            ..*self
        };
        let Some(own) = owner.end(dep_py, None)? else {
            return Ok(false);
        };
        Ok(!read.directory
            && !own.directory
            && (read.source, &read.path) == (own.source, &own.path)
            && (read.meta.is_none() || read.is(fs::Metadata::is_file)))
    }

    /// Follow every link on the way to `path` in this object, also into other
    /// objects of the closure. A link that leaves the closure, or that this
    /// cannot follow, is unsupported. An object and a path in it end the way
    /// at `stop`, even if a link is there.
    fn reach(&self, path: &Path, stop: Option<(&str, &Path)>) -> io::Result<End<'a>> {
        let names = |path: &Path| -> Vec<OsString> {
            let mut names: Vec<_> = path.iter().map(OsStr::to_owned).collect();
            names.reverse();
            names
        };
        let mut end = End {
            source: self.source,
            root: self.root,
            path: PathBuf::new(),
            meta: None,
            directory: false,
            linked_object: false,
        };
        let mut rest = names(path);
        let mut links = 0;
        while let Some(name) = rest.pop() {
            end.path.push(name);
            if rest.is_empty() && stop == Some((end.source, &end.path)) {
                return Ok(end);
            }
            let full = end.root.join(&end.path);
            let meta = match full.symlink_metadata() {
                Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                    end.path.extend(rest.into_iter().rev());
                    end.meta = None;
                    return Ok(end);
                }
                meta => meta?,
            };
            if !meta.is_symlink() {
                end.meta = Some(meta);
                continue;
            }
            links += 1;
            let target = fs::read_link(&full)?;
            // `x/..` is not the directory of `x` if that is a link.
            let mut parts = target.components().skip_while(|part| {
                matches!(
                    part,
                    Component::RootDir | Component::CurDir | Component::ParentDir
                )
            });
            if parts.any(|part| part == Component::ParentDir) {
                return Err(lost());
            }
            let mut next = self
                .paths
                .resolve_link(end.source, &end.path, &target)
                .ok_or_else(lost)?;
            loop {
                if links > MAX_LINKS {
                    return Err(lost());
                }
                end.directory |= rest.is_empty() && next.directory_only;
                rest.extend(names(&next.path));
                end.source = next.source;
                end.root = self.roots.get(next.source).ok_or_else(lost)?;
                let meta = end.root.symlink_metadata()?;
                if !meta.is_symlink() {
                    end.meta = Some(meta);
                    break;
                }
                // The object is a link itself.
                end.linked_object = true;
                links += 1;
                next = self
                    .paths
                    .resolve_root_link(&fs::read_link(end.root)?)
                    .ok_or_else(lost)?;
            }
            end.path = PathBuf::new();
        }
        Ok(end)
    }
}

fn lost() -> io::Error {
    unsupported("a link that leads out of the closure")
}

fn stale_constant() -> io::Error {
    unsupported(
        "CPython would load this bytecode without noticing that its source, a shell script that \
         names the store directory, changed",
    )
}

// The source whose hash a checked cache records. Renaming the store
// directory keeps every link valid, so a source this cannot follow inside the
// object keeps its hash: CPython then compiles it in memory if it changed.
// So does a source too large to read whole.
fn cache_source(pyc: &Path, depth: usize, paths: &Paths) -> io::Result<Option<PathBuf>> {
    match python_source(pyc, depth) {
        Err(error) if paths.renames_store() && error.kind() == io::ErrorKind::Unsupported => {
            Ok(None)
        }
        Ok(Some(source))
            if paths.renames_store() && fs::metadata(&source)?.len() > input_limit() =>
        {
            Ok(None)
        }
        found => found,
    }
}

// PEP 3147: `dir/__pycache__/stem.tag[.opt-N].pyc` caches `dir/stem.py`,
// where the stem may contain dots and any other bytes, and the tag does not.
fn python_source(pyc: &Path, depth: usize) -> io::Result<Option<PathBuf>> {
    let root = pyc.ancestors().nth(depth).unwrap();
    match cached_source(pyc.strip_prefix(root).unwrap()) {
        Some((source, _)) => python_file(root, &source),
        None => Ok(None),
    }
}

// The path of the source for the cache at `pyc`, both in one object, and the
// cache's own name.
fn cached_source(pyc: &Path) -> Option<(PathBuf, &OsStr)> {
    let cache = pyc.parent()?;
    if cache.file_name() != Some("__pycache__".as_ref()) {
        return None;
    }
    let name = pyc.file_name()?;
    let stem = python_cache_stem(name.as_bytes())?;
    let source = OsStr::from_bytes(&[stem, b".py"].concat()).to_owned();
    Some((cache.parent()?.join(source), name))
}

/// Whether CPython can find a source or its caches at `path`.
#[cfg(any(target_os = "macos", test))]
fn is_python_name(path: &Path) -> bool {
    path.file_name().is_some_and(|name| {
        // The file system may ignore case.
        let name = name.as_bytes().to_ascii_lowercase();
        name == b"__pycache__" || name.ends_with(b".py") || name.ends_with(b".pyc")
    })
}

fn python_cache_stem(name: &[u8]) -> Option<&[u8]> {
    let name = name.strip_suffix(b".pyc")?;
    let name = match split_last_dot(name) {
        Some((name, opt)) if opt.starts_with(b"opt-") => name,
        _ => name,
    };
    let (stem, _) = split_last_dot(name)?;
    (!stem.is_empty()).then_some(stem)
}

fn split_last_dot(name: &[u8]) -> Option<(&[u8], &[u8])> {
    let at = name.iter().rposition(|&byte| byte == b'.')?;
    Some((&name[..at], &name[at + 1..]))
}

// Find the source at `path` in the object at `root`. CPython reads a linked
// source through its links, which the relocated tree must keep inside the
// object. Only the shape CPython's own `_sysconfigdata` modules use is
// followed: the source itself is one relative link to a regular file of the
// object, reached without further links. Any other link fails closed. A
// missing source is None, since CPython then ignores the cache.
fn python_file(root: &Path, path: &Path) -> io::Result<Option<PathBuf>> {
    let linked = || unsupported("a CPython source reached through an unsupported symlink");
    let Some(meta) = unlinked_metadata(root, path)? else {
        return Ok(None);
    };
    if !meta.is_symlink() {
        return Ok(meta.is_file().then(|| root.join(path)));
    }
    let mut target = path.parent().unwrap().to_owned();
    for part in fs::read_link(root.join(path))?.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir if target.pop() => {}
            Component::Normal(name) => target.push(name),
            _ => return Err(linked()),
        }
    }
    match unlinked_metadata(root, &target)? {
        Some(meta) if meta.is_file() => Ok(Some(root.join(target))),
        _ => Err(linked()),
    }
}

// The metadata of `path` in the object at `root`, refusing a link before
// its last component. A missing path is None.
fn unlinked_metadata(root: &Path, path: &Path) -> io::Result<Option<fs::Metadata>> {
    let mut at = root.to_owned();
    let mut parts = path.components().peekable();
    while let Some(part) = parts.next() {
        let Component::Normal(name) = part else {
            return Err(unsupported("a CPython source path leaves its store object"));
        };
        at.push(name);
        let meta = match at.symlink_metadata() {
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                return Ok(None);
            }
            meta => meta?,
        };
        if parts.peek().is_none() {
            return Ok(Some(meta));
        }
        if meta.is_symlink() {
            return Err(unsupported(
                "a CPython source reached through a linked directory",
            ));
        }
    }
    Ok(None)
}

/// The largest file to read whole. A larger one is streamed.
pub(super) const INPUT_LIMIT: u64 = 512 << 20;
/// The largest file to stream into a prefix. No file of a cached object is
/// larger, since a NAR is at most this long. Memory does not depend on it.
pub(super) const STREAM_LIMIT: u64 = 4 << 30;
// The largest signed Mach-O image to read whole, with headroom for per-page
// hashes, alignment and signature metadata. The entitlement checks have no
// pre-signing size, so this bound is absolute.
#[cfg(any(target_os = "macos", test))]
pub(super) const FINAL_LIMIT: u64 = INPUT_LIMIT + (16 << 20);

#[cfg(not(test))]
#[inline]
pub(super) fn input_limit() -> u64 {
    INPUT_LIMIT
}

#[cfg(test)]
thread_local! {
    static TEST_INPUT_LIMIT: std::cell::Cell<u64> = const { std::cell::Cell::new(INPUT_LIMIT) };
}

#[cfg(test)]
pub(super) fn input_limit() -> u64 {
    TEST_INPUT_LIMIT.with(std::cell::Cell::get)
}

#[cfg(test)]
thread_local! {
    static SKIP_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `f` without making its copies durable. One syncfs or device flush
/// writes out what every other process left unwritten, so a test of hundreds
/// of copies could otherwise take minutes on a busy host.
#[cfg(test)]
pub(crate) fn without_sync<T>(f: impl FnOnce() -> T) -> T {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            SKIP_SYNC.with(|cell| cell.set(self.0));
        }
    }
    let _reset = Reset(SKIP_SYNC.with(|cell| cell.replace(true)));
    f()
}

/// This thread's settings of tests, for a copy on another one.
#[cfg(all(test, target_os = "linux"))]
fn settings() -> impl FnOnce() + Send {
    let (limit, skip) = (TEST_INPUT_LIMIT.get(), SKIP_SYNC.get());
    move || {
        TEST_INPUT_LIMIT.set(limit);
        SKIP_SYNC.set(skip);
    }
}

#[cfg(test)]
pub(crate) fn with_input_limit<T>(limit: u64, f: impl FnOnce() -> T) -> T {
    struct Reset(u64);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_INPUT_LIMIT.with(|cell| cell.set(self.0));
        }
    }
    let prev = TEST_INPUT_LIMIT.with(|cell| cell.replace(limit));
    let _reset = Reset(prev);
    f()
}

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

// No file flags and no extended attributes, as on a freshly written file.
// A file whose metadata cannot be read, for example on a filesystem without
// extended attributes or behind an ACL, is not eligible for cloning.
#[cfg(target_os = "macos")]
fn plain_file(file: &File) -> bool {
    use std::os::macos::fs::MetadataExt as _;
    file.metadata().is_ok_and(|meta| meta.st_flags() == 0)
        && matches!(rustix::fs::flistxattr_query(file), Ok(0))
}

// Tests count files that took the clone path, per thread. The copy runs on
// the calling thread. On macOS std::fs::copy cannot report whether it cloned
// or fell back to copying, so this counts the attempts that succeeded.
#[cfg(test)]
thread_local! {
    pub(crate) static CLONES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn count_clone() {
    #[cfg(test)]
    CLONES.with(|count| count.set(count.get() + 1));
}

// Entries cloned whole, and a switch that copies every entry instead.
#[cfg(all(test, target_os = "macos"))]
thread_local! {
    pub(crate) static TREE_CLONES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static NO_TREE_CLONES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
thread_local! {
    pub(crate) static LINKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(target_os = "linux")]
fn count_link() {
    #[cfg(test)]
    LINKS.with(|count| count.set(count.get() + 1));
}

// Whether the input still holds exactly these bytes, read in chunks.
fn same_contents(path: &Path, data: &[u8]) -> io::Result<bool> {
    same_file_contents(&mut File::open(path)?, data)
}

fn same_file_contents(file: &mut File, data: &[u8]) -> io::Result<bool> {
    if file.metadata()?.len() != data.len() as u64 {
        return Ok(false);
    }
    let mut buffer = vec![0; CHUNK.min(data.len().max(1))];
    let mut rest = data;
    while !rest.is_empty() {
        let read = fill(file, &mut buffer[..CHUNK.min(rest.len())])?;
        if read == 0 || buffer[..read] != rest[..read] {
            return Ok(false);
        }
        rest = &rest[read..];
    }
    Ok(fill(file, &mut buffer[..1])? == 0)
}

// Renaming the store directory decides each reference within its first
// SHORTEST_REFERENCE bytes and changes only the directory, so chunks that
// overlap by one byte less see every reference. A reference that reaches the
// end of a chunk waits for the next one, so its whole name is checked, or, in
// a prefix, decides its alias.
pub(crate) const CHUNK: usize = 1 << 20;
// Long enough for every format [binary::count_renamed] recognizes.
const HEAD: usize = 64;

pub(crate) struct Renamed {
    pub(crate) changed: bool,
    /// Whether the file is NUL-free UTF-8.
    pub(crate) text: bool,
    /// Whether it is a shell script with words that only the whole-file
    /// rename changes.
    pub(crate) words: bool,
    pub(crate) head: Vec<u8>,
    pub(crate) len: u64,
}

/// Rewrite every store reference in a stream of any length, hashing the output.
pub(crate) fn rename_stream(
    reader: &mut impl Read,
    writer: &mut impl Write,
    hash: &mut Sha256,
    paths: &Paths,
) -> io::Result<Renamed> {
    let keep = paths::SHORTEST_REFERENCE - 1;
    let mut buffer = Vec::with_capacity(CHUNK + keep + 3);
    let mut renamed = Renamed {
        changed: false,
        text: true,
        words: false,
        head: Vec::new(),
        len: 0,
    };
    let mut words = paths.words();
    // Where the last replaced reference ends in `buffer`. Its replacement is
    // never read as a reference again.
    let mut done = 0;
    loop {
        let start = buffer.len();
        buffer.resize(start + CHUNK, 0);
        let read = fill(reader, &mut buffer[start..])?;
        buffer.truncate(start + read);
        renamed.len += read as u64;
        let last = read < CHUNK;
        let settled = if last {
            buffer.len()
        } else {
            // Never before what is already replaced.
            paths.settled(&buffer).max(done)
        };
        if buffer.len() - settled > paths::MAX_DANGLING_BYTES {
            return Err(unsupported(format!(
                "store reference over {} bytes long",
                paths::MAX_DANGLING_BYTES
            )));
        }
        if let Some(end) = paths.rewrite_from(&mut buffer[..settled], done)? {
            renamed.changed = true;
            done = end;
        }
        if renamed.len == read as u64 {
            renamed.head = buffer[..buffer.len().min(HEAD)].to_vec();
        }
        let mut emit = if last {
            buffer.len()
        } else {
            (buffer.len() - keep).min(settled)
        };
        if renamed.text {
            if let Err(e) = std::str::from_utf8(&buffer[..emit]) {
                // Hold back a character split by the chunk boundary.
                if e.error_len().is_none() && !last {
                    emit = e.valid_up_to();
                } else {
                    renamed.text = false;
                }
            }
            renamed.text &= !buffer[..emit].contains(&0);
        }
        if let Some(words) = &mut words {
            words.read(&buffer[..emit]);
        }
        hash.update(&buffer[..emit]);
        writer.write_all(&buffer[..emit])?;
        buffer.drain(..emit);
        done = done.saturating_sub(emit);
        if last {
            renamed.words = renamed.text && words.is_some_and(crate::shell::Words::finish);
            return Ok(renamed);
        }
    }
}

// Read until `buffer` is full or the stream ends.
fn fill(reader: &mut impl Read, buffer: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match reader.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

const HASH_BUF_LEN: usize = 64 * 1024;

// Hash a file with a larger fixed buffer than `io::copy`'s 8 KiB default to
// cut read syscalls and SHA-256 update calls on multi-MiB files. Marked
// `inline(never)` so recursive `digest_within` frames stay small.
#[inline(never)]
fn hash_file(mut reader: impl Read, hash: &mut Sha256) -> io::Result<u64> {
    let mut buf = [0u8; HASH_BUF_LEN];
    let mut total = 0u64;
    loop {
        match reader.read(&mut buf) {
            Ok(0) => return Ok(total),
            Ok(n) => {
                hash.update(&buf[..n]);
                total += n as u64;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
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

fn directory_names(dir: &Path) -> io::Result<Vec<std::ffi::OsString>> {
    let mut names = dir
        .read_dir()?
        .map(|r| r.map(|e| e.file_name()))
        .collect::<io::Result<Vec<_>>>()?;
    names.sort();
    Ok(names)
}

/// How the names in the copy of a directory differ from those of the original.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct NameChanges {
    /// The entries with a new name, and those the copy leaves out.
    pub renamed: context::Renames,
    /// One more entry.
    pub added: Option<racket::AddedLink>,
}

impl NameChanges {
    /// Those of the directory `input`, which is `depth` levels below the object `source`.
    pub(crate) fn new(input: &Path, depth: usize, paths: &Paths, source: &str) -> io::Result<Self> {
        let names = directory_names(input)?;
        let (mut renamed, fonts, added) = name_changes(input, &names, depth, paths, source)?;
        renamed.extend(fonts);
        Ok(Self { renamed, added })
    }
}

/// The renamed entries of ConTeXt and of Fontconfig, and an added one, in the copy of the
/// directory `input` with the entries `names`.
fn name_changes(
    input: &Path,
    names: &[OsString],
    depth: usize,
    paths: &Paths,
    source: &str,
) -> io::Result<(
    context::Renames,
    context::Renames,
    Option<racket::AddedLink>,
)> {
    Ok((
        context::renames(input, depth, paths, source)?,
        fontconfig::renames(input, names, paths)?,
        racket::link(input, depth, paths, source),
    ))
}

/// The name in the copy of an entry that the copy has.
fn copied_name<'a>(renames: &'a context::Renames, name: &'a OsStr) -> &'a OsStr {
    match renames.get(name) {
        Some(Some(new)) => new,
        _ => name,
    }
}

struct DirectoryDigest(Sha256);

impl DirectoryDigest {
    fn new() -> Self {
        Self(Sha256::new().chain_update(b"directory\0"))
    }

    fn add(&mut self, name: &std::ffi::OsStr, digest: [u8; 32]) {
        self.0.update((name.len() as u64).to_be_bytes());
        self.0.update(name.as_bytes());
        self.0.update(digest);
    }

    fn finish(self) -> [u8; 32] {
        self.0.finalize().into()
    }
}

// Signing a bundle's main executable can inspect and seal sibling files.
// Preserve traversal and signing order everywhere except conventional
// top-level package directories without bundle metadata.
#[cfg(target_os = "macos")]
fn can_group(dir: &Path, depth: usize, names: &[std::ffi::OsString]) -> bool {
    depth == 1
        && matches!(
            dir.file_name().and_then(|name| name.to_str()),
            Some("bin" | "sbin" | "lib" | "libexec")
        )
        && !names.iter().any(|name| {
            [
                "Info.plist",
                "Contents",
                "Resources",
                "Versions",
                "MacOS",
                "_CodeSignature",
            ]
            .iter()
            .any(|marker| name.eq_ignore_ascii_case(marker))
        })
}

#[cfg_attr(not(target_os = "macos"), allow(unused_variables))]
fn copy_directory(
    input: &Path,
    output: &Path,
    depth: usize,
    mut names: Vec<OsString>,
    state: &mut CopyState,
    (renames, racket): (&context::Renames, Option<racket::AddedLink>),
    mut child: impl FnMut(&std::ffi::OsStr, &mut CopyState) -> io::Result<Copied>,
) -> io::Result<Copied> {
    if !renames.is_empty() {
        names.retain(|name| renames.get(name) != Some(&None));
        names.sort_by(|a, b| copied_name(renames, a).cmp(copied_name(renames, b)));
    }
    if state.existing.as_ref().is_some_and(|there| !there.skipped) {
        let copied = names.iter().map(|name| copied_name(renames, name));
        let added = racket.iter().map(|link| link.name().as_os_str());
        let compared = existing::names(output, copied.chain(added));
        state.compared(compared)?;
    }
    let mut entries = Vec::with_capacity(names.len());
    #[cfg(target_os = "macos")]
    // Reuse signs each copy alone in its own private directory.
    let group_size = if state.existing.is_some() || state.scratch && can_group(input, depth, &names)
    {
        VERIFY_BATCH
    } else {
        1
    };
    let mut rest = names.as_slice();
    while let Some((name, tail)) = rest.split_first() {
        let node = child(name, state)?;
        #[cfg(target_os = "macos")]
        if matches!(node, Copied::Image(..) | Copied::Reused(_)) {
            let group = &rest[..rest.len().min(group_size)];
            let mut nodes = Vec::with_capacity(group.len());
            nodes.push(node);
            // Sign the group before descending into a directory, so that
            // pending copies, each holding a private directory open, never
            // accumulate with depth.
            for name in &group[1..] {
                let next =
                    fs::symlink_metadata(input.join(name)).and_then(|meta| match meta.is_dir() {
                        true => Ok(None),
                        false => child(name, state).map(Some),
                    });
                match next {
                    Ok(Some(node)) => nodes.push(node),
                    Ok(None) => break,
                    Err(error) => {
                        // Compare the staged copies before this one first,
                        // so that a mismatch among them, earlier in walk
                        // order, is the one reported.
                        if state.existing.is_some() {
                            let _ = sign_images(&mut nodes, state);
                        }
                        return Err(error);
                    }
                }
            }
            sign_images(&mut nodes, state)?;
            let taken = nodes.len();
            for (name, node) in group.iter().zip(nodes) {
                entries.push((copied_name(renames, name).to_owned(), node));
            }
            rest = &rest[taken..];
            continue;
        }
        entries.push((copied_name(renames, name).to_owned(), node));
        rest = tail;
    }
    if let Some(link) = racket {
        let node = link.copy(output, state)?;
        let at = entries.partition_point(|(name, _)| name < link.name());
        entries.insert(at, (link.name().clone(), node));
    }
    #[cfg(target_os = "linux")]
    if (entries.iter()).any(|(_, node)| !matches!(node, Copied::Ready(_))) {
        return Ok(Copied::Directory(entries));
    }
    let mut hash = DirectoryDigest::new();
    for (name, node) in entries {
        hash.add(&name, node.digest()?);
    }
    Ok(Copied::Ready(hash.finish()))
}

/// Recompute the receipt digest without following links or transforming files.
pub fn digest(path: &Path, depth: usize) -> io::Result<[u8; 32]> {
    digest_within(path, depth, STREAM_LIMIT)
}

/// [digest] with a different limit for each file.
pub(crate) fn digest_within(path: &Path, depth: usize, limit: u64) -> io::Result<[u8; 32]> {
    if depth > 256 {
        return Err(unsupported("tree is too deep"));
    }
    let meta = path.symlink_metadata()?;
    if meta.is_dir() {
        let mut hash = DirectoryDigest::new();
        for name in directory_names(path)? {
            hash.add(&name, digest_within(&path.join(&name), depth + 1, limit)?);
        }
        Ok(hash.finish())
    } else if meta.is_symlink() {
        Ok(link_digest(&fs::read_link(path)?))
    } else if meta.is_file() {
        let (file, size) = open_file(path, limit)?;
        let mut hash = file_digest(meta.mode() & 0o111 != 0);
        if hash_file(file, &mut hash)? != size {
            return Err(invalid("file size changed during verification"));
        }
        Ok(hash.finalize().into())
    } else {
        Err(invalid("unexpected file in relocated tree"))
    }
}

/// [digest_within] of each of `trees`, with their files read on several threads.
/// The order of the failures is that of reading one after the other.
pub(crate) fn digests(trees: &[PathBuf], limit: u64) -> io::Result<Vec<io::Result<[u8; 32]>>> {
    /// The trees are listed in groups of about this many files, so that the lists
    /// take a few megabytes and not more with every tree.
    const GROUP: usize = if cfg!(test) { 8 } else { 20_000 };

    enum Entry {
        /// By its number.
        File(usize),
        Directory(Vec<(OsString, Entry)>),
        Known(io::Result<[u8; 32]>),
    }

    fn list(path: PathBuf, depth: usize, files: &mut Vec<(PathBuf, usize, u64)>) -> Entry {
        let entry = || -> io::Result<Entry> {
            if depth > 256 {
                return Err(unsupported("tree is too deep"));
            }
            let meta = path.symlink_metadata()?;
            if meta.is_dir() {
                let names = directory_names(&path)?.into_iter();
                let entries = names.map(|name| {
                    let entry = list(path.join(&name), depth + 1, files);
                    (name, entry)
                });
                return Ok(Entry::Directory(entries.collect()));
            }
            if meta.is_file() {
                files.push((path, depth, meta.len()));
                return Ok(Entry::File(files.len() - 1));
            }
            // A link, or something that is refused.
            Ok(Entry::Known(digest_within(&path, depth, 0)))
        };
        entry().unwrap_or_else(|error| Entry::Known(Err(error)))
    }

    /// None after a failure, which is added to `failed`.
    fn combine(
        entry: Entry,
        files: &mut [Option<io::Result<[u8; 32]>>],
        failed: &mut Vec<io::Error>,
    ) -> Option<[u8; 32]> {
        let digest = match entry {
            Entry::File(at) => {
                (files[at].take()).unwrap_or_else(|| Err(io::Error::other("a file was not read")))
            }
            Entry::Directory(entries) => {
                let mut hash = DirectoryDigest::new();
                let mut complete = true;
                for (name, entry) in entries {
                    match combine(entry, files, failed) {
                        Some(digest) => hash.add(&name, digest),
                        None => complete = false,
                    }
                }
                return complete.then(|| hash.finish());
            }
            Entry::Known(digest) => digest,
        };
        digest.map_err(|error| failed.push(error)).ok()
    }

    let mut done = Vec::with_capacity(trees.len());
    while done.len() < trees.len() {
        let (mut files, mut group) = (Vec::new(), Vec::new());
        for tree in &trees[done.len()..] {
            group.push(list(tree.clone(), 0, &mut files));
            if files.len() >= GROUP {
                break;
            }
        }
        // Read in small pieces, so they need no memory.
        let jobs: Vec<_> = (files.iter())
            .map(|(_, _, work)| Job {
                work: *work,
                bytes: 0,
            })
            .collect();
        let digests = threads::each(&jobs, |at| {
            let (path, depth, _) = &files[at];
            Ok(digest_within(path, *depth, limit))
        })?;
        let mut digests: Vec<_> = digests.into_iter().map(Some).collect();
        done.extend(group.into_iter().map(|tree| {
            let mut failed = Vec::new();
            let digest = combine(tree, &mut digests, &mut failed);
            // Only the first is returned.
            threads::note(failed.iter().skip(1));
            match failed.into_iter().next() {
                Some(first) => Err(first),
                None => digest.ok_or_else(|| io::Error::other("a tree was not read")),
            }
        }));
    }
    Ok(done)
}

/// What copying the object at `tree` takes. One that can't be told needs all the
/// memory there is, and its copy reports the error. So does one with a link at which
/// [Object] can read a whole file of another object, of any size.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn copying(tree: &Path) -> Job {
    /// Opening a file takes as long as reading this much.
    const OPEN: u64 = 16 << 10;

    fn add(path: &Path, depth: usize, work: &mut u64, largest: &mut u64) -> io::Result<()> {
        if depth > 256 {
            return Err(unsupported("tree is too deep"));
        }
        let meta = path.symlink_metadata()?;
        if !meta.is_dir() {
            *work = work.saturating_add(meta.len()).saturating_add(OPEN);
            *largest = match meta.is_symlink() && is_python_name(path) {
                true => u64::MAX,
                false => meta.len().max(*largest),
            };
            return Ok(());
        }
        for name in directory_names(path)? {
            add(&path.join(name), depth + 1, work, largest)?;
        }
        Ok(())
    }

    let (mut work, mut largest) = (0, 0);
    let told = add(tree, 0, &mut work, &mut largest).is_ok();
    // A file, its relocated bytes and those of its copy can be in memory together.
    let bytes = usize::try_from(largest).map_or(usize::MAX, |size| size.saturating_mul(3));
    Job {
        work,
        bytes: if told { bytes } else { usize::MAX },
    }
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn never_group_bundle_images() {
    let plain = ["a".into(), "b".into()];
    assert!(can_group(Path::new("store/bin"), 1, &plain));
    assert!(!can_group(Path::new("store"), 0, &plain));
    assert!(!can_group(
        Path::new("store/Foo.app/Contents/MacOS"),
        3,
        &plain
    ));
    assert!(!can_group(Path::new("store/Foo.app/bin"), 2, &plain));
    for marker in [
        "INFO.plist",
        "Contents",
        "Resources",
        "versions",
        "_CodeSignature",
    ] {
        assert!(!can_group(
            Path::new("store/lib"),
            1,
            &["a".into(), marker.into()]
        ));
    }
}

#[test]
fn streamed_file_hash_matches_the_existing_receipt_format() -> io::Result<()> {
    // SHA-256 of the non-executable file tag followed by 32 KiB + 1 of 'a'.
    let file = tempfile::NamedTempFile::new()?;
    fs::write(file.path(), vec![b'a'; 32 * 1024 + 1])?;
    assert_eq!(
        data_encoding::HEXLOWER.encode(&digest(file.path(), 0)?),
        "39745de756ef3cfd1aa81fa6036c25b29e26ea3cf4d4acc4e32d804b792b0d40"
    );
    Ok(())
}

#[test]
fn signature_growth_is_bounded_separately_from_input_size() -> io::Result<()> {
    // Sparse lengths exercise the real open checks without a large read.
    let file = tempfile::NamedTempFile::new()?;
    let path = file.path();
    let input = INPUT_LIMIT;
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
    file.as_file().set_len(STREAM_LIMIT + 1)?;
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
    binary::sign(&image, &signed, dir.path()).unwrap();

    let mut state = CopyState {
        stage: dir.path().to_owned(),
        ..CopyState::default()
    };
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
    assert!(state.finish(dir.path(), |_| Ok(())).is_err());

    // A full batch is verified while the copy continues. Its failure
    // stops the next batch, or the finish.
    let mut full = CopyState::default();
    full.queue_check(&damaged).unwrap();
    for _ in 1..VERIFY_BATCH {
        full.queue_check(&signed).unwrap();
    }
    assert!(full.finish(dir.path(), |_| Ok(())).is_err());
    let mut next = CopyState::default();
    next.queue_check(&damaged).unwrap();
    for _ in 1..2 * VERIFY_BATCH - 1 {
        next.queue_check(&signed).unwrap();
    }
    assert!(next.queue_check(&signed).is_err());
}

#[test]
fn compares_inputs_across_chunks_and_lengths() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("file");
    let data: Vec<u8> = (0..CHUNK * 2 + 3).map(|i| (i % 253) as u8).collect();
    fs::write(&path, &data)?;
    assert!(same_contents(&path, &data)?);
    assert!(!same_contents(&path, &data[..data.len() - 1])?);
    let mut changed = data.clone();
    *changed.last_mut().unwrap() ^= 1;
    assert!(!same_contents(&path, &changed)?);
    changed = data.clone();
    changed[CHUNK] ^= 1;
    assert!(!same_contents(&path, &changed)?);
    fs::write(&path, b"")?;
    assert!(same_contents(&path, b"")?);
    assert!(!same_contents(&path, b"x")?);
    Ok(())
}
