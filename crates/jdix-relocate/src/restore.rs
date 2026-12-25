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

use crate::paths::NIX32;
use std::collections::BTreeSet;

const STORE_DIR: &[u8] = b"/nix/store";
const HASH_LEN: usize = 32;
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
/// The canonical spelling of `store`, when it differs (macOS resolves
/// `/tmp/abcde` to `/private/tmp/abcde`), is an alias of it: programs that
/// locate themselves through `realpath`, such as Zig and Python, record it.
/// Where it is followed by `/`, the 32-character hash part of one of
/// `objects` and `-`, it becomes the same number of bytes: as many extra
/// slashes as it is longer, then `/nix/store`, so the path still resolves
/// to the same place and keeps its length. A later relocation finds the
/// ordinary reference after the slashes. The canonical spelling anywhere
/// else, or one that would leave exactly two leading slashes, fails with
/// [io::ErrorKind::InvalidData] or [io::ErrorKind::Unsupported].
///
/// `objects` names the store objects the output may refer to, the build's
/// closure and its outputs, each as `<hash>-<name>`.
///
/// A changed PHP archive has its checksums, and a signature that matched,
/// recorded again as [crate::relocate_store] does, or is refused.
/// The checksum of the V8 startup snapshot in a changed Node.js program is
/// recorded again too.
///
/// The result is what a builder that saw `/nix/store` would have written,
/// unless it computed something from the path that the bytes no longer
/// show, such as a checksum or compressed text, or it compares the extra
/// slashes as text. `target` must not exist. Its parent must, and be private
/// (0700): it also holds the short-lived copies of bundle executables made
/// for signing. Symlinks are never followed: each entry is opened through
/// its parent directory's descriptor.
pub fn restore_store(
    source: &Path,
    target: &Path,
    store: &Path,
    objects: &[&str],
) -> io::Result<Restored> {
    let from = store.as_os_str().as_bytes();
    if from.len() != STORE_DIR.len() || !store.is_absolute() {
        return Err(invalid("expected a store directory as long as /nix/store"));
    }
    let mut hashes = BTreeSet::new();
    for name in objects {
        let hash = name.as_bytes().get(..HASH_LEN);
        match (hash, name.as_bytes().get(HASH_LEN)) {
            (Some(hash), Some(b'-')) if hash.iter().all(|b| NIX32.contains(b)) => {
                hashes.insert(hash);
            }
            _ => return Err(invalid(format!("invalid store object name {name}"))),
        }
    }
    let physical = store.canonicalize()?;
    let canonical = (physical != store).then(|| physical.into_os_string().into_vec());
    let rewriter = Rewriter {
        from,
        canonical: canonical.as_deref(),
        hashes,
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
    let restored = restore_node(node, target, &rewriter, &mut state, 0);
    // A file that could not be synced precedes an error met later.
    #[cfg(target_os = "linux")]
    state.writes.wait()?;
    restored?;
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
            let end = target.len();
            let changed = rewriter.rewrite(&mut target, end).map_err(context)?;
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
                if result.0 {
                    restore_phar(&mut reader, &mut writer, rewriter).map_err(context)?;
                    restore_snapshots(&reader, &writer).map_err(context)?;
                }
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

/// Record the checksums of a PHP archive that [Rewriter::stream] changed
/// again, as relocation does, so PHP still opens it.
fn restore_phar(reader: &mut File, writer: &mut File, rewriter: &Rewriter<'_>) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    let len = reader.metadata()?.len();
    if !binary::phar::is_archive(len, |at, buffer| reader.read_exact_at(buffer, at))? {
        return Ok(());
    }
    let limit = crate::tree::input_limit();
    if len > limit {
        return Err(unsupported(format!(
            "PHP archive with store references exceeds the {} MiB file limit",
            limit >> 20
        )));
    }
    let mut bytes = vec![0; len as usize];
    reader.read_exact_at(&mut bytes, 0)?;
    let pattern = binary::phar::Pattern {
        width: rewriter.window(),
        found: &|bytes| rewriter.found(bytes),
    };
    binary::phar::restore(&mut bytes, &pattern, |text| {
        let end = text.len();
        rewriter.rewrite(text, end)
    })?;
    // Every length is the same.
    if writer.metadata()?.len() != len {
        return Err(invalid("file size changed during restore"));
    }
    writer.rewind()?;
    writer.write_all(&bytes)
}

/// Record the checksums of the V8 startup snapshots in a program that
/// [Rewriter::stream] changed again, as relocation does, so it still starts.
/// As there, a program over the file limit keeps the old ones.
fn restore_snapshots(reader: &File, writer: &File) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    let len = reader.metadata()?.len();
    let mut head = [0; 8];
    if len < head.len() as u64 || len > crate::tree::input_limit() {
        return Ok(());
    }
    reader.read_exact_at(&mut head, 0)?;
    if !binary::is_program(&head) {
        return Ok(());
    }
    let mut bytes = vec![0; len as usize];
    reader.read_exact_at(&mut bytes, 0)?;
    // Every length is the same, so each snapshot is where it was.
    for snapshot in binary::snapshot::find(&bytes) {
        let mut restored = vec![0; snapshot.len()];
        writer.read_exact_at(&mut restored, snapshot.start as u64)?;
        binary::snapshot::record(&mut restored, 0..snapshot.len());
        writer.write_all_at(&restored, snapshot.start as u64)?;
    }
    Ok(())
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
    /// The canonical spelling of `from`, when it differs.
    canonical: Option<&'a [u8]>,
    /// Hash parts of the objects an alias may name.
    hashes: BTreeSet<&'a [u8]>,
}

impl Rewriter<'_> {
    /// Bytes a match needs to be decided: the canonical spelling, a slash,
    /// a hash part and a dash.
    fn window(&self) -> usize {
        match self.canonical {
            Some(canonical) => self.from.len().max(canonical.len() + HASH_LEN + 2),
            None => self.from.len(),
        }
    }

    fn found(&self, bytes: &[u8]) -> bool {
        std::iter::once(self.from)
            .chain(self.canonical)
            .any(|spelling| memmem::find(bytes, spelling).is_some())
    }

    /// Rewrite the matches that start before `limit`, which must leave
    /// [Self::window] bytes after it unless it is the end. Returns whether
    /// anything changed.
    fn rewrite(&self, bytes: &mut [u8], limit: usize) -> io::Result<bool> {
        // The next match of each spelling at or after `at`, cached until
        // `at` passes it. `usize::MAX` records that there is none.
        fn next(bytes: &[u8], needle: &[u8], at: usize, last: &mut Option<usize>) -> Option<usize> {
            match *last {
                Some(found) if found >= at => {}
                _ => {
                    *last = Some(memmem::find(&bytes[at..], needle).map_or(usize::MAX, |i| at + i))
                }
            }
            last.filter(|&found| found != usize::MAX)
        }
        let mut changed = false;
        let mut at = 0;
        let (mut plain_at, mut alias_at) = (None, None);
        loop {
            let plain = next(bytes, self.from, at, &mut plain_at);
            let alias = self
                .canonical
                .and_then(|c| Some((next(bytes, c, at, &mut alias_at)?, c)));
            let found = (plain, alias);
            let (start, canonical) = match found {
                (Some(p), Some((a, c))) if a <= p => (a, Some(c)),
                (Some(p), Some((a, _))) if a < p + self.from.len() => {
                    return Err(invalid(format!(
                        "build output names the private store {} overlapping its canonical spelling",
                        String::from_utf8_lossy(self.from)
                    )));
                }
                (Some(p), _) => (p, None),
                (None, Some((a, c))) => (a, Some(c)),
                (None, None) => break,
            };
            if start >= limit {
                break;
            }
            let Some(canonical) = canonical else {
                bytes[start..start + STORE_DIR.len()].copy_from_slice(STORE_DIR);
                at = start + STORE_DIR.len();
                changed = true;
                continue;
            };
            let end = start + canonical.len();
            let hash = bytes.get(end + 1..end + 1 + HASH_LEN);
            let known = bytes.get(end) == Some(&b'/')
                && bytes.get(end + 1 + HASH_LEN) == Some(&b'-')
                && hash.is_some_and(|hash| self.hashes.contains(hash));
            if !known {
                return Err(invalid(format!(
                    "build output refers to the private store as {} without naming an object of the build",
                    String::from_utf8_lossy(canonical)
                )));
            }
            // More than two leading slashes are one; exactly two may not be.
            let Some(extra) = canonical
                .len()
                .checked_sub(STORE_DIR.len())
                .filter(|&extra| extra >= 2)
            else {
                return Err(unsupported(format!(
                    "the canonical spelling {} is too short for an alias",
                    String::from_utf8_lossy(canonical)
                )));
            };
            bytes[start..start + extra].fill(b'/');
            bytes[start + extra..end].copy_from_slice(STORE_DIR);
            at = end;
            changed = true;
        }
        Ok(changed)
    }

    /// Rewrite a whole file in bounded memory. Returns whether anything
    /// changed and whether it starts like a Mach-O image.
    fn stream(&self, reader: &mut impl Read, writer: &mut impl Write) -> io::Result<(bool, bool)> {
        // Keep enough of each chunk to decide a match across the boundary.
        let keep = self.window() - 1;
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
            let emit = if read == 0 {
                buffer.len()
            } else {
                buffer.len().saturating_sub(keep)
            };
            changed |= self.rewrite(&mut buffer, emit)?;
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

    const HASH: &[u8; 32] = b"0cd870ipzzq3ayc2dfj32f5if8cjhijy";

    fn rewriter<'a>(from: &'a [u8], canonical: Option<&'a [u8]>) -> Rewriter<'a> {
        Rewriter {
            from,
            canonical,
            hashes: BTreeSet::from([&HASH[..]]),
        }
    }

    fn stream(rewriter: &Rewriter<'_>, data: &[u8]) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        rewriter.stream(&mut &data[..], &mut out)?;
        Ok(out)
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

    /// The canonical spelling followed by a known hash part becomes as many
    /// slashes as it is longer, then `/nix/store`, wherever chunks split it.
    #[test]
    fn aliases_the_canonical_spelling_across_chunk_boundaries() {
        let store = b"/tmp/abcde";
        let physical = b"/private/tmp/abcde";
        let reference = [&physical[..], b"/", HASH, b"-zig/lib"].concat();
        let restored = [&b"/////////nix/store/"[..], HASH, b"-zig/lib"].concat();
        assert_eq!(restored.len(), reference.len());
        for offset in [
            0,
            CHUNK - 51,
            CHUNK - 30,
            CHUNK - 17,
            CHUNK - 9,
            CHUNK - 1,
            CHUNK + 4,
        ] {
            let mut data = vec![b'x'; 2 * CHUNK];
            data[offset..offset + reference.len()].copy_from_slice(&reference);
            // A plain reference right behind it.
            let plain = offset + reference.len();
            data[plain..plain + store.len()].copy_from_slice(store);
            let mut expected = data.clone();
            expected[offset..offset + restored.len()].copy_from_slice(&restored);
            expected[plain..plain + store.len()].copy_from_slice(STORE_DIR);
            let out = stream(&rewriter(store, Some(physical)), &data).unwrap();
            assert!(out == expected, "{offset}");
        }
        // At the very end of the input too.
        let out = stream(&rewriter(store, Some(physical)), &reference).unwrap();
        assert_eq!(out, restored);
    }

    /// Without a known hash part right after it, the canonical spelling
    /// names nothing the build can restore: the bare directory, one of its
    /// entries, or an object outside the build. It is never rewritten.
    #[test]
    fn refuses_the_canonical_spelling_without_a_known_object() {
        let store = b"/tmp/abcde";
        let physical = b"/private/tmp/abcde";
        let other = b"1cd870ipzzq3ayc2dfj32f5if8cjhijy";
        for tail in [
            &b""[..],
            b"/",
            b"/.done",
            &[&b"/"[..], other, b"-zig"].concat(),
            &[&b"/"[..], HASH].concat(),
            &[&b"/"[..], HASH, b"/"].concat(),
            &[&b"x"[..], HASH, b"-zig"].concat(),
        ] {
            for offset in [0, CHUNK - 17, CHUNK - 9, CHUNK - 1, CHUNK + 4] {
                let mut data = vec![b'x'; 2 * CHUNK];
                let text = [&physical[..], tail].concat();
                data[offset..offset + text.len()].copy_from_slice(&text);
                let error = stream(&rewriter(store, Some(physical)), &data).unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{offset}");
            }
            let mut text = [&physical[..], tail].concat();
            let end = text.len();
            let error = rewriter(store, Some(physical))
                .rewrite(&mut text, end)
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            // Left as it was.
            assert_eq!(text, [&physical[..], tail].concat());
        }
        let out = stream(
            &rewriter(store, Some(physical)),
            b"/tmp/abcde/x private/tmp",
        )
        .unwrap();
        assert_eq!(out, b"/nix/store/x private/tmp");
    }

    /// One extra byte would leave exactly two leading slashes, whose meaning
    /// POSIX leaves to the system.
    #[test]
    fn refuses_an_alias_with_two_leading_slashes() {
        let reference = [&b"/atmp/abcde/"[..], HASH, b"-x"].concat();
        let mut text = reference.clone();
        let error = rewriter(b"/tmp/abcde", Some(b"/atmp/abcde"))
            .rewrite(&mut text, reference.len())
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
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
