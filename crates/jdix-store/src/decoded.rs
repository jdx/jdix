//! Decompress what a binary cache sent.
use crate::Compression;
use std::cell::Cell;
use std::io::{self, Read};
use std::rc::Rc;

/// What `received` has, decompressed. What the decoder refuses is
/// [io::ErrorKind::InvalidData], whatever it calls it: for one, the unknown flags of an
/// xz stream are "unsupported" to it, but nobody can tell what sent such a stream.
/// An error of `received` itself keeps its kind.
pub(crate) fn decoded<'a, R: Read + 'a>(
    compression: Compression,
    received: R,
) -> io::Result<Box<dyn Read + 'a>> {
    let unread = Rc::new(Cell::new(false));
    let received = Source {
        inner: received,
        failed: unread.clone(),
    };
    let decoder: Box<dyn Read + 'a> = match compression {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        Compression::Zstd => {
            let mut decoder = zstd::Decoder::new(received)?;
            decoder.window_log_max(crate::ZSTD_WINDOW_LOG)?;
            Box::new(decoder)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        Compression::Zstd => return Err(io::ErrorKind::Unsupported.into()),
        Compression::Xz => Box::new(lzma_rust2::XzReader::new_mem_limit(
            received,
            true,
            crate::XZ_MEMORY_KIB,
        )),
        // Parallel compressors write several streams one after another. The
        // decoder needs at most a few MiB.
        Compression::Bzip2 => Box::new(bzip2::read::MultiBzDecoder::new(received)),
        Compression::None => Box::new(received),
    };
    Ok(Box::new(Decoded { decoder, unread }))
}

struct Source<R> {
    inner: R,
    /// Whether the last read failed.
    failed: Rc<Cell<bool>>,
}

impl<R: Read> Read for Source<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let result = self.inner.read(buf);
        self.failed.set(result.is_err());
        result
    }
}

struct Decoded<'a> {
    decoder: Box<dyn Read + 'a>,
    unread: Rc<Cell<bool>>,
}

impl Read for Decoded<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.unread.set(false);
        self.decoder.read(buf).map_err(|err| {
            if self.unread.get() {
                return err;
            }
            io::Error::new(io::ErrorKind::InvalidData, err)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(compression: Compression, received: impl Read) -> io::Error {
        let mut decoder = decoded(compression, received).unwrap();
        decoder.read_to_end(&mut Vec::new()).unwrap_err()
    }

    #[test]
    fn what_a_decoder_refuses_is_invalid_data() {
        // Its header has a flag that no version of the format defines, and the right checksum.
        let xz = b"\xfd7zXZ\0\x01\x00\xbe\x23\xc2\x58rest of the stream";
        let cases = [
            (Compression::Xz, &xz[..]),
            (Compression::Xz, b"\xfd7z"),
            (Compression::Xz, b"garbage"),
            (Compression::Zstd, b"garbage"),
            (Compression::Bzip2, b"garbage"),
            (Compression::Bzip2, b"BZh9"),
        ];
        for (compression, bytes) in cases {
            let err = read(compression, bytes);
            assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
        }
    }

    #[test]
    fn what_can_not_be_received_keeps_its_kind() {
        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::ErrorKind::TimedOut.into())
            }
        }
        for compression in [
            Compression::Zstd,
            Compression::Xz,
            Compression::Bzip2,
            Compression::None,
        ] {
            assert_eq!(read(compression, Broken).kind(), io::ErrorKind::TimedOut);
        }
    }
}
