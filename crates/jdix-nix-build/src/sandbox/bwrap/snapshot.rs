//! Populate a private tmpfs from an in-memory snapshot. Never mount a
//! writable host directory or pass checkout paths through launcher argv.
use super::{BuildError, Command, dev_file};
use command_fds::FdMapping;
use jdix_store::source::{ContentsReader, Entry, LargeSource};

mod overlay;
pub(super) use overlay::{Lower, overlay};

const MAX_ARGS: usize = 1 << 20;

/// Returns whether the arguments, passed through `--args`, use `--perms`,
/// which the caller checks against the host's Bubblewrap, and their number.
pub(super) fn mount(
    source: &LargeSource<'_>,
    mut fd: i32,
    sandbox: &mut Command,
    mappings: &mut Vec<FdMapping>,
) -> Result<(bool, usize), BuildError> {
    // Descriptor 3 replaces the read-only checkout. The caller reserves 4
    // for the hook and the next ones for passAsFile; `fd` is the first free
    // one, for snapshot bodies.
    let mut args = b"--tmpfs\0/workspace\0".to_vec();
    let mut perms = false;
    let mut reader = ContentsReader::new();
    // LargeSource contains canonical relative NAR paths in parent
    // order. Links are leaves, never parents of later destinations.
    for (path, entry) in source.entries().skip(1) {
        match entry {
            Entry::Directory => args.extend_from_slice(b"--dir\0"),
            Entry::Symlink { target } => {
                args.extend_from_slice(b"--symlink\0");
                args.extend_from_slice(target);
                args.push(0);
            }
            Entry::Regular {
                contents,
                executable,
            } => {
                perms = true;
                let mode = if executable { "0700" } else { "0600" };
                args.extend_from_slice(format!("--perms\0{mode}\0--file\0{fd}\0").as_bytes());
                mappings.push(dev_file(fd, &reader.read(&contents)?, false)?);
                fd = fd
                    .checked_add(1)
                    .ok_or_else(|| BuildError::Unsupported("too many development files".into()))?;
            }
        }
        args.extend_from_slice(b"/workspace/");
        args.extend_from_slice(path);
        args.push(0);
        if args.len() > MAX_ARGS {
            return Err(BuildError::Unsupported(
                "development snapshot arguments exceed 1 MiB".into(),
            ));
        }
    }
    // Paths and targets hold no NUL, so each one ends an argument.
    let count = memchr::memchr_iter(0, &args).count();
    mappings.push(dev_file(3, &args, false)?);
    sandbox.args(["--args", "3"]);
    Ok((perms, count))
}

#[cfg(test)]
mod tests {
    use super::*;
    use jdix_store::source::{nar_from_files, nar_hash};
    use std::fs::File;
    use std::io::Read;

    #[test]
    fn launcher_only_receives_descriptor_numbers_and_keeps_binary_contents() {
        let contents = b"private\0bytes";
        let nar = nar_from_files([("private name", contents.as_slice(), true)]).unwrap();
        let source = LargeSource::verify(&nar, &nar_hash(&nar)).unwrap();
        let mut command = Command::new("unused");
        let mut mappings = Vec::new();
        assert_eq!(
            mount(&source, 7, &mut command, &mut mappings).unwrap(),
            (true, 7)
        );
        assert!(command.get_args().eq(["--args", "3"]));
        assert_eq!(mappings.len(), 2);
        let args = mappings.pop().unwrap();
        assert_eq!(args.child_fd, 3);
        let mut data = Vec::new();
        File::from(args.parent_fd).read_to_end(&mut data).unwrap();
        assert_eq!(
            data,
            b"--tmpfs\0/workspace\0--perms\x000700\0--file\x007\0/workspace/private name\0"
        );
        let file = mappings.pop().unwrap();
        assert_eq!(file.child_fd, 7);
        data.clear();
        File::from(file.parent_fd).read_to_end(&mut data).unwrap();
        assert_eq!(data, contents);
    }
}
