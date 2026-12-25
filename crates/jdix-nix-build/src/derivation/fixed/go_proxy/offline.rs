//! Snapshot exact Go proxy inputs for an offline Go toolchain.
use super::{BuildError, GoModule, PROXY, PublicGoProxy, invalid, unzip};
use crate::output::DigestWriter;
use base64::prelude::*;
use jdix_store::source::{TarballLimits, nar_from_files};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{self, Cursor, Read, Seek};
use zip::{CompressionMethod, ZipArchive};

#[cfg(test)]
mod tests;

const MAX_SUM_BYTES: usize = 1 << 20;
const MAX_ZIP_CONTENTS: usize = 256 << 20;
pub(in crate::derivation::fixed) const MAX_MOD_BYTES: usize = 16 << 20;

/// Resource bounds for preparing an offline public Go module proxy.
#[derive(Clone, Copy, Debug)]
pub struct GoProxyLimits {
    /// Maximum bytes in the canonical proxy directory NAR, up to 512 MiB.
    pub nar_bytes: usize,
    /// Maximum aggregate uncompressed ZIP file bytes to checksum, up to 256 MiB.
    pub zip_contents_bytes: usize,
}

impl Default for GoProxyLimits {
    fn default() -> Self {
        Self {
            nar_bytes: TarballLimits::default().nar_bytes,
            zip_contents_bytes: MAX_ZIP_CONTENTS,
        }
    }
}

/// A canonical NAR of a proxy directory containing verified Go module inputs.
#[derive(Debug)]
pub struct GoProxyInput {
    nar: Vec<u8>,
}

impl GoProxyInput {
    /// Stage these bytes as a read-only directory before pointing an isolated
    /// Go tool at it through a `file://` GOPROXY URL.
    pub fn nar(&self) -> &[u8] {
        &self.nar
    }
}

/// The checksums of one module version in a `go.sum`.
#[derive(Default)]
pub(in crate::derivation::fixed) struct Pins {
    pub(in crate::derivation::fixed) module: Option<[u8; 32]>,
    pub(in crate::derivation::fixed) zip: Option<[u8; 32]>,
}

