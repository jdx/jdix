//! The public Go module proxy delivers ZIPs. Build their canonical NARs
//! from file data without unpacking into a filesystem or invoking Go.

use super::{Json, Kind, Recipe, STORE, check_name};
use crate::{BuildError, Input};
use std::collections::BTreeSet;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use {
    jdix_store::source::{TarballLimits, nar_from_files},
    std::io::{self, BufReader, Read, Seek, SeekFrom},
    zip::{
        CompressionMethod, ZipArchive,
        read::{ArchiveOffset, Config},
    },
};

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod offline;
#[cfg(test)]
mod tests;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use offline::{GoProxyInput, GoProxyLimits};

const PROXY: &str = "https://proxy.golang.org/";

// Verified copied store identities of the gomod2nix Go module fetch script
// that strips .DS_Store (973b050adf35d7ed6cf47a6aef0e337729fc2739 through
// 6df2d275f3b204b528f41ae9679b30e08e183a70, and the preceding
// d7830bd5b2b18689bafb763f7198315831d082c6). The script is never run.
const FETCH_SCRIPTS: &[&str] = &[
    "q76cvp13zqrwsa3mg29zxf3171f15w2s-fetch.sh",
    "qyiynyc5g9vbwwwv4vni9h1l2dn46n35-fetch.sh",
];

/// Explicit host approval to request exact, publicly available Go modules
/// from proxy.golang.org. Supply only module and version pairs the host
/// allows sharing with that service.
#[derive(Clone, Debug, Default)]
pub struct PublicGoProxy {
    approved: BTreeSet<GoModule>,
    // Offline replay can only enable Go for producers selected at recording.
    recorded: Option<BTreeSet<String>>,
}

