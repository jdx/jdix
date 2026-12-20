//! Serialize the local nixpkgs snapshot and stage it for official Nix.
use sha2::{Digest, Sha256};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

fn token(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend((bytes.len() as u64).to_le_bytes());
    out.extend(bytes);
    out.resize(out.len().next_multiple_of(8), 0);
}

fn dump(out: &mut Vec<u8>, path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    token(out, b"(");
    token(out, b"type");
    if meta.file_type().is_symlink() {
        token(out, b"symlink");
        token(out, b"target");
        token(out, fs::read_link(path)?.as_os_str().as_bytes());
    } else if meta.is_file() {
        token(out, b"regular");
        if meta.permissions().mode() & 0o100 != 0 {
            token(out, b"executable");
            token(out, b"");
        }
        token(out, b"contents");
        token(out, &fs::read(path)?);
    } else if meta.is_dir() {
        token(out, b"directory");
        let mut names: Vec<_> = fs::read_dir(path)?
            .map(|e| e.map(|e| e.file_name()))
            .collect::<io::Result<_>>()?;
        names.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
        for name in names {
            token(out, b"entry");
            token(out, b"(");
            token(out, b"name");
            token(out, name.as_bytes());
            token(out, b"node");
            dump(out, &path.join(&name))?;
            token(out, b")");
        }
    } else {
        return Err(io::Error::other(format!(
            "unsupported file type at {}",
            path.display()
        )));
    }
    token(out, b")");
    Ok(())
}

fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | (u32::from(*b) << (16 - 8 * i)));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(TABLE[(n >> (18 - 6 * i)) as usize & 63] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// The NAR serialization of a tree and its SRI SHA-256 narHash.
pub fn nar(path: &Path) -> io::Result<(Vec<u8>, String)> {
    let mut out = Vec::with_capacity(256 << 20);
    token(&mut out, b"nix-archive-1");
    dump(&mut out, path)?;
    let hash = format!("sha256-{}", base64(&Sha256::digest(&out)));
    Ok((out, hash))
}

/// Mirror a tree with hard links, falling back to copies across devices.
/// The runtime mounts the result read-only. Nix copies it into its store.
pub fn link_tree(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let (source, target) = (entry.path(), to.join(entry.file_name()));
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(&source)?, &target)?;
        } else if kind.is_dir() {
            link_tree(&source, &target)?;
        } else if fs::hard_link(&source, &target).is_err() {
            fs::copy(&source, &target)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_sri_base64_and_hashes_the_nar_of_a_file() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("hello");
        fs::write(&file, "hello\n").unwrap();
        // A 120-byte NAR. The full nixpkgs hash is checked by official Nix too.
        let (bytes, hash) = nar(&file).unwrap();
        assert_eq!(bytes.len(), 120);
        assert_eq!(hash, "sha256-HDfQGvQL4ugGkd48w99EN3ppmvuxfGjwgJZLL9Bx/BM=");
    }
}
