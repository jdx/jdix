//! Native, non-executing installation check for catalog/check-platform.sh.

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn main() {
    panic!("unsupported catalog check platform");
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    native::check()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod native {
    use mise_pkg::nix::{Client, install};
    use mise_pkg_index::Resolution;
    use std::env;
    use std::fs::{self, File};
    use std::io::{self, Read};
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    use std::path::{Path, PathBuf};
    use std::process::Command;

    type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

    fn approvals(input: impl Read, system: &str) -> Result<Vec<Resolution>> {
        let mut rows: Vec<Resolution> = serde_json::from_reader(input)?;
        // Apply the publisher's validation, including duplicate rejection.
        mise_pkg_index::generate(rows.clone())?;
        rows.retain(|row| row.system == system);
        if rows.is_empty() {
            return Err(format!("no approved outputs for {system}").into());
        }
        Ok(rows)
    }

    // The store client constructs narinfo keys and validates archive keys.
    // Ignore curl configuration, never follow redirects, and require HTTP 200.
    fn download(root: &Path, key: &str) -> io::Result<File> {
        let file = tempfile::NamedTempFile::new_in(root)?;
        let limit = if key.ends_with(".narinfo") {
            64 << 10
        } else {
            1 << 30
        };
        let response = Command::new("/usr/bin/curl")
            .env_clear()
            .args([
                "--disable",
                "--globoff",
                "--silent",
                "--show-error",
                "--fail",
            ])
            .args([
                "--proto",
                "=https",
                "--connect-timeout",
                "10",
                "--max-time",
                "120",
            ])
            .arg("--max-filesize")
            .arg(limit.to_string())
            .args(["--write-out", "%{http_code}", "--output"])
            .arg(file.path())
            .arg(format!("https://cache.nixos.org/{key}"))
            .output()?;
        if !response.status.success() || response.stdout != b"200" {
            return Err(io::Error::other(format!(
                "cache request failed (HTTP {}): {}",
                String::from_utf8_lossy(&response.stdout),
                String::from_utf8_lossy(&response.stderr).trim()
            )));
        }
        Ok(file.into_file())
    }

    fn executable(system: &str, header: &[u8; 20]) -> bool {
        match system {
            "x86_64-linux" => {
                header.starts_with(b"\x7fELF\x02\x01")
                    && matches!(header[16..20], [2 | 3, 0, 62, 0]) // ET_EXEC or ET_DYN, EM_X86_64
            }
            "aarch64-darwin" => {
                header.starts_with(b"\xcf\xfa\xed\xfe\x0c\0\0\x01")
                    && header[12..16] == 2_u32.to_le_bytes() // MH_EXECUTE
            }
            _ => false,
        }
    }

    // The preview executables all reference their closure. A change to some
    // other file in the report alone would not establish this.
    fn relocated(mut reader: impl Read, prefix: &Path) -> io::Result<bool> {
        let path = prefix.join("");
        let needle = path.as_os_str().as_encoded_bytes();
        let mut buf = vec![0; 65536 + needle.len()];
        let mut keep = 0;
        loop {
            let n = reader.read(&mut buf[keep..])?;
            if n == 0 {
                return Ok(false);
            }
            let end = keep + n;
            if buf[..end].windows(needle.len()).any(|s| s == needle) {
                return Ok(true);
            }
            // Keep enough bytes to detect a reference spanning two reads.
            keep = end.min(needle.len() - 1);
            buf.copy_within(end - keep..end, 0);
        }
    }

    fn check_bin(row: &Resolution, output: &Path, prefix: &Path) -> Result<()> {
        let name = match row.tool.as_str() {
            "miller" => "mlr",
            "yq-go" => "yq",
            tool => tool,
        };
        let bin = output.join("bin").join(name).canonicalize()?;
        if !bin.starts_with(output) {
            return Err("binary outside the installed output".into());
        }
        let metadata = bin.metadata()?;
        if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
            return Err(format!("expected executable file at {}", bin.display()).into());
        }
        let mut file = File::open(&bin)?;
        let mut header = [0; 20];
        file.read_exact(&mut header)?;
        if !executable(&row.system, &header) || !relocated(file, prefix)? {
            return Err(
                format!("expected relocated native executable at {}", bin.display()).into(),
            );
        }
        if row.system == "aarch64-darwin"
            && !Command::new("/usr/bin/codesign")
                .env_clear()
                .args(["--verify", "--strict", "--all-architectures"])
                .arg(&bin)
                .status()?
                .success()
        {
            return Err("invalid installed Mach-O signature".into());
        }
        Ok(())
    }

    // Bound the reusable upstream store as well as the relocated copies.
    // Share downloads within a batch, as in tools/native_batches.py.
    const STORE_BATCH: usize = 10;

    fn check_rows(
        work: &Path,
        rows: &[Resolution],
        mut verify: impl FnMut(&Resolution, &Path, &Path) -> Result<()>,
    ) -> Result<()> {
        let store = work.join("store");
        let prefix = work.join("p0");
        let mut private = fs::DirBuilder::new();
        private.mode(0o700);
        for batch in rows.chunks(STORE_BATCH) {
            // Never adopt or clean up an existing store or prefix. The caller
            // owns the private work directory exclusively. On any error stop
            // here and let check-platform.sh's EXIT trap reclaim the remainder.
            private.create(&store)?;
            for row in batch {
                private.create(&prefix)?;
                verify(row, &store, &prefix)?;
                // Relocation creates writable directories. remove_dir_all
                // unlinks package symlinks without following them.
                fs::remove_dir_all(&prefix)?;
            }
            remove_store(&store)?;
        }
        Ok(())
    }

    fn remove_store(store: &Path) -> io::Result<()> {
        use rustix::fs::{Mode, OFlags, open};

        // Extracted NAR directories are read-only. Restore access only to
        // directories, never to a file or the target of a package link.
        let mut pending = vec![store.to_owned()];
        while let Some(path) = pending.pop() {
            let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let dir = File::from(open(&path, flags, Mode::empty())?);
            dir.set_permissions(fs::Permissions::from_mode(0o700))?;
            for entry in path.read_dir()? {
                let entry = entry?;
                if entry.file_type()?.is_dir() {
                    pending.push(entry.path());
                }
            }
        }
        fs::remove_dir_all(store)
    }

    pub fn check() -> Result<()> {
        let system = match (env::consts::OS, env::consts::ARCH) {
            ("linux", "x86_64") => "x86_64-linux",
            ("macos", "aarch64") => "aarch64-darwin",
            _ => return Err("unsupported catalog check platform".into()),
        };
        let mut args = env::args_os().skip(1);
        let work = PathBuf::from(args.next().ok_or("expected a private work directory")?)
            .canonicalize()?;
        // For local offline reproduction only. CI passes no cache argument.
        let cache = args.next().map(PathBuf::from);
        let rows = approvals(io::stdin().lock(), system)?;
        let client = Client::default();
        check_rows(&work, &rows, |row, store, prefix| {
            println!(
                "Checking {system} {}@{} ({})",
                row.tool, row.version, row.store_path
            );
            let report = install(
                &client,
                &row.store_path,
                store,
                prefix,
                |key| match &cache {
                    Some(dir) => File::open(dir.join(key)),
                    None => download(&work, key),
                },
            )?;
            let root = report.objects.first().ok_or("missing installed output")?;
            if root.source.store_path != row.store_path
                || root.path.parent() != Some(prefix)
                || (system == "x86_64-linux" && report.elf_files_changed == 0)
                || (system == "aarch64-darwin" && report.macho_files_signed == 0)
            {
                return Err("expected the pinned output and a relocated binary".into());
            }
            check_bin(row, &root.path, prefix)?;
            println!(
                "{} verified objects, {} ELF changed, {} Mach-O signed",
                report.objects.len(),
                report.elf_files_changed,
                report.macho_files_signed
            );
            Ok(())
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use serde_json::json;

        #[test]
        fn filters_by_host_and_rejects_empty_or_duplicate_selections() {
            let row = |system: &str| {
                json!({
                    "tool": "demo", "attr": "demo", "version": "edge", "system": system,
                    "flake": {"type": "github", "owner": "org", "repo": "test", "rev": "a".repeat(40)},
                    "output": "bin", "store_path": format!("/nix/store/{}-demo", "0".repeat(32))
                })
            };
            let linux = row("x86_64-linux");
            let input = json!([row("aarch64-darwin"), linux]).to_string();
            let selected = approvals(input.as_bytes(), "x86_64-linux").unwrap();
            assert_eq!(selected.len(), 1);
            assert_eq!(selected[0].system, "x86_64-linux");
            assert!(approvals(input.as_bytes(), "unknown").is_err());
            let duplicates = json!([linux, linux]).to_string();
            assert!(approvals(duplicates.as_bytes(), "x86_64-linux").is_err());
        }

        fn fixture() -> Resolution {
            serde_json::from_str(include_str!("../tests/fixtures/jq-1.8.2/resolution.json"))
                .unwrap()
        }

        #[test]
        fn reclaims_each_prefix_and_batches_read_only_store_objects() -> Result<()> {
            use std::os::unix::fs::symlink;

            let work = tempfile::tempdir()?;
            let outside = tempfile::tempdir()?;
            let target = outside.path().join("keep");
            fs::create_dir(&target)?;
            fs::write(target.join("data"), b"unchanged")?;
            fs::set_permissions(&target, fs::Permissions::from_mode(0o755))?;

            let rows = vec![fixture(); 2 * STORE_BATCH + 1];
            let mut checked = 0;
            check_rows(work.path(), &rows, |_, store, prefix| {
                assert_eq!(work.path().read_dir()?.count(), 2);
                assert!(prefix.read_dir()?.next().is_none());
                assert_eq!(store.read_dir()?.count(), checked % STORE_BATCH);
                let object = store.join(checked.to_string());
                fs::create_dir(&object)?;
                symlink(&target, object.join("link"))?;
                fs::set_permissions(&object, fs::Permissions::from_mode(0o555))?;
                symlink(&target, prefix.join("link"))?;
                fs::write(prefix.join("data"), b"relocated")?;
                checked += 1;
                Ok(())
            })?;
            assert_eq!(checked, rows.len());
            assert!(work.path().read_dir()?.next().is_none());
            assert_eq!(target.metadata()?.permissions().mode() & 0o777, 0o755);
            assert_eq!(fs::read(target.join("data"))?, b"unchanged");
            Ok(())
        }

        #[test]
        fn refuses_existing_work_and_stops_on_cleanup_failure() -> Result<()> {
            for name in ["store", "p0"] {
                let work = tempfile::tempdir()?;
                let existing = work.path().join(name);
                fs::create_dir(&existing)?;
                fs::write(existing.join("keep"), b"mine")?;
                assert!(check_rows(work.path(), &[fixture()], |_, _, _| panic!()).is_err());
                assert_eq!(fs::read(existing.join("keep"))?, b"mine");
            }

            let work = tempfile::tempdir()?;
            let mut calls = 0;
            let result = check_rows(work.path(), &[fixture(), fixture()], |_, _, prefix| {
                calls += 1;
                fs::remove_dir(prefix)?;
                Ok(())
            });
            assert!(result.is_err());
            assert_eq!(calls, 1);
            Ok(())
        }

        #[test]
        fn detects_wrong_architecture_or_file_type_without_running_code() {
            let mut elf = [0; 20];
            elf[..6].copy_from_slice(b"\x7fELF\x02\x01");
            elf[16..].copy_from_slice(&[3, 0, 62, 0]);
            assert!(executable("x86_64-linux", &elf));
            elf[18] = 183; // EM_AARCH64
            assert!(!executable("x86_64-linux", &elf));

            let mut macho = [0; 20];
            macho[..8].copy_from_slice(b"\xcf\xfa\xed\xfe\x0c\0\0\x01");
            macho[12] = 2;
            assert!(executable("aarch64-darwin", &macho));
            macho[12] = 6; // MH_DYLIB
            assert!(!executable("aarch64-darwin", &macho));
        }

        #[test]
        fn checks_the_prefix_at_a_path_boundary_across_reads() {
            let prefix = Path::new("/tmp/p");
            let mut bytes = vec![0; 65540];
            bytes.extend_from_slice(b"/tmp/p/object/bin/demo");
            assert!(relocated(&bytes[..], prefix).unwrap());
            assert!(!relocated(&b"/tmp/p2/object/bin/demo"[..], prefix).unwrap());
        }
    }
}