impl PublicGoProxy {
    pub fn new<'a>(
        versions: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Result<Self, BuildError> {
        versions
            .into_iter()
            .map(|(path, version)| {
                GoModule::new(path, version).ok_or_else(|| {
                    BuildError::Invalid("invalid public Go module or version".into())
                })
            })
            .collect::<Result<_, _>>()
            .map(|approved| Self {
                approved,
                recorded: None,
            })
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn restricted_to(&self, drvs: impl Iterator<Item = String>) -> Self {
        Self {
            approved: self.approved.clone(),
            recorded: Some(drvs.collect()),
        }
    }

    pub(crate) fn permits_derivation(&self, drv: &str) -> bool {
        self.recorded
            .as_ref()
            .is_none_or(|recorded| recorded.contains(drv))
    }

    pub(super) fn allows(&self, module: &GoModule) -> bool {
        self.approved.contains(module)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct GoModule {
    path: String,
    version: String,
}

impl GoModule {
    // Go module paths are slash-separated elements whose first element
    // is a dotted host-like name; it may be the whole path, as in
    // go.opencensus.io. Elements stay within the characters the proxy
    // escaping and the store snapshot layout handle.
    fn new(path: &str, version: &str) -> Option<Self> {
        let domain = path.split('/').next()?;
        let valid_domain = domain.contains('.')
            && domain.split('.').all(|label| {
                !label.is_empty()
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            });
        let valid_path = path.len() <= 4096
            && path.split('/').all(|part| {
                !part.is_empty()
                    && !part.starts_with('.')
                    && !part.ends_with('.')
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
            });
        let core = version.strip_prefix('v')?.split(['-', '+']).next()?;
        let valid_version = version.len() <= 255
            && version
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b))
            && core.split('.').count() == 3
            && core
                .split('.')
                .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
        (valid_domain && valid_path && valid_version).then(|| Self {
            path: path.into(),
            version: version.into(),
        })
    }

    fn url(&self) -> String {
        format!("{PROXY}{}.zip", self.proxy_path())
    }

    fn proxy_path(&self) -> String {
        format!("{}/@v/{}", escaped(&self.path), escaped(&self.version))
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn nar(&self, archive: impl Read) -> io::Result<Vec<u8>> {
        let limits = TarballLimits::default();
        let mut zip = tempfile::tempfile()?;
        let copied = io::copy(&mut archive.take(limits.nar_bytes as u64 + 1), &mut zip)?;
        if copied > limits.nar_bytes as u64 {
            return Err(invalid("Go module ZIP exceeds size limit"));
        }
        let mut archive = open_zip(BufReader::new(zip), limits)?;
        let prefix = format!("{}@{}/", self.path, self.version);
        let mut files = Vec::new();
        let mut remaining = limits.nar_bytes;
        for index in 0..archive.len() {
            let entry = archive.by_index(index)?;
            let name = std::str::from_utf8(entry.name_raw())
                .map_err(|_| invalid("invalid Go module ZIP path"))?;
            let path = name
                .strip_prefix(&prefix)
                .map(|path| path.strip_suffix('/').unwrap_or(path))
                .ok_or_else(|| invalid("incorrect Go module ZIP prefix"))?;
            if entry.is_dir() && path.is_empty() {
                continue;
            }
            if path
                .split('/')
                .any(|part| matches!(part, "" | "." | "..") || part.contains(['\\', '\0']))
            {
                return Err(invalid("invalid Go module ZIP path"));
            }
            let size = usize::try_from(entry.size())
                .map_err(|_| invalid("Go module ZIP exceeds size limit"))?;
            remaining = remaining
                .checked_sub(size)
                .and_then(|bytes| bytes.checked_sub(path.len()))
                .ok_or_else(|| invalid("Go module ZIP exceeds size limit"))?;
            if entry.is_dir() {
                continue;
            }
            if entry.is_symlink()
                || !matches!(entry.unix_mode().unwrap_or(0) & 0o170000, 0 | 0o100000)
                || !matches!(
                    entry.compression(),
                    CompressionMethod::Stored | CompressionMethod::Deflated
                )
            {
                return Err(invalid("unsupported Go module ZIP entry"));
            }
            if path
                .split('/')
                .any(|part| part.eq_ignore_ascii_case(".DS_Store"))
            {
                continue;
            }
            let path = path.to_owned();
            let mut contents = Vec::new();
            entry.take(size as u64 + 1).read_to_end(&mut contents)?;
            if contents.len() != size {
                return Err(invalid("incorrect Go module ZIP entry size"));
            }
            files.push((path, contents));
        }
        let nar = nar_from_files(
            files
                .iter()
                .map(|(path, bytes)| (path.as_str(), bytes.as_slice(), false)),
        )?;
        if nar.len() > limits.nar_bytes {
            return Err(invalid("Go module NAR exceeds size limit"));
        }
        Ok(nar)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn open_zip<R: Read + Seek>(mut reader: R, limits: TarballLimits) -> io::Result<ZipArchive<R>> {
    let (entries, directory_start) = zip_directory(&mut reader, limits.entries)?;
    let mut archive = ZipArchive::with_config(
        Config {
            archive_offset: ArchiveOffset::Known(0),
        },
        reader,
    )?;
    if archive.len() != entries || archive.central_directory_start() != directory_start {
        return Err(invalid("inconsistent Go module ZIP directory"));
    }
    archive.validate_header_consistency()?;
    Ok(archive)
}

// Go proxy module archives use the ordinary end-of-central-directory
// record. Bound the entry count before the ZIP reader allocates its index.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn zip_directory(mut reader: impl Read + Seek, max_entries: usize) -> io::Result<(usize, u64)> {
    let len = reader.seek(SeekFrom::End(0))?;
    let footer = len
        .checked_sub(22)
        .ok_or_else(|| invalid("incomplete Go module ZIP"))?;
    reader.seek(SeekFrom::Start(footer))?;
    let mut end = [0u8; 22];
    reader.read_exact(&mut end)?;
    let word = |at| u16::from_le_bytes([end[at], end[at + 1]]);
    let long = |at| {
        u64::from(u32::from_le_bytes([
            end[at],
            end[at + 1],
            end[at + 2],
            end[at + 3],
        ]))
    };
    let entries = usize::from(word(10));
    let size = long(12);
    let start = long(16);
    let zip64 = match footer.checked_sub(20) {
        Some(at) => {
            reader.seek(SeekFrom::Start(at))?;
            let mut locator = [0u8; 4];
            reader.read_exact(&mut locator)?;
            locator == *b"PK\x06\x07"
        }
        None => false,
    };
    if !end.starts_with(b"PK\x05\x06")
        || end[4..8] != [0; 4]
        || word(8) != word(10)
        || word(20) != 0
        || entries == usize::from(u16::MAX)
        || entries > max_entries
        || entries as u64 > size / 46
        || start.checked_add(size) != Some(footer)
        || zip64
    {
        return Err(invalid("unsupported Go module ZIP directory"));
    }
    reader.seek(SeekFrom::Start(0))?;
    Ok((entries, start))
}

pub(super) fn recipe(json: &Json, inputs: &BTreeSet<Input>) -> Option<Recipe> {
    let shell = json
        .builder
        .strip_prefix(STORE)?
        .strip_suffix("/bin/bash")?;
    if check_name(shell).is_err() {
        return None;
    }
    let script = match json.args.as_slice() {
        [flag, wrapper, script] if flag == "-e" => {
            let wrapper = wrapper.strip_prefix(STORE)?;
            if !wrapper.ends_with("-source-stdenv.sh")
                || check_name(wrapper).is_err()
                || !inputs.contains(&Input::Source(wrapper.to_owned()))
            {
                return None;
            }
            script.strip_prefix(STORE)?
        }
        // Before nixpkgs introduced source-stdenv.sh, mkDerivation passed a
        // builder script directly to `bash -e`; fetch.sh sources $stdenv/setup.
        [flag, script] if flag == "-e" => script.strip_prefix(STORE)?,
        _ => return None,
    };
    if !FETCH_SCRIPTS.contains(&script) || !inputs.contains(&Input::Source(script.to_owned())) {
        return None;
    }
    let module = GoModule::new(json.env.get("goPackagePath")?, json.env.get("version")?)?;
    let name = module.path.rsplit('/').next()?;
    if json.name != format!("{name}_{}", module.version) {
        return None;
    }
    Some(Recipe {
        urls: vec![module.url()],
        mirrors: None,
        kind: Kind::GoModule(module),
        fallback: false,
    })
}

fn escaped(part: &str) -> String {
    let mut text = String::new();
    for ch in part.chars() {
        if ch.is_ascii_uppercase() {
            text.push('!');
            text.push(ch.to_ascii_lowercase());
        } else {
            text.push(ch);
        }
    }
    text
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn invalid(reason: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}
