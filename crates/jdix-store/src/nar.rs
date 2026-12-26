//! Shared canonical [Nix Archive](https://nix.dev/manual/nix/latest/protocols/nix-archive)
//! decoder. Paths are relative, slash-separated bytes. Only the root is empty.
use std::io::{self, Read, Write};

pub(crate) fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

// Tell a source over a size or entry limit from a malformed one.
pub(crate) fn too_large(reason: &'static str) -> io::Error {
    crate::source::LimitExceeded::new(reason).into()
}

// The installer's link policy also applies when evaluation copies part
// of an archive as a new source. Use Unix path semantics on every host.
pub(crate) fn check_link(target: &[u8], depth: usize) -> io::Result<()> {
    if target.is_empty() || depth == 0 {
        return Err(invalid("invalid symlink"));
    }
    if target.starts_with(b"/") {
        return Err(invalid("symlink may escape store object"));
    }
    // After a named component, .. is unsafe because that component can
    // itself be a link to another directory.
    let mut parents = depth - 1;
    for component in target.split(|b| *b == b'/') {
        match component {
            b"" | b"." => {}
            b".." if parents > 0 => parents -= 1,
            b".." => return Err(invalid("symlink may escape store object")),
            _ => parents = 0,
        }
    }
    Ok(())
}

/// Where a relative link that climbs exactly to the store directory names
/// another object, as glibc's `bin/ld.so -> ../../<hash>-glibc/lib/ld.so`:
/// the offset of `<hash>-glibc/lib/ld.so`. [check_link] refuses these.
pub(crate) fn sibling(target: &[u8], depth: usize) -> Option<usize> {
    let mut parents = 0;
    let mut offset = 0;
    for component in target.split(|b| *b == b'/') {
        match component {
            b"" | b"." => {}
            b".." => parents += 1,
            _ => {
                return (depth > 0 && parents == depth && !target.starts_with(b"/"))
                    .then_some(offset);
            }
        }
        offset += component.len() + 1;
    }
    None
}

pub(crate) const MAGIC: &[u8] = b"nix-archive-1";
/// Most entries of an object in the shared store or from a cache, of a fixed output
/// and of a build output that evaluation reads.
pub(crate) const MAX_NODES: usize = 400_000;
/// Most entries of a source, such as a flake input. A build can copy it to its own
/// store, so whatever checks or reads a tree there allows as many.
pub(crate) const MAX_SOURCE_NODES: usize = crate::source::TarballLimits::MAX_ENTRIES;
pub(crate) const MAX_DEPTH: usize = 64;

pub(crate) fn padding(len: u64) -> &'static [u8] {
    &[0; 8][..(len.wrapping_neg() % 8) as usize]
}

/// Write one length-prefixed, zero-padded NAR string.
pub(crate) fn write_string(out: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    let len = bytes.len() as u64;
    out.write_all(&len.to_le_bytes())?;
    out.write_all(bytes)?;
    out.write_all(padding(len))
}

pub(crate) trait Sink<R> {
    // Delimit the canonical node bytes, excluding the enclosing entry.
    // A slice-backed sink can borrow each subtree without re-encoding it.
    fn begin_child(&mut self, _input: &R) {}
    fn end_child(&mut self, _path: &[u8], _input: &R) {}
    fn directory(&mut self, path: &[u8]) -> io::Result<()>;
    fn end_directory(&mut self, _path: &[u8]) {}
    // Consume exactly len bytes. Padding belongs to the decoder.
    fn file(&mut self, path: &[u8], executable: bool, input: &mut R, len: u64) -> io::Result<()>;
    // The input has consumed the padded target, so a positioned sink can
    // locate it.
    fn symlink(&mut self, path: &[u8], target: Vec<u8>, depth: usize, input: &R) -> io::Result<()>;
}

#[derive(Clone, Copy)]
pub(crate) enum Root {
    Directory,
    File,
    Symlink,
}

struct Archive<R> {
    input: R,
    remaining: usize,
}

pub(crate) fn decode<R: Read, S: Sink<R>>(
    input: R,
    max_nodes: usize,
    start: impl FnOnce(Root) -> io::Result<S>,
) -> io::Result<S> {
    let mut archive = Archive {
        input,
        remaining: max_nodes,
    };
    archive.expect(MAGIC)?;
    let mut buf = [0; 16];
    let kind = archive.kind(&mut buf)?;
    let mut sink = start(match kind {
        b"regular" => Root::File,
        b"directory" => Root::Directory,
        b"symlink" => Root::Symlink,
        _ => return Err(invalid("unsupported NAR root")),
    })?;
    archive.node(kind, &mut Vec::new(), 0, &mut sink)?;
    if archive.input.read(&mut [0])? != 0 {
        return Err(invalid("trailing NAR data"));
    }
    Ok(sink)
}