impl PublicGoProxy {
    /// Prepare a proxy snapshot for exact versions in an authenticated
    /// `go.sum`. The host must explicitly approve every module/version pair.
    /// Each pinned module file and ZIP is verified using Go's h1 checksum.
    /// Version-only `.info` responses are synthesized from the approved
    /// versions. This snapshot serves exact versions for offline use.
    ///
    /// The transport controls redirects and timeouts. The result contains proxy
    /// inputs. A caller realizing a fixed vendor derivation must still verify
    /// the complete vendor output against its own pin.
    pub fn prepare_offline<R: Read>(
        &self,
        go_sum: &str,
        limits: GoProxyLimits,
        mut fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<GoProxyInput, BuildError> {
        let archive_limits = TarballLimits::default();
        if limits.nar_bytes > archive_limits.nar_bytes
            || limits.zip_contents_bytes > MAX_ZIP_CONTENTS
        {
            return Err(BuildError::Invalid("invalid Go proxy limits".into()));
        }
        let entries = self.offline_pins(go_sum)?;
        // Validate all escaped paths, implied directories and NAR framing
        // before the transport sees any approved module name.
        let layout_size = {
            let paths: Vec<_> = entries
                .iter()
                .flat_map(|(module, pins)| {
                    let path = module.proxy_path();
                    [
                        Some(format!("{path}.info")),
                        Some(format!("{path}.mod")),
                        pins.zip.map(|_| format!("{path}.zip")),
                    ]
                    .into_iter()
                    .flatten()
                })
                .collect();
            nar_from_files(paths.iter().map(|path| (path.as_str(), &b""[..], false)))?.len()
        };
        let mut remaining = charge(limits.nar_bytes, layout_size)?;
        let mut expanded = limits.zip_contents_bytes;
        let mut files = Vec::new();
        for (module, pins) in entries {
            let path = module.proxy_path();
            let info = serde_json::to_vec(&serde_json::json!({"Version": module.version}))?;
            remaining = charge(remaining, info.len().next_multiple_of(8))?;
            files.push((format!("{path}.info"), info));

            let mod_path = format!("{path}.mod");
            let contents = download(&mut fetch, &mod_path, remaining.min(MAX_MOD_BYTES))?;
            if GoModule::file_hash(&contents) != pins.module.expect("validated module pin") {
                return Err(checksum_error(&mod_path));
            }
            remaining = charge(remaining, contents.len().next_multiple_of(8))?;
            files.push((mod_path, contents));

            if let Some(pin) = pins.zip {
                let zip_path = format!("{path}.zip");
                let bytes = download(&mut fetch, &zip_path, remaining)?;
                let mut zip = unzip::open(Cursor::new(&bytes), archive_limits.entries, false)?;
                let actual = module.zip_hash(&mut zip, &mut expanded)?;
                if actual != pin {
                    return Err(checksum_error(&zip_path));
                }
                remaining = charge(remaining, bytes.len().next_multiple_of(8))?;
                files.push((zip_path, bytes));
            }
        }
        let nar = nar_from_files(
            files
                .iter()
                .map(|(path, bytes)| (path.as_str(), bytes.as_slice(), false)),
        )?;
        charge(limits.nar_bytes, nar.len())?;
        Ok(GoProxyInput { nar })
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn check_go_sum(&self, go_sum: &str) -> Result<(), BuildError> {
        self.offline_pins(go_sum).map(drop)
    }

    fn offline_pins(&self, go_sum: &str) -> Result<BTreeMap<GoModule, Pins>, BuildError> {
        Self::parse_pins(go_sum, |module| self.allows(module))
    }

    fn parse_pins(
        go_sum: &str,
        approved: impl Fn(&GoModule) -> bool,
    ) -> Result<BTreeMap<GoModule, Pins>, BuildError> {
        let pins = GoModule::pins(go_sum, approved)?;
        if pins.values().any(|entry| entry.module.is_none()) {
            return Err(BuildError::Invalid(
                "go.sum is missing a go.mod checksum".into(),
            ));
        }
        Ok(pins)
    }
}

impl GoModule {
    /// The checksums in a `go.sum`, which may lack some of those it needs.
    pub(in crate::derivation::fixed) fn pins(
        go_sum: &str,
        approved: impl Fn(&Self) -> bool,
    ) -> Result<BTreeMap<Self, Pins>, BuildError> {
        if go_sum.len() > MAX_SUM_BYTES {
            return Err(BuildError::Invalid("go.sum exceeds size limit".into()));
        }
        let mut pins = BTreeMap::<GoModule, Pins>::new();
        for (index, line) in go_sum.lines().enumerate() {
            if line.trim_ascii().is_empty() {
                continue;
            }
            let invalid_line = || BuildError::Invalid(format!("invalid go.sum line {}", index + 1));
            let mut fields = line.split_ascii_whitespace();
            let (Some(path), Some(version), Some(hash), None) =
                (fields.next(), fields.next(), fields.next(), fields.next())
            else {
                return Err(invalid_line());
            };
            let module_file = version.ends_with("/go.mod");
            let version = version.strip_suffix("/go.mod").unwrap_or(version);
            let module = GoModule::new(path, version).ok_or_else(invalid_line)?;
            if !approved(&module) {
                return Err(BuildError::Unsupported(
                    "go.sum contains a module version without host approval".into(),
                ));
            }
            let digest = hash
                .strip_prefix("h1:")
                .filter(|hash| hash.len() == 44)
                .and_then(|hash| BASE64_STANDARD.decode(hash).ok())
                .and_then(|digest| digest.try_into().ok())
                .ok_or_else(invalid_line)?;
            let entry = pins.entry(module).or_default();
            let slot = if module_file {
                &mut entry.module
            } else {
                &mut entry.zip
            };
            if slot.replace(digest).is_some_and(|old| old != digest) {
                return Err(invalid_line());
            }
        }
        Ok(pins)
    }

    /// A hash as `go.sum` has it.
    pub(in crate::derivation::fixed) fn sum(hash: &[u8; 32]) -> String {
        format!("h1:{}", BASE64_STANDARD.encode(hash))
    }

    /// Go's h1 of a `go.mod` file.
    pub(in crate::derivation::fixed) fn file_hash(contents: &[u8]) -> [u8; 32] {
        let mut hash = Sha256::new();
        summary_line(&mut hash, "go.mod", &Sha256::digest(contents));
        hash.finalize().into()
    }

    /// Go's h1 sorts full ZIP names and hashes each name beside its content digest.
    /// <https://pkg.go.dev/golang.org/x/mod/sumdb/dirhash#Hash1>
    pub(in crate::derivation::fixed) fn zip_hash<R: Read + Seek>(
        &self,
        archive: &mut ZipArchive<R>,
        remaining: &mut usize,
    ) -> io::Result<[u8; 32]> {
        let prefix = format!("{self}/");
        let mut hashes = BTreeMap::new();
        for index in 0..archive.len() {
            let entry = archive.by_index(index)?;
            let name = std::str::from_utf8(entry.name_raw())
                .map_err(|_| invalid("invalid Go module ZIP path"))?;
            let path = name
                .strip_prefix(&prefix)
                .ok_or_else(|| invalid("incorrect Go module ZIP prefix"))?;
            let directory = entry.is_dir();
            let path = path.strip_suffix('/').unwrap_or(path);
            if !(directory && path.is_empty())
                && path.split('/').any(|part| {
                    matches!(part, "" | "." | "..")
                        || part.contains('\\')
                        || part.chars().any(char::is_control)
                })
            {
                return Err(invalid("invalid Go module ZIP path"));
            }
            let kind = entry.unix_mode().unwrap_or(0) & 0o170000;
            if (directory && !matches!(kind, 0 | 0o040000))
                || (!directory && !matches!(kind, 0 | 0o100000))
                || !matches!(
                    entry.compression(),
                    CompressionMethod::Stored | CompressionMethod::Deflated
                )
            {
                return Err(invalid("unsupported Go module ZIP entry"));
            }
            let size = usize::try_from(entry.size())
                .map_err(|_| invalid("Go module ZIP exceeds size limit"))?;
            *remaining = remaining
                .checked_sub(size)
                .ok_or_else(|| invalid("Go module ZIPs exceed aggregate checksum byte limit"))?;
            let name = name.to_owned();
            let mut hash = Sha256::new();
            let read = io::copy(
                &mut entry.take(size as u64 + 1),
                &mut DigestWriter(&mut hash),
            )?;
            if read != size as u64 || (directory && size != 0) {
                return Err(invalid("incorrect Go module ZIP entry size"));
            }
            if hashes.insert(name, hash.finalize()).is_some() {
                return Err(invalid("duplicate Go module ZIP entry"));
            }
        }
        let mut summary = Sha256::new();
        for (name, hash) in hashes {
            summary_line(&mut summary, &name, &hash);
        }
        Ok(summary.finalize().into())
    }
}

impl crate::LocalFlake {
    /// Return the distinct module@version pairs in an independently reviewed
    /// root go.sum. Supply a trusted SHA-256 of the exact file bytes, never a
    /// pin computed automatically from the project. Approving this list for
    /// public proxy access discloses all its names, including metadata-only pins.
    pub fn reviewed_go_modules(&self, expected: [u8; 32]) -> Result<Vec<String>, BuildError> {
        use jdix_store::source::{Entry, LargeSource};

        let source = LargeSource::verify(self.read_nar()?, self.nar_hash())?;
        let Some((_, Entry::Regular { contents, .. })) =
            source.read_dir("")?.find(|(name, _)| *name == b"go.sum")
        else {
            return Err(BuildError::Invalid(
                "expected a regular root go.sum in the snapshot".into(),
            ));
        };
        if contents.len() > MAX_SUM_BYTES {
            return Err(BuildError::Invalid("go.sum exceeds size limit".into()));
        }
        let contents = contents.bytes()?;
        if Sha256::digest(contents)[..] != expected {
            return Err(BuildError::Invalid(
                "root go.sum does not match the reviewed SHA-256".into(),
            ));
        }
        let text = std::str::from_utf8(contents)
            .map_err(|_| BuildError::Invalid("expected UTF-8 go.sum".into()))?;
        let pins = PublicGoProxy::parse_pins(text, |_| true)?;
        Ok(pins.into_keys().map(|module| module.to_string()).collect())
    }
}

fn charge(remaining: usize, bytes: usize) -> Result<usize, BuildError> {
    remaining
        .checked_sub(bytes)
        .ok_or_else(|| BuildError::Invalid("Go proxy snapshot exceeds byte limit".into()))
}

fn download<R: Read>(
    fetch: &mut impl FnMut(&str) -> io::Result<R>,
    path: &str,
    limit: usize,
) -> Result<Vec<u8>, BuildError> {
    let url = format!("{PROXY}{path}");
    let mut bytes = Vec::new();
    fetch(&url)
        .and_then(|body| body.take(limit as u64 + 1).read_to_end(&mut bytes))
        .map_err(|source| BuildError::fetch(&url, source))?;
    charge(limit, bytes.len())?;
    Ok(bytes)
}

fn checksum_error(path: &str) -> BuildError {
    BuildError::Invalid(format!("Go module checksum mismatch for {path}"))
}

fn summary_line(summary: &mut Sha256, name: &str, hash: &[u8]) {
    summary.update(hex::encode(hash));
    summary.update(b"  ");
    summary.update(name.as_bytes());
    summary.update(b"\n");
}
