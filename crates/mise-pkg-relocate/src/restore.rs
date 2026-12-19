//! Return a build output from a private store directory to `/nix/store`.

use crate::{binary, invalid, unsupported};
use memchr::memmem;
use rustix::fs::{self as rfs, AtFlags, Dir, FileType, Mode, OFlags, RawMode};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, Permissions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;

const STORE_DIR: &[u8] = b"/nix/store";
const CHUNK: usize = 1 << 20;

/// What [restore_store] changed.
#[derive(Debug, Default, Eq, PartialEq)]
pub struct Restored {
    pub files_changed: usize,
    pub links_changed: usize,
    /// Changed Mach-O images, signed again ad hoc on macOS.
    pub macho_files_signed: usize,
}

/// Copy `source`, a file or directory a builder created inside `store`
/// (see [crate::relocate_store]), to `target`, replacing every occurrence of
/// `store` in file contents and symlink targets with `/nix/store`. Both have
/// the same length, so offsets in binaries stay valid, as in Nix's own
/// rewriting of hash parts. Changed Mach-O images are signed again ad hoc on
/// macOS, preserving entitlements, and checked strictly. They fail elsewhere.
///
/// The result is what a builder that saw `/nix/store` would have written,
/// unless it computed something from the path that the bytes no longer
/// show, such as a checksum or compressed text. The canonical spelling of
/// `store`, when it differs (macOS `/private/tmp/...`), cannot be restored
/// without changing lengths and fails with [io::ErrorKind::InvalidData].
/// `target` must not exist. Its parent must, and be private (0700): it also
/// holds the short-lived copies of bundle executables made for signing.
/// Symlinks are never followed: each entry is opened through its parent
/// directory's descriptor.
pub fn restore_store(source: &Path, target: &Path, store: &Path) -> io::Result<Restored> {
    let from = store.as_os_str().as_bytes();
    if from.len() != STORE_DIR.len() || !store.is_absolute() {
        return Err(invalid("expected a store directory as long as /nix/store"));
    }
    let physical = store.canonicalize()?;
    let forbidden = (physical != store).then(|| physical.into_os_string().into_vec());
    let rewriter = Rewriter {
        from,
        forbidden: forbidden.as_deref(),
    };
    let (Some(parent), Some(name)) = (source.parent(), source.file_name()) else {
        return Err(invalid("expected a named source"));
    };
    let mut parent = rfs::open(
        parent,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let stage = parent_of(target);
    let mut state = State {
        stage: stage.to_owned(),
        ..State::default()
    };
    // Before anything is written, so the final sync reports every error.
    #[cfg(target_os = "linux")]
    state.writes.begin(stage)?;
    let node = Node {
        dir: &mut parent,
        name,
        path: source,
    };
    restore_node(node, target, &rewriter, &mut state, 0)?;
    #[cfg(target_os = "macos")]
    for batch in state.signed.chunks(32) {
        binary::verify(batch, stage)?;
    }
    // Every file was handed to the device. Persist its cache once.
    #[cfg(target_os = "macos")]
    crate::tree::flush_device(stage)?;
    // One sync for the whole restored tree, or one after the per-file syncs
    // where that alone would not report every error.
    #[cfg(target_os = "linux")]
    state.writes.finish()?;
    Ok(state.restored)
}

/// The directory holding `target`: `.` for a bare name, whose parent is
/// empty.
fn parent_of(target: &Path) -> &Path {
    match target.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

#[test]
fn a_bare_target_name_is_in_the_current_directory() {
    assert_eq!(parent_of(Path::new("restored")), Path::new("."));
    assert_eq!(parent_of(Path::new("out/restored")), Path::new("out"));
    assert_eq!(parent_of(Path::new("/restored")), Path::new("/"));
    // Flushing the device opens the parent, which must name a directory.
    #[cfg(target_os = "macos")]
    crate::tree::flush_device(parent_of(Path::new("restored"))).unwrap();
}

#[derive(Default)]
struct State {
    restored: Restored,
    stage: std::path::PathBuf,
    #[cfg(target_os = "linux")]
    writes: crate::tree::sync::Writes,
    #[cfg(target_os = "macos")]
    signed: Vec<std::path::PathBuf>,
}

/// An entry named relative to an open directory. Each entry is opened
/// through its parent's descriptor without following links, so a builder
/// process that outlived the build cannot redirect the walk to host files.
struct Node<'a> {
    dir: &'a mut OwnedFd,
    name: &'a OsStr,
    /// For messages only.
    path: &'a Path,
}

impl Node<'_> {
    fn open(&self, flags: OFlags, expected: &rfs::Stat) -> io::Result<OwnedFd> {
        let fd = rfs::openat(
            &*self.dir,
            self.name,
            flags | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let opened = rfs::fstat(&fd)?;
        if (opened.st_dev, opened.st_ino) != (expected.st_dev, expected.st_ino) {
            return Err(invalid(format!(
                "{} changed during restore",
                self.path.display()
            )));
        }
        Ok(fd)
    }
}

fn restore_node(
    input: Node<'_>,
    output: &Path,
    rewriter: &Rewriter<'_>,
    state: &mut State,
    depth: usize,
) -> io::Result<()> {
    if depth > 256 {
        return Err(unsupported("tree is too deep"));
    }
    let meta = rfs::statat(&*input.dir, input.name, AtFlags::SYMLINK_NOFOLLOW)?;
    let context = |e: io::Error| io::Error::new(e.kind(), format!("{}: {e}", input.path.display()));
    match FileType::from_raw_mode(meta.st_mode as RawMode) {
        FileType::Directory => {
            let dir = input.open(OFlags::RDONLY | OFlags::DIRECTORY, &meta)?;
            fs::create_dir(output)?;
            fs::set_permissions(output, Permissions::from_mode(0o755))?;
            #[cfg(target_os = "linux")]
            state.writes.created();
            // Hold only this directory while restoring below it.
            crate::tree::within(input.dir, dir, |dir| {
                let mut names = Vec::new();
                for entry in Dir::read_from(&*dir)? {
                    let name = entry?.file_name().to_bytes().to_vec();
                    if name != b"." && name != b".." {
                        names.push(OsString::from_vec(name));
                    }
                }
                names.sort();
                for name in &names {
                    let path = input.path.join(name);
                    let node = Node {
                        dir,
                        name,
                        path: &path,
                    };
                    restore_node(node, &output.join(name), rewriter, state, depth + 1)?;
                }
                Ok(())
            })
        }
        FileType::Symlink => {
            let mut target = rfs::readlinkat(&*input.dir, input.name, Vec::new())?.into_bytes();
            let changed = rewriter.rewrite(&mut target).map_err(context)?;
            symlink(OsStr::from_bytes(&target), output)?;
            #[cfg(target_os = "linux")]
            state.writes.created();
            state.restored.links_changed += usize::from(changed);
            Ok(())
        }
        FileType::RegularFile => {
            // As in a NAR, only the owner's execute bit counts.
            let executable = meta.st_mode & 0o100 != 0;
            // Non-blocking, so that a FIFO swapped in cannot stall the open.
            let mut reader = File::from(input.open(OFlags::RDONLY | OFlags::NONBLOCK, &meta)?);
            let (changed, image) = {
                let mut writer = File::create_new(output)?;
                let result = rewriter.stream(&mut reader, &mut writer).map_err(context)?;
                writer.set_permissions(Permissions::from_mode(if executable {
                    0o755
                } else {
                    0o644
                }))?;
                #[cfg(target_os = "linux")]
                state.writes.sync(writer)?;
                #[cfg(not(target_os = "linux"))]
                sync_file(&writer)?;
                result
            };
            if changed {
                state.restored.files_changed += 1;
                if image {
                    // Compare against the bytes just read, never the path.
                    reader.seek(SeekFrom::Start(0))?;
                    let mut original = Vec::new();
                    (&mut reader)
                        .take(crate::tree::INPUT_LIMIT + 1)
                        .read_to_end(&mut original)?;
                    if original.len() as u64 > crate::tree::INPUT_LIMIT {
                        return Err(unsupported(format!(
                            "{} is too large to sign again",
                            input.path.display()
                        )));
                    }
                    binary::sign_from(&original, output, &state.stage).map_err(context)?;
                    state.restored.macho_files_signed += 1;
                    #[cfg(target_os = "macos")]
                    state.signed.push(output.to_owned());
                }
            }
            Ok(())
        }
        _ => Err(invalid(format!(
            "unexpected special file in build output: {}",
            input.path.display()
        ))),
    }
}

// On macOS sync_all requests F_FULLFSYNC, a flush of the whole device
// cache. [restore_store] flushes it once after every file is synced.
#[cfg(target_os = "macos")]
fn sync_file(file: &File) -> io::Result<()> {
    Ok(rustix::io::retry_on_intr(|| rfs::fsync(file))?)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn sync_file(file: &File) -> io::Result<()> {
    file.sync_all()
}

struct Rewriter<'a> {
    from: &'a [u8],
    forbidden: Option<&'a [u8]>,
}

impl Rewriter<'_> {
    fn rewrite(&self, bytes: &mut [u8]) -> io::Result<bool> {
        // Look for the longer canonical spelling before rewriting the
        // logical path it contains.
        if let Some(forbidden) = self.forbidden
            && memmem::find(bytes, forbidden).is_some()
        {
            return Err(invalid(format!(
                "build output refers to the private store as {}",
                String::from_utf8_lossy(forbidden)
            )));
        }
        let mut changed = false;
        let mut offset = 0;
        while let Some(found) = memmem::find(&bytes[offset..], self.from) {
            let start = offset + found;
            bytes[start..start + STORE_DIR.len()].copy_from_slice(STORE_DIR);
            offset = start + STORE_DIR.len();
            changed = true;
        }
        Ok(changed)
    }

    /// Rewrite a whole file in bounded memory. Returns whether anything
    /// changed and whether it starts like a Mach-O image.
    fn stream(&self, reader: &mut impl Read, writer: &mut impl Write) -> io::Result<(bool, bool)> {
        // Keep enough of each chunk to see a match across the boundary.
        let keep = self
            .forbidden
            .unwrap_or(self.from)
            .len()
            .max(self.from.len())
            - 1;
        let mut buffer = Vec::with_capacity(CHUNK + keep);
        let mut changed = false;
        let mut image = None;
        loop {
            let start = buffer.len();
            buffer.resize(start + CHUNK, 0);
            let read = loop {
                match reader.read(&mut buffer[start..]) {
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    result => break result?,
                }
            };
            buffer.truncate(start + read);
            // Enough to tell a universal file from a Java class.
            if image.is_none() && (buffer.len() >= 8 || read == 0) {
                image = Some(binary::is_macho(&buffer));
            }
            changed |= self.rewrite(&mut buffer)?;
            let emit = if read == 0 {
                buffer.len()
            } else {
                buffer.len().saturating_sub(keep)
            };
            writer.write_all(&buffer[..emit])?;
            buffer.drain(..emit);
            if read == 0 {
                return Ok((changed, image.unwrap_or(false)));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rewriter<'a>(from: &'a [u8], forbidden: Option<&'a [u8]>) -> Rewriter<'a> {
        Rewriter { from, forbidden }
    }

    #[test]
    fn rewrites_across_chunk_boundaries() {
        let store = b"/tmp/abcde";
        for offset in [0, CHUNK - 12, CHUNK - 5, CHUNK - 1, CHUNK, 2 * CHUNK - 3] {
            let mut data = vec![b'x'; 2 * CHUNK + 20];
            data[offset..offset + store.len()].copy_from_slice(store);
            let mut out = Vec::new();
            let (changed, image) = rewriter(store, None)
                .stream(&mut data.as_slice(), &mut out)
                .unwrap();
            assert!(changed && !image, "{offset}");
            let mut expected = data.clone();
            expected[offset..offset + store.len()].copy_from_slice(STORE_DIR);
            assert!(out == expected, "{offset}");
        }
    }

    #[test]
    fn rejects_the_canonical_spelling_across_chunk_boundaries() {
        let store = b"/tmp/abcde";
        let physical = b"/private/tmp/abcde";
        for offset in [0, CHUNK - 17, CHUNK - 9, CHUNK - 1, CHUNK + 4] {
            let mut data = vec![b'x'; 2 * CHUNK];
            data[offset..offset + physical.len()].copy_from_slice(physical);
            let error = rewriter(store, Some(physical))
                .stream(&mut data.as_slice(), &mut Vec::new())
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{offset}");
        }
        let mut out = Vec::new();
        let (changed, _) = rewriter(store, Some(physical))
            .stream(&mut &b"/tmp/abcde/x private/tmp"[..], &mut out)
            .unwrap();
        assert!(changed);
        assert_eq!(out, b"/nix/store/x private/tmp");
    }

    #[test]
    fn detects_images_by_magic_but_not_java_classes() {
        use binary::is_macho;
        assert!(is_macho(&[0xcf, 0xfa, 0xed, 0xfe, 0]));
        assert!(is_macho(&[0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 2]));
        assert!(is_macho(&[0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 44]));
        assert!(is_macho(&[0xca, 0xfe, 0xba, 0xbe]));
        // A Java 1.1 and a Java 21 class.
        assert!(!is_macho(&[0xca, 0xfe, 0xba, 0xbe, 0, 3, 0, 45]));
        assert!(!is_macho(&[0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 65]));
        assert!(!is_macho(b"#!/bin/sh"));
        assert!(!is_macho(&[0xcf, 0xfa]));
    }
}