impl<R: Read> Archive<R> {
    fn length(&mut self) -> io::Result<u64> {
        let mut bytes = [0; 8];
        self.input.read_exact(&mut bytes)?;
        Ok(u64::from_le_bytes(bytes))
    }

    fn pad(&mut self, len: u64) -> io::Result<()> {
        let expected = padding(len);
        let mut bytes = [0; 8];
        self.input.read_exact(&mut bytes[..expected.len()])?;
        if bytes != [0; 8] {
            return Err(invalid("nonzero NAR padding"));
        }
        Ok(())
    }

    fn string(&mut self, max: u64) -> io::Result<Vec<u8>> {
        let len = self.length()?;
        if len > max {
            return Err(invalid("oversized NAR string"));
        }
        let mut bytes = vec![0; len as usize];
        self.input.read_exact(&mut bytes)?;
        self.pad(len)?;
        Ok(bytes)
    }

    // Fixed grammar tokens fit on the stack. Keep the exact length
    // separate from padding so a trailing NUL can never match.
    fn token<'a>(&mut self, buf: &'a mut [u8; 16]) -> io::Result<&'a [u8]> {
        let len = self.length()?;
        if len > buf.len() as u64 {
            return Err(invalid("oversized NAR string"));
        }
        let bytes = &mut buf[..len as usize];
        self.input.read_exact(bytes)?;
        self.pad(len)?;
        Ok(bytes)
    }

    fn expect(&mut self, token: &[u8]) -> io::Result<()> {
        if self.token(&mut [0; 16])? != token {
            return Err(invalid("unexpected NAR token"));
        }
        Ok(())
    }

    fn kind<'a>(&mut self, buf: &'a mut [u8; 16]) -> io::Result<&'a [u8]> {
        self.expect(b"(")?;
        self.expect(b"type")?;
        self.token(buf)
    }

    fn node(
        &mut self,
        kind: &[u8],
        path: &mut Vec<u8>,
        depth: usize,
        sink: &mut impl Sink<R>,
    ) -> io::Result<()> {
        if depth > MAX_DEPTH {
            return Err(invalid("NAR tree is too deep"));
        }
        if self.remaining == 0 {
            return Err(too_large("NAR exceeds entry limit"));
        }
        self.remaining -= 1;
        match kind {
            b"directory" => {
                sink.directory(path)?;
                let mut previous = Vec::new();
                loop {
                    match self.token(&mut [0; 16])? {
                        b")" => break,
                        b"entry" => {}
                        _ => return Err(invalid("expected NAR directory entry")),
                    }
                    self.expect(b"(")?;
                    self.expect(b"name")?;
                    let name = self.string(255)?;
                    if name <= previous
                        || matches!(name.as_slice(), b"." | b"..")
                        || name.contains(&b'/')
                        || name.contains(&0)
                    {
                        return Err(invalid("unsafe or unordered NAR entry"));
                    }
                    self.expect(b"node")?;
                    sink.begin_child(&self.input);
                    let mut buf = [0; 16];
                    let kind = self.kind(&mut buf)?;
                    let parent = path.len();
                    if parent != 0 {
                        path.push(b'/');
                    }
                    path.extend_from_slice(&name);
                    self.node(kind, path, depth + 1, sink)?;
                    sink.end_child(path, &self.input);
                    path.truncate(parent);
                    self.expect(b")")?;
                    previous = name;
                }
                sink.end_directory(path);
                return Ok(());
            }
            b"regular" => {
                let executable = match self.token(&mut [0; 16])? {
                    b"executable" => {
                        self.expect(b"")?;
                        self.expect(b"contents")?;
                        true
                    }
                    b"contents" => false,
                    _ => return Err(invalid("invalid NAR regular file")),
                };
                let len = self.length()?;
                sink.file(path, executable, &mut self.input, len)?;
                self.pad(len)?;
            }
            b"symlink" => {
                self.expect(b"target")?;
                let target = self.string(4096)?;
                if target.is_empty() || target.contains(&0) {
                    return Err(invalid("invalid symlink target"));
                }
                sink.symlink(path, target, depth, &self.input)?;
            }
            _ => return Err(invalid("unknown NAR node type")),
        }
        self.expect(b")")
    }
}
