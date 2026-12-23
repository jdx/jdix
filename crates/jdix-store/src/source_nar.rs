//! Substitute one source tree, identified by its NAR hash.
use crate::identity::{self, append_nix32};
use crate::metadata::{path_hash, transfer_limit};
use crate::{CacheSource, Client, Compression, Error, MAX_INFO, open_narinfo};
use std::io::{self, Read};

impl Client {
    /// Open the uncompressed NAR of the source tree with this recursive
    /// SHA-256, substituted from a binary cache. The store path is computed
    /// from the digest and the name `source`, as Nix names a fetched tree,
    /// so the caller cannot ask for one path and get another's contents.
    ///
    /// The narinfo must be signed by a trusted key, name that path and
    /// digest and list no references, and the NAR may not exceed `max_nar`.
    /// A signed size over `max_nar` gives [Error::Limit], and so does a narinfo
    /// over [MAX_NARINFO_SIZE](crate::MAX_NARINFO_SIZE).
    /// The digest of the returned bytes is not checked yet: read them with
    /// [crate::source::TarballLimits::read_nar] before using any. The reader
    /// fails with [io::ErrorKind::InvalidData] unless the NAR ends at exactly
    /// the signed size, and decodes at most one byte more to find out.
    ///
    /// Return [io::ErrorKind::NotFound] from `fetch` for a definite miss.
    /// Only a missing narinfo gives `None`; every other failure is an error.
    pub fn open_source_nar<'a, R: Read + 'a>(
        &self,
        nar_sha256: [u8; 32],
        max_nar: u64,
        mut fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Option<Box<dyn Read + 'a>>, Error> {
        let path = identity::nar("source", nar_sha256, &[])?;
        let key = format!("{}.narinfo", path_hash(&path).ok_or(Error::InvalidPath)?);
        let Some((_, response)) = open_narinfo(&key, &mut [CacheSource::new(self, &mut fetch)])
            .map_err(|source| Error::Fetch {
                key: key.clone(),
                source,
            })?
        else {
            return Ok(None);
        };
        let mut text = String::new();
        response
            .take(MAX_INFO + 1)
            .read_to_string(&mut text)
            .map_err(|source| Error::Fetch { key, source })?;
        if text.len() as u64 > MAX_INFO {
            return Err(Error::Limit);
        }
        let refuse = |reason| Error::Metadata {
            path: path.clone(),
            reason,
        };
        let object = self.parse(&path, &text).map_err(refuse)?;
        let mut expected = String::from("sha256:");
        append_nix32(&mut expected, &nar_sha256);
        if object.nar_hash != expected {
            return Err(refuse("signed NAR hash is not the expected one"));
        }
        if !object.references.is_empty() {
            return Err(refuse("source tree has references"));
        }
        if object.nar_size > max_nar {
            return Err(Error::Limit);
        }
        let failed = |source| Error::Fetch {
            key: object.url.clone(),
            source,
        };
        // FileSize is unsigned, so bound the transfer without it.
        let transfer = fetch(&object.url)
            .map_err(failed)?
            .take(transfer_limit(object.nar_size));
        let nar: Box<dyn Read + 'a> = match object.compression {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Compression::Zstd => {
                let mut decoder = zstd::Decoder::new(transfer).map_err(failed)?;
                decoder
                    .window_log_max(crate::ZSTD_WINDOW_LOG)
                    .map_err(failed)?;
                Box::new(decoder)
            }
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            Compression::Zstd => return Err(failed(io::ErrorKind::Unsupported.into())),
            Compression::Xz => Box::new(lzma_rust2::XzReader::new_mem_limit(
                transfer,
                true,
                crate::XZ_MEMORY_KIB,
            )),
            Compression::Bzip2 => Box::new(bzip2::read::MultiBzDecoder::new(transfer)),
            Compression::None => Box::new(transfer),
        };
        Ok(Some(Box::new(SignedSize {
            inner: nar.take(object.nar_size + 1),
            size: object.nar_size,
            read: 0,
        })))
    }
}

// Reports the end of a NAR only at its signed size. The inner reader may
// give one byte more, which is never followed by a successful read.
struct SignedSize<R> {
    inner: R,
    size: u64,
    read: u64,
}

impl<R: Read> Read for SignedSize<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let invalid = |reason: &str| Err(io::Error::new(io::ErrorKind::InvalidData, reason));
        if buf.is_empty() {
            return Ok(0);
        }
        let count = self.inner.read(buf)?;
        self.read += count as u64;
        if self.read > self.size {
            return invalid("NAR exceeds its signed size");
        }
        if count == 0 && self.read < self.size {
            return invalid("NAR is shorter than its signed size");
        }
        Ok(count)
    }
}

#[cfg(test)]
mod tests;
