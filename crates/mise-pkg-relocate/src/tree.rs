use crate::{Report, binary, invalid, paths::Paths, unsupported};
use sha2::{Digest, Sha256};
use std::fs::{self, File, Permissions};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::Path;

pub fn check_private(path: &Path) -> io::Result<()> {
    let uid = rustix::process::geteuid().as_raw();
    if path.starts_with("/nix") || path.canonicalize()?.as_os_str() != path.as_os_str() {
        return Err(invalid(
            "use a canonical directory without symlink components",
        ));
    }
    for dir in path.ancestors() {
        let meta = dir.symlink_metadata()?;
        let owned = meta.uid() == uid;
        let sticky = meta.mode() & 0o1000 != 0;
        if !meta.is_dir()
            || (!owned && meta.uid() != 0)
            || (!sticky && meta.mode() & 0o022 != 0)
            || (dir == path && (!owned || meta.mode() & 0o777 != 0o700))
        {
            return Err(invalid(format!("insecure directory {}", dir.display())));
        }
    }
    if path.read_dir()?.next().transpose()?.is_some() {
        return Err(invalid(format!(
            "directory is not empty: {}",
            path.display()
        )));
    }
    Ok(())
}

// A node's digest commits to its type and payload. Directories contain a
// sorted sequence of length-prefixed raw names and fixed-width child digests.
// `source` is the object's declared store path, independent of where its
// unrelocated tree happens to be.
pub fn copy(
    input: &Path,
    output: &Path,
    paths: &Paths,
    source: &str,
    report: &mut Report,
    depth: usize,
) -> io::Result<[u8; 32]> {
    if depth > 256 {
        return Err(unsupported("tree is too deep"));
    }
    let meta = input.symlink_metadata()?;
    let mut hash = Sha256::new();
    if meta.is_dir() {
        fs::create_dir(output)?;
        // Creation modes are filtered through the caller's umask.
        fs::set_permissions(output, Permissions::from_mode(0o700))?;
        hash.update(b"directory\0");
        let mut names = input
            .read_dir()?
            .map(|r| r.map(|e| e.file_name()))
            .collect::<io::Result<Vec<_>>>()?;
        names.sort();
        for name in names {
            let child = copy(
                &input.join(&name),
                &output.join(&name),
                paths,
                source,
                report,
                depth + 1,
            )?;
            hash.update((name.len() as u64).to_be_bytes());
            hash.update(name.as_bytes());
            hash.update(child);
        }
    } else if meta.is_symlink() {
        let old = fs::read_link(input)?;
        let target = paths.link(&old, depth)?;
        symlink(&target, output)?;
        report.links_changed += usize::from(old != target);
        hash.update(b"link\0");
        hash.update(target.as_os_str().as_bytes());
    } else if meta.is_file() {
        let executable = meta.mode() & 0o111 != 0;
        // Scanning and validating the embedded binary tables needs the whole
        // file. Avoid unbounded allocations for unexpectedly large artifacts.
        if meta.len() > 256 * 1024 * 1024 {
            return Err(unsupported(format!(
                "{} exceeds the 256 MiB file limit",
                input.display()
            )));
        }
        let mut data = fs::read(input)?;
        let sign = if !executable && depth == 4 && crate::terminfo::candidate(input, &data) {
            crate::terminfo::rewrite(input, &mut data, paths, source).map(|()| {
                report.terminfo_files_changed += 1;
                false
            })
        } else {
            binary::rewrite(&mut data, paths, report)
        }
        .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", input.display())))?;
        let mut file = File::create_new(output)?;
        file.write_all(&data)?;
        file.set_permissions(Permissions::from_mode(if executable {
            0o755
        } else {
            0o644
        }))?;
        file.sync_all()?;
        drop(file);
        if sign {
            drop(data);
            data = binary::sign(input, output)?;
            report.macho_files_signed += 1;
        }
        hash.update(b"file\0");
        hash.update([u8::from(executable)]);
        hash.update(&data);
    } else {
        return Err(invalid("unexpected special file in extracted tree"));
    }
    Ok(hash.finalize().into())
}
