//! Decode in memory. Tar names are keys only, never extraction destinations.
use super::{MaterializeError as Error, Result};
use std::collections::BTreeMap;
use std::io::{Cursor, Read};
use zip::{CompressionMethod, ZipArchive};

const MAX_TAR: u64 = 256 * 1024 * 1024;
const MAX_ENTRIES: usize = 100_000;

pub(super) struct Archive {
    info: Option<Vec<u8>>,
    payload: Vec<u8>,
}

pub(super) struct File<'a> {
    pub bytes: &'a [u8],
    pub executable: bool,
    pub target: Option<String>,
}

pub(super) type Files<'a> = BTreeMap<String, File<'a>>;

fn bounded(reader: impl Read, limit: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(Error::Limit);
    }
    Ok(bytes)
}

impl Archive {
    pub fn parse(filename: &str, bytes: &[u8]) -> Result<Self> {
        if filename.ends_with(".tar.bz2") {
            let mut decoder = bzip2::bufread::BzDecoder::new(bytes);
            let payload = bounded(&mut decoder, MAX_TAR)?;
            if !decoder.into_inner().is_empty() {
                return Err(Error::Format);
            }
            return Ok(Self {
                info: None,
                payload,
            });
        }
        let id = filename.strip_suffix(".conda").ok_or(Error::Format)?;
        let mut zip = ZipArchive::new(Cursor::new(bytes))?;
        if zip.len() != 3 || zip.has_duplicate_names() || zip.has_overlapping_entries()? {
            return Err(Error::Format);
        }
        let metadata = bounded(zip.by_name("metadata.json")?, 4096)?;
        let metadata: serde_json::Value = serde_json::from_slice(&metadata)?;
        if metadata["conda_pkg_format_version"] != 2 {
            return Err(Error::Format);
        }
        let mut component = |prefix: &str, limit| {
            let member = zip.by_name(&format!("{prefix}-{id}.tar.zst"))?;
            if member.compression() != CompressionMethod::Stored {
                return Err(Error::Format);
            }
            let mut decoder = zstd::stream::Decoder::new(member)?;
            decoder.window_log_max(27)?;
            bounded(decoder, limit)
        };
        let info = component("info", MAX_TAR)?;
        let payload = component("pkg", MAX_TAR - info.len() as u64)?;
        Ok(Self {
            info: Some(info),
            payload,
        })
    }

    pub fn files(&self) -> Result<Files<'_>> {
        let mut files = Files::new();
        if let Some(info) = &self.info {
            add_tar(&mut files, info, Some(true))?;
        }
        add_tar(&mut files, &self.payload, self.info.as_ref().map(|_| false))?;
        Ok(files)
    }
}

