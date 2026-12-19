//! Local outputs: store entries with no signed proof, such as an output
//! built and published here, or an input imported for a build that writes
//! in place. Nothing signed lists their references, so they are kept, and
//! so is every object whose hash part appears anywhere in their file
//! contents, entry names or link targets, as Nix finds the references of
//! what it builds. A scan can
//! only keep more objects, never make removing another one unsafe.
use crate::Object;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

/// The length of a store path's hash part.
const HASH: usize = 32;
const CHUNK: usize = 64 << 10;

fn is_hash_byte(byte: u8) -> bool {
    matches!(byte, b'0'..=b'9' | b'a'..=b'd' | b'f'..=b'n' | b'p'..=b's' | b'v'..=b'z')
}

/// Every object by its hash part.
pub(super) fn by_hash<'a>(
    objects: impl IntoIterator<Item = &'a Object>,
) -> HashMap<&'a [u8], &'a Object> {
    objects
        .into_iter()
        .filter_map(|object| {
            let name = object.store_path.strip_prefix(crate::metadata::PREFIX)?;
            Some((name.as_bytes().get(..HASH)?, object))
        })
        .collect()
}

/// Add to `found` every object of `known` whose hash part is in `bytes`.
/// `carried` leading bytes were already checked as part of an earlier
/// buffer.
fn scan<'a>(
    bytes: &[u8],
    carried: usize,
    known: &HashMap<&'a [u8], &'a Object>,
    found: &mut HashMap<&'a str, &'a Object>,
) {
    let mut run = 0;
    for (end, &byte) in bytes.iter().enumerate() {
        run = if is_hash_byte(byte) { run + 1 } else { 0 };
        if run >= HASH && end >= carried {
            let window = &bytes[end + 1 - HASH..=end];
            if let Some(object) = known.get(window) {
                found.insert(&object.store_path, object);
            }
        }
    }
}

/// The objects of `known` that the tree at `path` refers to. Links are
/// read, never followed.
pub(super) fn references<'a>(
    path: &Path,
    known: &HashMap<&'a [u8], &'a Object>,
) -> io::Result<Vec<&'a Object>> {
    let mut found = HashMap::new();
    let mut pending: Vec<PathBuf> = vec![path.to_owned()];
    let context = |path: &Path, error: io::Error| {
        io::Error::new(
            error.kind(),
            format!(
                "cannot scan local output {} for references: {error}",
                path.display()
            ),
        )
    };
    while let Some(path) = pending.pop() {
        let meta = path.symlink_metadata().map_err(|e| context(&path, e))?;
        if meta.is_symlink() {
            let target = fs::read_link(&path).map_err(|e| context(&path, e))?;
            scan(target.as_os_str().as_encoded_bytes(), 0, known, &mut found);
        } else if meta.is_dir() {
            for entry in fs::read_dir(&path).map_err(|e| context(&path, e))? {
                let entry = entry.map_err(|e| context(&path, e))?;
                // Entry names are in the NAR too.
                scan(entry.file_name().as_encoded_bytes(), 0, known, &mut found);
                pending.push(entry.path());
            }
        } else if meta.is_file() {
            let mut file = File::open(&path).map_err(|e| context(&path, e))?;
            let mut buffer = vec![0; HASH - 1 + CHUNK];
            let mut carried = 0;
            loop {
                let read = file
                    .read(&mut buffer[carried..])
                    .map_err(|e| context(&path, e))?;
                if read == 0 {
                    break;
                }
                let filled = carried + read;
                scan(&buffer[..filled], carried, known, &mut found);
                let keep = filled.min(HASH - 1);
                buffer.copy_within(filled - keep..filled, 0);
                carried = keep;
            }
        }
    }
    let mut found: Vec<_> = found.into_values().collect();
    found.sort_unstable_by(|a, b| a.store_path.cmp(&b.store_path));
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hash_part_split_across_reads_is_found() {
        let hash = "0123456789abcdfghijklmnpqrsvwxyz";
        let object = Object {
            store_path: format!("/nix/store/{hash}-dep"),
            nar_hash: String::new(),
            nar_size: 1,
            references: vec![],
            url: String::new(),
            compression: crate::Compression::None,
            file_hash: String::new(),
            file_size: 1,
        };
        let known = by_hash([&object]);
        let temp = tempfile::tempdir().unwrap();
        let mut text = vec![b'.'; CHUNK - 10];
        text.extend_from_slice(format!("/nix/store/{hash}-dep/lib").as_bytes());
        fs::write(temp.path().join("file"), &text).unwrap();
        assert_eq!(references(temp.path(), &known).unwrap(), [&object]);
        fs::write(temp.path().join("file"), "no reference here").unwrap();
        std::os::unix::fs::symlink(format!("../{hash}-dep/bin"), temp.path().join("link")).unwrap();
        assert_eq!(references(temp.path(), &known).unwrap(), [&object]);
        fs::remove_file(temp.path().join("link")).unwrap();
        assert!(references(temp.path(), &known).unwrap().is_empty());
    }
}
