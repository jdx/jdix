use crate::BuildError;
use memchr::memmem::Finder;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

/// Hash sorted relative paths, entry kinds, file and directory modes and payloads. Links
/// contribute their targets as written, never the target file's contents.
pub(super) fn digest(root: &Path, inputs: &[PathBuf]) -> Result<[u8; 32], BuildError> {
    if !root
        .symlink_metadata()
        .is_ok_and(|m| m.is_file() || m.is_dir())
    {
        return Err(BuildError::Output(root.into()));
    }
    let mut roots = inputs.to_vec();
    roots.push(root.to_owned());
    let mut hash = Sha256::new();
    hash.update(b"mise-pkg-private-tree-v1");
    let work = root.with_file_name("work");
    let work = work.as_os_str().as_encoded_bytes();
    let forbidden = [Finder::new(work), Finder::new(b"/nix/store/")];
    let overlap = work.len().max(b"/nix/store/".len()) - 1;
    let mut buffer = vec![0; 16384 + overlap];
    let mut pending = vec![root.to_owned()];
    while let Some(path) = pending.pop() {
        let meta = path.symlink_metadata()?;
        let relative = path
            .strip_prefix(root)
            .unwrap()
            .as_os_str()
            .as_encoded_bytes();
        hash.update((relative.len() as u64).to_le_bytes());
        hash.update(relative);
        if meta.is_dir() {
            hash.update(b"d");
            hash_mode(&mut hash, &meta);
            let mut children = fs::read_dir(&path)?
                .map(|entry| entry.map(|e| e.path()))
                .collect::<Result<Vec<_>, _>>()?;
            children.sort_unstable();
            pending.extend(children);
        } else if meta.is_symlink() {
            crate::paths::resolve(&path, &roots).map_err(|_| BuildError::Output(path.clone()))?;
            let target = fs::read_link(path)?;
            let bytes = target.as_os_str().as_encoded_bytes();
            hash.update(b"l");
            hash.update((bytes.len() as u64).to_le_bytes());
            hash.update(bytes);
        } else if meta.is_file() {
            hash.update(b"f");
            hash_mode(&mut hash, &meta);
            hash.update(meta.len().to_le_bytes());
            let mut file = File::open(&path)?;
            let mut total = 0;
            let mut kept = 0;
            loop {
                let n = file.read(&mut buffer[kept..])?;
                if n == 0 {
                    break;
                }
                let end = kept + n;
                if forbidden
                    .iter()
                    .any(|needle| needle.find(&buffer[..end]).is_some())
                {
                    return Err(BuildError::Output(path));
                }
                hash.update(&buffer[kept..end]);
                // Carry partial matches across reads, even after a short read.
                kept = end.min(overlap);
                buffer.copy_within(end - kept..end, 0);
                total += n as u64;
            }
            if total != meta.len() {
                return Err(BuildError::Output(path));
            }
        } else {
            return Err(BuildError::Output(path));
        }
    }
    Ok(hash.finalize().into())
}

fn hash_mode(hash: &mut Sha256, meta: &fs::Metadata) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        hash.update(meta.permissions().mode().to_le_bytes());
    }
    #[cfg(not(unix))]
    hash.update([u8::from(meta.permissions().readonly())]);
}