fn add_tar<'a>(files: &mut Files<'a>, bytes: &'a [u8], info: Option<bool>) -> Result<()> {
    let mut tar = tar::Archive::new(bytes);
    let mut end = 0;
    // Apply GNU and PAX long names before validating the effective path.
    // Never unpack or read sparse entries, even if their logical size is huge.
    for entry in tar.entries()? {
        let entry = entry?;
        let path = entry.path_bytes();
        let path = std::str::from_utf8(&path).map_err(|_| Error::Format)?;
        let kind = entry.header().entry_type();
        let path = if kind.is_dir() {
            path.strip_suffix('/').unwrap_or(path)
        } else {
            path
        };
        if path.len() > 4096
            || path.contains('\0')
            || path.contains('\\')
            || path.split('/').any(|part| matches!(part, "" | "." | ".."))
        {
            return Err(Error::Format);
        }
        let metadata = path == "info" || path.starts_with("info/");
        if info.is_some_and(|expected| expected != metadata) {
            // Some .conda writers put inert license metadata and its parent
            // directories in the payload tar. Never install these entries.
            let license = path.starts_with("info/licenses/");
            let license_dir =
                kind.is_dir() && (license || matches!(path, "info" | "info/licenses"));
            if !(license_dir || kind.is_file() && license) {
                return Err(Error::Format);
            }
        }
        super::check_policy(path)?;
        let start = usize::try_from(entry.raw_file_position()).map_err(|_| Error::Limit)?;
        let size = usize::try_from(entry.size()).map_err(|_| Error::Limit)?;
        end = start.checked_add(size).ok_or(Error::Limit)?;
        let contents = bytes.get(start..end).ok_or(Error::Format)?;
        if kind.is_dir() && size == 0 {
            continue;
        }
        let target = match entry.link_name_bytes() {
            None if kind.is_file() => None,
            Some(name) if kind.is_symlink() && size == 0 && !path.starts_with("info/") => {
                let name = std::str::from_utf8(&name).map_err(|_| Error::Format)?;
                if matches!(name, "" | "." | "..")
                    || name.len() > 255
                    || name.contains(['/', '\\', '\0'])
                {
                    return Err(Error::Unsupported("non-sibling symlink"));
                }
                Some(name.to_owned())
            }
            _ => return Err(Error::Unsupported("tar link or special entry")),
        };
        if files.len() >= MAX_ENTRIES {
            return Err(Error::Limit);
        }
        let file = File {
            bytes: contents,
            target,
            executable: entry.header().mode()? & 0o111 != 0,
        };
        if files.insert(path.to_owned(), file).is_some() {
            return Err(Error::Format);
        }
    }
    if !bytes.len().is_multiple_of(512)
        || bytes.len() < end.next_multiple_of(512) + 1024
        || bytes[end..].iter().any(|&byte| byte != 0)
    {
        return Err(Error::Format);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_special_entries_and_unsafe_names_before_writing() {
        for (name, kind) in [
            ("../outside", tar::EntryType::Regular),
            ("/absolute", tar::EntryType::Regular),
            ("a//b", tar::EntryType::Regular),
            ("bin/tool", tar::EntryType::Symlink),
            ("bin/tool", tar::EntryType::Link),
            ("bin/tool", tar::EntryType::Fifo),
        ] {
            let mut header = tar::Header::new_ustar();
            header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
            header.set_entry_type(kind);
            header.set_mode(0o644);
            header.set_size(0);
            header.set_cksum();
            let mut tar = tar::Builder::new(Vec::new());
            tar.append(&header, std::io::empty()).unwrap();
            let data = tar.into_inner().unwrap();
            assert!(add_tar(&mut Files::new(), &data, None).is_err(), "{name}");
        }
    }

    #[test]
    fn payload_accepts_license_files_and_their_parent_directories() {
        use tar::EntryType::{Directory, Regular, Symlink};
        for (path, kind, accepted) in [
            ("info/", Directory, true),
            ("info/licenses/", Directory, true),
            ("info/licenses/pkg/", Directory, true),
            ("info/licenses/pkg/LICENSE", Regular, true),
            ("info/licenses/LICENSE", Symlink, false),
            ("info/recipe/", Directory, false),
            ("info/licenses/../index.json", Regular, false),
            ("info/licenses-other/file", Regular, false),
            ("info/index.json", Regular, false),
            ("info/paths.json", Regular, false),
        ] {
            let mut tar = tar::Builder::new(Vec::new());
            tar.append_pax_extensions([("path", path.as_bytes())])
                .unwrap();
            let mut header = tar::Header::new_ustar();
            header.set_entry_type(kind);
            header.set_size(0);
            header.set_mode(0o644);
            tar.append_data(&mut header, "placeholder", std::io::empty())
                .unwrap();
            let bytes = tar.into_inner().unwrap();
            assert_eq!(
                add_tar(&mut Files::new(), &bytes, Some(false)).is_ok(),
                accepted,
                "{path}"
            );
        }
    }

    #[test]
    fn validates_the_effective_pax_path() {
        for path in [
            "include/safe.h",
            "../escape",
            "etc/conda/activate.d/hook.sh",
        ] {
            let mut tar = tar::Builder::new(Vec::new());
            tar.append_pax_extensions([("path", path.as_bytes())])
                .unwrap();
            let mut header = tar::Header::new_ustar();
            header.set_size(1);
            header.set_mode(0o644);
            tar.append_data(&mut header, "placeholder", &b"x"[..])
                .unwrap();
            let data = tar.into_inner().unwrap();
            let mut files = Files::new();
            let result = add_tar(&mut files, &data, None);
            if path == "include/safe.h" {
                result.unwrap();
                assert_eq!(files[path].bytes, b"x");
            } else {
                assert!(result.is_err());
            }
        }
    }

    #[test]
    fn bounded_reader_rejects_the_first_excess_byte() {
        assert_eq!(bounded(&b"abc"[..], 3).unwrap(), b"abc");
        assert!(matches!(bounded(&b"abcd"[..], 3), Err(Error::Limit)));
    }

    // Property tests. Run longer with `mise run fuzz` or `PROPTEST_CASES=100000`.
    mod fuzz {
        use super::*;
        use proptest::collection::{btree_map, vec};
        use proptest::prelude::*;
        use proptest::sample::Index;
        use std::io::Write;

        type Entries = BTreeMap<String, Vec<u8>>;

        fn entries() -> impl Strategy<Value = Entries> {
            btree_map(
                "[a-z]{1,6}(/[a-z]{1,6}){0,2}",
                vec(any::<u8>(), 0..64),
                0..4,
            )
        }

        fn tar(entries: &Entries, pax: bool) -> Vec<u8> {
            let mut tar = tar::Builder::new(Vec::new());
            for (path, bytes) in entries {
                let mut header = tar::Header::new_ustar();
                header.set_entry_type(tar::EntryType::Regular);
                header.set_mode(0o644);
                header.set_size(bytes.len() as u64);
                if pax {
                    tar.append_pax_extensions([("path", path.as_bytes())])
                        .unwrap();
                    tar.append_data(&mut header, "placeholder", bytes.as_slice())
                        .unwrap();
                } else {
                    tar.append_data(&mut header, path, bytes.as_slice())
                        .unwrap();
                }
            }
            tar.into_inner().unwrap()
        }

        fn conda(info: &[u8], payload: &[u8]) -> Vec<u8> {
            use zip::{ZipWriter, write::SimpleFileOptions};
            let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
            let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
            zip.start_file("metadata.json", stored).unwrap();
            zip.write_all(br#"{"conda_pkg_format_version":2}"#).unwrap();
            for (component, bytes) in [("info", info), ("pkg", payload)] {
                zip.start_file(format!("{component}-x-1-0.tar.zst"), stored)
                    .unwrap();
                zip.write_all(&zstd::stream::encode_all(bytes, 1).unwrap())
                    .unwrap();
            }
            zip.finish().unwrap().into_inner()
        }

        fn mutate(bytes: &mut [u8], edits: &[(Index, u8)]) {
            for (at, value) in edits {
                if !bytes.is_empty() {
                    bytes[at.index(bytes.len())] = *value;
                }
            }
        }

        /// Accepted entries borrow the input and have safe relative names.
        fn check_accepted(files: &Files<'_>, input: &[u8]) {
            let range = input.as_ptr_range();
            for (path, file) in files {
                assert!(
                    !path.starts_with('/')
                        && path.split('/').all(|p| !matches!(p, "" | "." | "..")),
                    "{path:?}"
                );
                let inner = file.bytes.as_ptr_range();
                assert!(
                    file.bytes.is_empty() || range.start <= inner.start && inner.end <= range.end
                );
            }
        }

        proptest! {
            #[test]
            fn fuzz_generated_tars_round_trip(entries in entries(), pax in any::<bool>()) {
                // add_tar refuses keys the install policy rejects, such as
                // menu/ and etc/conda/, which the generator can spell.
                prop_assume!(
                    entries
                        .keys()
                        .all(|k| crate::materialize::check_policy(k).is_ok())
                );
                let bytes = tar(&entries, pax);
                let mut files = Files::new();
                add_tar(&mut files, &bytes, None).unwrap();
                check_accepted(&files, &bytes);
                prop_assert_eq!(files.len(), entries.len());
                for (path, contents) in &entries {
                    prop_assert_eq!(files[path].bytes, contents.as_slice());
                }
            }

            #[test]
            fn fuzz_mutated_tars_never_panic(
                entries in entries(),
                pax in any::<bool>(),
                edits in vec((any::<Index>(), any::<u8>()), 1..8),
            ) {
                let mut bytes = tar(&entries, pax);
                mutate(&mut bytes, &edits);
                let mut files = Files::new();
                if add_tar(&mut files, &bytes, Some(false)).is_ok() {
                    check_accepted(&files, &bytes);
                }
            }

            #[test]
            fn fuzz_mutated_conda_archives_never_panic(
                info in entries(),
                payload in entries(),
                edits in vec((any::<Index>(), any::<u8>()), 1..8),
            ) {
                let info: Entries = info.into_iter().map(|(k, v)| (format!("info/{k}"), v)).collect();
                let mut bytes = conda(&tar(&info, false), &tar(&payload, false));
                mutate(&mut bytes, &edits);
                if let Ok(archive) = Archive::parse("x-1-0.conda", &bytes)
                    && let Ok(files) = archive.files()
                {
                    let _ = files.len();
                }
            }

            #[test]
            fn fuzz_random_archives_never_panic(bytes in vec(any::<u8>(), 0..1024), modern in any::<bool>()) {
                let name = if modern { "x-1-0.conda" } else { "x-1-0.tar.bz2" };
                if let Ok(archive) = Archive::parse(name, &bytes) {
                    let _ = archive.files();
                }
            }
        }
    }
}
