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
    use jdix_index::Resolution;
    use jdix_lib::nix::{Client, InstallError, install};
    use std::collections::VecDeque;
    use std::env;
    use std::fs::{self, File};
    use std::io::{self, Read};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use tempfile::{NamedTempFile, TempPath};

    type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

    fn approvals(input: impl Read, system: &str) -> Result<Vec<Resolution>> {
        let mut rows: Vec<Resolution> = serde_json::from_reader(input)?;
        // Apply the publisher's validation, including duplicate rejection.
        jdix_index::check_resolutions(&rows)?;
        rows.retain(|row| row.system == system);
        if rows.is_empty() {
            return Err(format!("no approved outputs for {system}").into());
        }
        Ok(rows)
    }

    // The store client constructs narinfo keys and validates archive keys.
    // Ignore curl configuration, never follow redirects, and require HTTP 200.
    fn download(root: &Path, key: &str) -> io::Result<NamedTempFile> {
        let file = NamedTempFile::new_in(root)?;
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
                "--retry",
                "2",
            ])
            .arg("--max-filesize")
            .arg(limit.to_string())
            .args(["--write-out", "%{http_code}", "--output"])
            .arg(file.path())
            .arg(format!("https://cache.nixos.org/{key}"))
            .output()?;
        if !response.status.success() || response.stdout != b"200" {
            let error = format!(
                "cache request failed (HTTP {}): {}",
                String::from_utf8_lossy(&response.stdout),
                String::from_utf8_lossy(&response.stderr).trim()
            );
            return Err(if not_delivered(response.status.code(), &response.stdout) {
                io::Error::other(NotDelivered(error))
            } else {
                io::Error::other(error)
            });
        }
        Ok(file)
    }

    /// Whether curl's exit code and the HTTP status mean that the object is
    /// absent or the network or server failed. An answer that refuses the
    /// request, a file over the limit or a local error does not count.
    fn not_delivered(exit: Option<i32>, http: &[u8]) -> bool {
        let absent = http == b"404" || http.first() == Some(&b'5');
        match exit {
            // No address, connection or TLS session, a partial file, a
            // timeout, an empty answer, or a failed transfer. A refusal
            // stays one if its body fails as well.
            Some(6 | 7 | 18 | 28 | 35 | 52 | 55 | 56 | 92) => {
                absent || http == b"000" || http == b"200"
            }
            // --fail reports statuses from 400 on.
            Some(22) => absent,
            _ => false,
        }
    }

    // Reuse only transport bytes, never a verification result. install still
    // authenticates the closure and checks every native output independently.
    // Keep paths in the private workspace instead of holding hundreds of FDs.
    struct Response {
        key: String,
        path: TempPath,
        metadata: fs::Metadata,
    }

    #[derive(Default)]
    struct Downloads {
        entries: VecDeque<Response>,
        bytes: u64,
    }

    impl Downloads {
        const MAX_BYTES: u64 = 256 << 20;
        const MAX_ENTRIES: usize = 512;
        // Avoid flushing common dependencies for a single large tool.
        const MAX_ENTRY: u64 = 16 << 20;

        fn fetch(
            &mut self,
            key: &str,
            get: impl FnOnce() -> io::Result<NamedTempFile>,
        ) -> io::Result<File> {
            use rustix::fs::{Mode, OFlags, open};

            if let Some(i) = self.entries.iter().position(|entry| entry.key == key) {
                let entry = &self.entries[i];
                let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
                let file = File::from(open(&*entry.path, flags, Mode::empty())?);
                let meta = file.metadata()?;
                if !meta.is_file()
                    || meta.dev() != entry.metadata.dev()
                    || meta.ino() != entry.metadata.ino()
                    || meta.len() != entry.metadata.len()
                {
                    return Err(io::Error::other("download changed during catalog check"));
                }
                let entry = self.entries.remove(i).unwrap();
                self.entries.push_back(entry);
                return Ok(file);
            }

            let (file, path) = get()?.into_parts();
            let metadata = file.metadata()?;
            if metadata.len() > Self::MAX_ENTRY {
                path.close()?;
                return Ok(file);
            }
            while self.entries.len() >= Self::MAX_ENTRIES
                || self.bytes + metadata.len() > Self::MAX_BYTES
            {
                let oldest = self.entries.pop_front().unwrap();
                self.bytes -= oldest.metadata.len();
                oldest.path.close()?;
            }
            self.bytes += metadata.len();
            self.entries.push_back(Response {
                key: key.to_owned(),
                path,
                metadata,
            });
            Ok(file)
        }
    }

    fn executable(system: &str, header: &[u8]) -> bool {
        header.len() >= 20
            && match system {
                "x86_64-linux" => {
                    header.starts_with(b"\x7fELF\x02\x01")
                        && matches!(header[16..20], [2 | 3, 0, 62, 0]) // ET_EXEC or ET_DYN, EM_X86_64
                }
                "aarch64-linux" => {
                    header.starts_with(b"\x7fELF\x02\x01")
                        && matches!(header[16..20], [2 | 3, 0, 183, 0]) // ET_EXEC or ET_DYN, EM_AARCH64
                }
                "aarch64-darwin" => {
                    header.starts_with(b"\xcf\xfa\xed\xfe\x0c\0\0\x01")
                        && header[12..16] == 2_u32.to_le_bytes() // MH_EXECUTE
                }
                _ => false,
            }
    }

    // Which paths an executable mentions: the relocated prefix, or any
    // original store path. A change to some other file in the report alone
    // would not establish that the executable itself was relocated.
    #[derive(Debug, Default, PartialEq)]
    struct Mentions {
        prefix: bool,
        store: bool,
    }

    fn mentions(mut reader: impl Read, prefix: &Path) -> io::Result<Mentions> {
        let path = prefix.join("");
        let needles = [
            path.as_os_str().as_encoded_bytes(),
            b"/nix/store/".as_slice(),
        ];
        let longest = needles.iter().map(|n| n.len()).max().unwrap();
        let mut found = Mentions::default();
        let mut buf = vec![0; 65536 + longest];
        let mut keep = 0;
        loop {
            let n = reader.read(&mut buf[keep..])?;
            if n == 0 {
                return Ok(found);
            }
            let end = keep + n;
            let window = &buf[..end];
            found.prefix |= window.windows(needles[0].len()).any(|s| s == needles[0]);
            found.store |= window.windows(needles[1].len()).any(|s| s == needles[1]);
            if found.prefix && found.store {
                return Ok(found);
            }
            // Keep enough bytes to detect a reference spanning two reads.
            keep = end.min(longest - 1);
            buf.copy_within(end - keep..end, 0);
        }
    }

    // A static ELF executable has no PT_INTERP. One without store paths that
    // names a loader would use the host's, which a closure cannot vouch for.
    fn has_interpreter(file: &mut File) -> io::Result<bool> {
        use std::io::{Seek, SeekFrom};

        let mut header = [0; 64];
        file.seek(SeekFrom::Start(0))?;
        file.read_exact(&mut header)?;
        let phoff = u64::from_le_bytes(header[0x20..0x28].try_into().unwrap());
        let phentsize = u16::from_le_bytes([header[0x36], header[0x37]]);
        let phnum = u16::from_le_bytes([header[0x38], header[0x39]]);
        if phentsize != 56 || phnum == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid ELF program headers",
            ));
        }
        let mut table = vec![0; usize::from(phnum) * 56];
        file.seek(SeekFrom::Start(phoff))?;
        file.read_exact(&mut table)?;
        Ok(table
            .as_chunks::<56>()
            .0
            .iter()
            .any(|entry| entry[..4] == 3_u32.to_le_bytes())) // PT_INTERP
    }

    fn check_bin(row: &Resolution, output: &Path, prefix: &Path) -> Result<()> {
        let name = match row.tool.as_str() {
            "kubernetes-helm" => "helm",
            "miller" => "mlr",
            "opentofu" => "tofu",
            "ripgrep" => "rg",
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
        // A short file is still classified, so a tiny script reads as one.
        let mut header = Vec::with_capacity(20);
        (&mut file).take(20).read_to_end(&mut header)?;
        if !executable(&row.system, &header) {
            let kind = if header.starts_with(b"#!") {
                "script"
            } else {
                "file"
            };
            return Err(format!(
                "expected relocated native executable at {}, found a {kind}",
                bin.display()
            )
            .into());
        }
        let found = mentions(&mut file, prefix)?;
        // An executable that mentions no store path needs no relocation and
        // loads nothing from its closure. On Linux it must also be static.
        let is_linux = matches!(row.system.as_str(), "x86_64-linux" | "aarch64-linux");
        let self_contained =
            !found.prefix && !found.store && (!is_linux || !has_interpreter(&mut file)?);
        if !found.prefix && !self_contained {
            return Err(
                format!("expected relocated native executable at {}", bin.display()).into(),
            );
        }
        if row.system == "aarch64-darwin" {
            let status = Command::new("/usr/bin/codesign")
                .env_clear()
                .args(["--verify", "--strict", "--all-architectures"])
                .arg(&bin)
                .status()
                .map_err(|error| CannotCheck(format!("cannot run codesign: {error}")))?;
            // A signal ends codesign without a result.
            if status.code().is_none() {
                return Err(CannotCheck(format!("codesign did not finish: {status}")).into());
            }
            if !status.success() {
                return Err("invalid installed Mach-O signature".into());
            }
        }
        Ok(())
    }

    // Bound the reusable upstream store as well as the relocated copies.
    // Share downloads within a batch, as in tools/native_batches.py.
    const STORE_BATCH: usize = 10;
    // Each worker owns one store and one prefix. A single-digit worker index
    // keeps every prefix as short as p0, within the relocation budget.
    const MAX_JOBS: usize = 8;

    /// Installs mostly wait on the network, so run two per core, up to
    /// MAX_JOBS. CHECK_JOBS overrides this for measurement.
    fn jobs() -> Result<usize> {
        match env::var("CHECK_JOBS") {
            Ok(value) => match value.parse() {
                Ok(jobs @ 1..=MAX_JOBS) => Ok(jobs),
                _ => Err(format!("CHECK_JOBS must be between 1 and {MAX_JOBS}").into()),
            },
            Err(env::VarError::NotPresent) => Ok(std::thread::available_parallelism()
                .map_or(1, |cores| cores.get() * 2)
                .min(MAX_JOBS)),
            Err(error) => Err(error.into()),
        }
    }

    /// The cache did not deliver an object. Says nothing about its bytes.
    #[derive(Debug, thiserror::Error)]
    #[error("{0}")]
    struct NotDelivered(String);

    /// A failure that concerns one row alone: the cache does not deliver it,
    /// or it cannot be installed here. A publisher can leave such a row out.
    /// Everything else, such as a wrong signature or hash, has no such mark.
    #[derive(Debug, thiserror::Error)]
    #[error("{reason}")]
    struct Unusable {
        reason: String,
        cause: Cause,
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Cause {
        /// The cache does not deliver the package. Not a fault of jdix.
        Cache,
        /// The package was delivered but does not install.
        Install,
    }

    /// The check itself could not run, which says nothing about the package.
    #[derive(Debug, thiserror::Error)]
    #[error("{0}")]
    struct CannotCheck(String);

    fn refused(error: Box<dyn std::error::Error>) -> Box<dyn std::error::Error> {
        if error.is::<CannotCheck>() {
            error
        } else {
            Unusable {
                reason: error.to_string(),
                cause: Cause::Install,
            }
            .into()
        }
    }

    fn installation(error: InstallError) -> Box<dyn std::error::Error> {
        use jdix_store::Error::{Fetch, Store};

        let cause = match &error {
            // A failed archive download is a Store error, as is a wrong hash.
            // Only the type of the source tells them apart.
            InstallError::Cache(Fetch { source, .. } | Store { source, .. }) => source
                .get_ref()
                .is_some_and(|source| source.is::<NotDelivered>())
                .then_some(Cause::Cache),
            InstallError::Cache(_) => None,
            InstallError::Local(_) => Some(Cause::Install),
        };
        match cause {
            Some(cause) => Unusable {
                reason: error.to_string(),
                cause,
            }
            .into(),
            None => error.into(),
        }
    }

    /// What checking one row printed, and why it failed if it did.
    #[derive(Debug)]
    struct Outcome {
        log: String,
        error: Option<String>,
        /// Set if the error is [Unusable].
        cause: Option<Cause>,
    }

    /// Name the failed rows for a publisher, only if it can leave out each one.
    fn write_unusable(path: &Path, failed: &[(Resolution, String, Option<Cause>)]) -> Result<()> {
        if failed.iter().any(|(_, _, cause)| cause.is_none()) {
            return Ok(());
        }
        let rows: Vec<_> = failed
            .iter()
            .map(|(row, reason, cause)| {
                let outside = *cause == Some(Cause::Cache);
                serde_json::json!({"row": row, "reason": reason, "outside": outside})
            })
            .collect();
        Ok(fs::write(path, serde_json::to_vec(&rows)?)?)
    }

    /// Keep batches at STORE_BATCH on large runs for store reuse, and shrink
    /// them on small selections so every worker up to `rows.min(jobs)` gets work.
    fn batch_size(rows: usize, jobs: usize) -> usize {
        (rows / jobs.clamp(1, MAX_JOBS)).clamp(1, STORE_BATCH)
    }

    /// Check `rows` on up to `jobs` workers, each taking whole store batches.
    /// `report` receives every checked row's outcome in input order, whatever
    /// order the workers finish in. A failed row does not stop the others.
    /// A failure to create or reclaim a worker's own directories stops every
    /// worker and fails the check, leaving the remainder to the caller.
    fn check_rows<V>(
        work: &Path,
        rows: &[Resolution],
        jobs: usize,
        worker: impl Fn() -> V + Sync,
        mut report: impl FnMut(&Resolution, Outcome),
    ) -> Result<()>
    where
        V: FnMut(&Resolution, &Path, &Path, &mut String) -> Result<()>,
    {
        use std::collections::BTreeMap;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::mpsc;
        use std::thread;

        let stride = batch_size(rows.len(), jobs);
        let batches: Vec<_> = rows.chunks(stride).collect();
        let jobs = jobs.clamp(1, MAX_JOBS).min(batches.len());
        let next = AtomicUsize::new(0);
        let stop = AtomicBool::new(false);
        let queue = Queue {
            work,
            stride,
            batches: &batches,
            next: &next,
            stop: &stop,
        };
        let (send, receive) = mpsc::channel();
        let (worker, queue) = (&worker, &queue);
        let errors = thread::scope(|scope| {
            let mut handles = Vec::new();
            let mut errors = Vec::new();
            for index in 0..jobs {
                let send = send.clone();
                // Give workers the main thread's usual stack for deep trees.
                let spawned = thread::Builder::new()
                    .name(format!("check-{index}"))
                    .stack_size(8 << 20)
                    .spawn_scoped(scope, move || {
                        let result = run_batches(queue, index, worker(), send);
                        if result.is_err() {
                            queue.stop.store(true, Ordering::SeqCst);
                        }
                        result
                    });
                match spawned {
                    Ok(handle) => handles.push(handle),
                    Err(error) => {
                        queue.stop.store(true, Ordering::SeqCst);
                        errors.push(format!("cannot start check worker {index}: {error}"));
                        break;
                    }
                }
            }
            drop(send);
            // Print in input order as soon as every earlier row is done.
            let mut pending = BTreeMap::new();
            let mut reported = 0;
            for (index, outcome) in receive {
                pending.insert(index, outcome);
                while let Some(outcome) = pending.remove(&reported) {
                    report(&rows[reported], outcome);
                    reported += 1;
                }
            }
            // After a stop, still report every row that was checked.
            for (index, outcome) in pending {
                report(&rows[index], outcome);
            }
            for handle in handles {
                match handle.join() {
                    Ok(result) => errors.extend(result.err()),
                    Err(_) => errors.push("a check worker panicked".to_owned()),
                }
            }
            errors
        });
        match errors.as_slice() {
            [] => Ok(()),
            _ => Err(errors.join("\n").into()),
        }
    }

    struct Queue<'a> {
        work: &'a Path,
        stride: usize,
        batches: &'a [&'a [Resolution]],
        next: &'a std::sync::atomic::AtomicUsize,
        stop: &'a std::sync::atomic::AtomicBool,
    }

    fn run_batches<V>(
        queue: &Queue<'_>,
        index: usize,
        mut verify: V,
        send: std::sync::mpsc::Sender<(usize, Outcome)>,
    ) -> std::result::Result<(), String>
    where
        V: FnMut(&Resolution, &Path, &Path, &mut String) -> Result<()>,
    {
        use std::sync::atomic::Ordering;

        let store = queue.work.join(format!("store{index}"));
        let prefix = queue.work.join(format!("p{index}"));
        let fatal = |error: io::Error| format!("check worker {index}: {error}");
        let mut private = fs::DirBuilder::new();
        private.mode(0o700);
        while !queue.stop.load(Ordering::SeqCst) {
            let batch = queue.next.fetch_add(1, Ordering::SeqCst);
            let Some(rows) = queue.batches.get(batch) else {
                break;
            };
            // Never adopt or clean up an existing store or prefix. The caller
            // owns the private work directory exclusively. On any error stop
            // here and let check-platform.sh's EXIT trap reclaim the remainder.
            private.create(&store).map_err(fatal)?;
            for (offset, row) in rows.iter().enumerate() {
                if queue.stop.load(Ordering::SeqCst) {
                    break;
                }
                private.create(&prefix).map_err(fatal)?;
                let mut log = String::new();
                // install leaves verified upstream objects reusable on error,
                // so the batch's later rows still share this store.
                let error = verify(row, &store, &prefix, &mut log).err();
                let cause = error
                    .as_ref()
                    .and_then(|error| error.downcast_ref::<Unusable>())
                    .map(|error| error.cause);
                let error = error.map(|error| error.to_string());
                // Relocation seals each object tree read-only. remove_tree
                // restores access only to directories inside the prefix and
                // unlinks package symlinks without following them. It accepts
                // a missing path, so require the prefix the check created.
                fs::symlink_metadata(&prefix).map_err(fatal)?;
                jdix_relocate::remove_tree(&prefix).map_err(fatal)?;
                // The receiver only goes away once every worker has returned.
                let outcome = Outcome { log, error, cause };
                let _ = send.send((batch * queue.stride + offset, outcome));
            }
            remove_store(&store).map_err(fatal)?;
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

    // Exercise the same publication primitive as the immutable store, in
    // the same sandbox, before a worker starts downloading any archives.
    fn probe_store(work: &Path) -> io::Result<()> {
        use rustix::fs::{CWD, RenameFlags, renameat_with};

        let root = tempfile::tempdir_in(work)?;
        let staged = root.path().join("staged");
        let published = root.path().join("published");
        fs::create_dir(&staged)?;
        fs::set_permissions(&staged, fs::Permissions::from_mode(0o555))?;
        renameat_with(CWD, &staged, CWD, &published, RenameFlags::NOREPLACE)?;
        root.close()
    }

    pub fn check() -> Result<()> {
        let system = match (env::consts::OS, env::consts::ARCH) {
            ("linux", "x86_64") => "x86_64-linux",
            ("linux", "aarch64") => "aarch64-linux",
            ("macos", "aarch64") => "aarch64-darwin",
            _ => return Err("unsupported catalog check platform".into()),
        };
        let mut args = env::args_os().skip(1);
        let work = PathBuf::from(args.next().ok_or("expected a private work directory")?)
            .canonicalize()?;
        // The offline verifier supplies a private, read-only cache.
        let cache = args.next().map(PathBuf::from);
        if let Some(option) = args.next() {
            if option != "--probe-store" || args.next().is_some() {
                return Err("unexpected checker arguments".into());
            }
            probe_store(&work)?;
            println!("read-only store publication succeeded");
            return Ok(());
        }
        let rows = approvals(io::stdin().lock(), system)?;
        let jobs = jobs()?.min(rows.len());
        let (work, cache) = (&work, &cache);
        // Each worker keeps its own client and downloads. Workers share no
        // store, prefix or cached response.
        let worker = || {
            let client = Client::default();
            let mut downloads = Downloads::default();
            move |row: &Resolution, store: &Path, prefix: &Path, log: &mut String| {
                use std::fmt::Write;

                writeln!(
                    log,
                    "Checking {system} {}@{} ({})",
                    row.tool, row.version, row.store_path
                )?;
                let report = install(&client, &row.store_path, store, prefix, |key| match cache {
                    Some(dir) => File::open(dir.join(key)),
                    None => downloads.fetch(key, || download(work, key)),
                })
                .map_err(installation)?;
                let root = report.objects.first().ok_or("missing installed output")?;
                // check_bin requires the executable to be relocated or to need
                // no relocation at all, so other files may stay unchanged.
                if root.source.store_path != row.store_path || root.path.parent() != Some(prefix) {
                    return Err("expected the pinned output".into());
                }
                check_bin(row, &root.path, prefix).map_err(refused)?;
                writeln!(
                    log,
                    "{} verified objects, {} ELF changed, {} Mach-O signed",
                    report.objects.len(),
                    report.elf_files_changed,
                    report.macho_files_signed
                )?;
                Ok(())
            }
        };
        let mut failed = Vec::new();
        let mut checked = 0;
        let result = check_rows(work, &rows, jobs, worker, |row, outcome| {
            checked += 1;
            print!("{}", outcome.log);
            if let Some(error) = outcome.error {
                println!("FAILED: {error}");
                failed.push((row.clone(), error, outcome.cause));
            }
        });
        // List every failing row, even when a worker could not continue.
        for (row, error, _) in &failed {
            eprintln!(
                "FAILED {system} {}@{} ({}): {error}",
                row.tool, row.version, row.store_path
            );
        }
        result?;
        if !failed.is_empty() {
            if checked == rows.len() {
                write_unusable(&work.join("unusable.json"), &failed)?;
            }
            return Err(format!("{} of {checked} approved outputs failed", failed.len()).into());
        }
        if checked != rows.len() {
            return Err(format!("checked {checked} of {} approved outputs", rows.len()).into());
        }
        // A single row keeps the output discovery's native worker parses.
        if checked > 1 {
            println!("{checked} approved outputs verified on {jobs} workers");
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use serde_json::json;
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

        #[test]
        fn can_publish_a_read_only_directory_without_leaving_a_store() -> Result<()> {
            let work = tempfile::tempdir()?;
            probe_store(work.path())?;
            assert!(work.path().read_dir()?.next().is_none());
            Ok(())
        }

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
        fn verifies_cached_metadata_again_for_each_output() -> Result<()> {
            let work = tempfile::tempdir()?;
            let client = Client::default();
            let mut downloads = Downloads::default();
            let root = fixture().store_path;
            let first = client.resolve(&root, |key| {
                downloads.fetch(key, || {
                    let file = NamedTempFile::new_in(work.path())?;
                    fs::copy(
                        Path::new("tests/fixtures/jq-1.8.2/cache").join(key),
                        file.path(),
                    )?;
                    Ok(file)
                })
            })?;
            assert_eq!(first.len(), 7);
            let again = client.resolve(&root, |key| {
                downloads.fetch(key, || panic!("duplicate request"))
            })?;
            assert_eq!(again, first);

            // An in-place, same-size edit passes the file identity checks.
            // The client still has to verify the signature on a cache hit.
            let path = &downloads.entries[0].path;
            let data = fs::read_to_string(path)?;
            fs::write(path, data.replace("NarSize: 35680", "NarSize: 35681"))?;
            let err = client
                .resolve(&root, |key| downloads.fetch(key, || panic!()))
                .unwrap_err();
            assert!(err.to_string().contains("no valid trusted signature"));
            drop(downloads);
            assert!(work.path().read_dir()?.next().is_none());
            Ok(())
        }

        #[test]
        fn bounds_downloads_and_retains_recent_entries() -> Result<()> {
            let work = tempfile::tempdir()?;
            let mut downloads = Downloads::default();
            let response = |size| {
                let file = NamedTempFile::new_in(work.path())?;
                file.as_file().set_len(size)?;
                Ok(file)
            };
            let slots = Downloads::MAX_BYTES / Downloads::MAX_ENTRY;
            for i in 0..slots {
                downloads.fetch(&i.to_string(), || response(Downloads::MAX_ENTRY))?;
            }
            downloads.fetch("0", || panic!())?;
            downloads.fetch("extra", || response(1))?;
            assert!(!downloads.entries.iter().any(|e| e.key == "1"));
            assert_eq!(
                downloads.bytes,
                Downloads::MAX_BYTES - Downloads::MAX_ENTRY + 1
            );
            for _ in 0..2 {
                let large = downloads.fetch("large", || response(Downloads::MAX_ENTRY + 1))?;
                assert_eq!(large.metadata()?.len(), Downloads::MAX_ENTRY + 1);
                downloads.fetch("0", || panic!())?;
            }
            for i in 0..Downloads::MAX_ENTRIES {
                downloads.fetch(&format!("tiny-{i}"), || response(1))?;
            }
            assert_eq!(work.path().read_dir()?.count(), Downloads::MAX_ENTRIES);
            assert_eq!(downloads.bytes, Downloads::MAX_ENTRIES as u64);
            Ok(())
        }

        #[test]
        fn never_reuses_failed_downloads_or_follows_replaced_paths() -> Result<()> {
            let work = tempfile::tempdir()?;
            let mut downloads = Downloads::default();
            assert!(
                downloads
                    .fetch("key", || Err(io::Error::other("failed")))
                    .is_err()
            );
            downloads.fetch("key", || NamedTempFile::new_in(work.path()))?;
            let path = &downloads.entries[0].path;
            let target = work.path().join("target");
            fs::rename(path, &target)?;
            std::os::unix::fs::symlink(&target, path)?;
            assert!(downloads.fetch("key", || panic!()).is_err());
            drop(downloads);
            assert!(target.is_file());
            Ok(())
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
            let checked = AtomicUsize::new(0);
            let mut reported = 0;
            let worker = || {
                |_: &Resolution, store: &Path, prefix: &Path, _: &mut String| -> Result<()> {
                    let count = checked.load(SeqCst);
                    assert_eq!(work.path().read_dir()?.count(), 2);
                    assert!(prefix.read_dir()?.next().is_none());
                    assert_eq!(store.read_dir()?.count(), count % STORE_BATCH);
                    let object = store.join(count.to_string());
                    fs::create_dir(&object)?;
                    symlink(&target, object.join("link"))?;
                    fs::set_permissions(&object, fs::Permissions::from_mode(0o555))?;
                    symlink(&target, prefix.join("link"))?;
                    fs::write(prefix.join("data"), b"relocated")?;
                    // A relocated object is sealed like a published tree.
                    let sealed = prefix.join("object");
                    fs::create_dir(&sealed)?;
                    fs::write(sealed.join("bin"), b"relocated")?;
                    symlink(&target, sealed.join("link"))?;
                    fs::set_permissions(sealed.join("bin"), fs::Permissions::from_mode(0o555))?;
                    fs::set_permissions(&sealed, fs::Permissions::from_mode(0o555))?;
                    checked.fetch_add(1, SeqCst);
                    Ok(())
                }
            };
            check_rows(work.path(), &rows, 1, worker, |_, outcome| {
                assert!(outcome.error.is_none());
                reported += 1;
            })?;
            assert_eq!(checked.load(SeqCst), rows.len());
            assert_eq!(reported, rows.len());
            assert!(work.path().read_dir()?.next().is_none());
            assert_eq!(target.metadata()?.permissions().mode() & 0o777, 0o755);
            assert_eq!(fs::read(target.join("data"))?, b"unchanged");
            Ok(())
        }

        fn numbered(count: usize) -> Vec<Resolution> {
            (0..count)
                .map(|i| Resolution {
                    version: i.to_string(),
                    ..fixture()
                })
                .collect()
        }

        #[test]
        fn reports_rows_in_order_and_lists_every_failure() -> Result<()> {
            let work = tempfile::tempdir()?;
            let rows = numbered(4 * STORE_BATCH + 3);
            let worker = || {
                |row: &Resolution, store: &Path, prefix: &Path, log: &mut String| -> Result<()> {
                    use std::fmt::Write;

                    // Workers never share a prefix or a store.
                    assert!(prefix.read_dir()?.next().is_none());
                    let marker = store.join(&row.version);
                    fs::File::create_new(&marker)?;
                    fs::write(prefix.join("owner"), &row.version)?;
                    let n: usize = row.version.parse()?;
                    // Let later batches finish first.
                    if n < STORE_BATCH {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    assert_eq!(fs::read_to_string(prefix.join("owner"))?, row.version);
                    writeln!(log, "checked {n}")?;
                    if n % 7 == 3 {
                        return Err(format!("row {n} failed").into());
                    }
                    Ok(())
                }
            };
            let mut order = Vec::new();
            let mut failures = Vec::new();
            check_rows(work.path(), &rows, 4, worker, |row, outcome| {
                assert_eq!(outcome.log, format!("checked {}\n", row.version));
                order.push(row.version.clone());
                if let Some(error) = outcome.error {
                    failures.push(error);
                }
            })?;
            let expected: Vec<_> = rows.iter().map(|row| row.version.clone()).collect();
            assert_eq!(order, expected);
            let expected: Vec<_> = (0..rows.len())
                .filter(|n| n % 7 == 3)
                .map(|n| format!("row {n} failed"))
                .collect();
            assert_eq!(failures, expected);
            assert!(work.path().read_dir()?.next().is_none());
            Ok(())
        }

        // The install fixture is a fresh copy of a signed cache each time.
        fn install_from(change: impl Fn(&Path)) -> Outcome {
            // The installer needs a private, canonical parent.
            let temp = tempfile::Builder::new()
                .permissions(fs::Permissions::from_mode(0o700))
                .tempdir()
                .unwrap();
            let work = temp.path().canonicalize().unwrap();
            let cache = work.join("cache");
            fs::create_dir(&cache).unwrap();
            for file in fs::read_dir("tests/fixtures/jq-1.8.2/cache").unwrap() {
                let file = file.unwrap();
                if file.file_type().unwrap().is_file() {
                    fs::copy(file.path(), cache.join(file.file_name())).unwrap();
                }
            }
            change(&cache);
            let client = Client::default();
            let worker = || {
                |row: &Resolution, store: &Path, prefix: &Path, _: &mut String| {
                    install(&client, &row.store_path, store, prefix, |key| {
                        File::open(cache.join(key))
                            .map_err(|_| io::Error::other(NotDelivered(format!("no {key}"))))
                    })
                    .map_err(installation)?;
                    Ok(())
                }
            };
            let mut seen = None;
            check_rows(&work, &[fixture()], 1, worker, |_, outcome| {
                seen = Some(outcome);
            })
            .unwrap();
            seen.unwrap()
        }

        #[test]
        fn only_a_wrong_signature_or_hash_cannot_be_left_out() {
            let root = fixture().store_path["/nix/store/".len()..][..32].to_owned() + ".narinfo";
            let missing = install_from(|cache| fs::remove_file(cache.join(&root)).unwrap());
            let error = missing.error.unwrap();
            assert!(error.starts_with("cache request"), "{error}");
            assert_eq!(missing.cause, Some(Cause::Cache));
            // The fixture holds the signed metadata but none of the archives.
            let missing = install_from(|_| {});
            let error = missing.error.unwrap();
            assert!(error.contains(": no nar/"), "{error}");
            assert_eq!(missing.cause, Some(Cause::Cache));
            let damaged = install_from(|cache| {
                fs::create_dir(cache.join("nar")).unwrap();
                for file in fs::read_dir(cache).unwrap() {
                    let path = file.unwrap().path();
                    if path.is_file() {
                        let text = fs::read_to_string(path).unwrap();
                        let url = text.lines().find_map(|line| line.strip_prefix("URL: "));
                        fs::write(cache.join(url.unwrap()), b"damaged").unwrap();
                    }
                }
            });
            let error = damaged.error.unwrap();
            assert!(!error.contains("no nar/"), "{error}");
            assert_eq!(damaged.cause, None, "{error}");
            let forged = install_from(|cache| {
                let path = cache.join(&root);
                let text = fs::read_to_string(&path).unwrap();
                fs::write(&path, text.replace("NarSize: ", "NarSize: 1")).unwrap();
            });
            let error = forged.error.unwrap();
            assert!(error.contains("no valid trusted signature"), "{error}");
            assert_eq!(forged.cause, None);
        }

        #[test]
        fn only_absence_and_transfer_failures_count_as_not_delivered() {
            for (exit, http) in [(22, "404"), (22, "503"), (6, "000"), (28, "200")] {
                assert!(not_delivered(Some(exit), http.as_bytes()), "{exit} {http}");
            }
            // Refused, redirected, too large, not written, wrong certificate.
            for (exit, http) in [
                (22, "403"),
                (22, "429"),
                (0, "302"),
                (63, "200"),
                (23, "200"),
                (60, "000"),
            ] {
                assert!(!not_delivered(Some(exit), http.as_bytes()), "{exit} {http}");
            }
            assert!(!not_delivered(None, b"000"));
            assert!(!not_delivered(Some(28), b"403"));
            assert!(!not_delivered(Some(18), b"302"));
        }

        #[test]
        fn a_wrong_hash_stops_and_a_refused_relocation_does_not() {
            let store = |reason| jdix_store::Error::Store {
                path: "/nix/store/x".into(),
                source: io::Error::new(io::ErrorKind::InvalidData, reason),
            };
            assert!(!installation(store("SHA-256 mismatch").into()).is::<Unusable>());
            assert!(!installation(jdix_store::Error::Limit.into()).is::<Unusable>());
            assert!(!refused(CannotCheck("no codesign".into()).into()).is::<Unusable>());
            assert!(refused("a script".into()).is::<Unusable>());
            assert!(installation(io::Error::other("refused").into()).is::<Unusable>());
        }

        #[test]
        fn names_the_failed_rows_only_if_each_can_be_left_out() -> Result<()> {
            let work = tempfile::tempdir()?;
            let file = work.path().join("unusable.json");
            let row = fixture();
            let failed = |cause| (row.clone(), "why".to_owned(), cause);
            write_unusable(&file, &[failed(Some(Cause::Cache)), failed(None)])?;
            assert!(!file.exists());
            write_unusable(
                &file,
                &[failed(Some(Cause::Cache)), failed(Some(Cause::Install))],
            )?;
            let written: serde_json::Value = serde_json::from_slice(&fs::read(&file)?)?;
            assert_eq!(
                written,
                json!([
                    {"row": row, "reason": "why", "outside": true},
                    {"row": row, "reason": "why", "outside": false},
                ])
            );
            Ok(())
        }

        #[test]
        fn small_selections_still_fan_out_across_workers() -> Result<()> {
            assert_eq!(batch_size(1, 8), 1);
            assert_eq!(batch_size(3, 4), 1);
            assert_eq!(batch_size(5, 4), 1);
            assert_eq!(batch_size(12, 4), 3);
            assert_eq!(batch_size(100, 4), STORE_BATCH);

            let work = tempfile::tempdir()?;
            let rows = numbered(3);
            let barrier = std::sync::Barrier::new(3);
            let mut order = Vec::new();
            let worker = || {
                let barrier = &barrier;
                move |row: &Resolution, _: &Path, _: &Path, log: &mut String| -> Result<()> {
                    use std::fmt::Write;
                    // Every row must run concurrently on its own worker to pass the barrier.
                    barrier.wait();
                    writeln!(log, "row {}", row.version)?;
                    Ok(())
                }
            };
            check_rows(work.path(), &rows, 4, worker, |row, outcome| {
                assert!(outcome.error.is_none());
                assert_eq!(outcome.log, format!("row {}\n", row.version));
                order.push(row.version.clone());
            })?;
            assert_eq!(order, vec!["0", "1", "2"]);
            Ok(())
        }

        #[test]
        fn refuses_existing_work_and_stops_on_cleanup_failure() -> Result<()> {
            for name in ["store0", "p0"] {
                let work = tempfile::tempdir()?;
                let existing = work.path().join(name);
                fs::create_dir(&existing)?;
                fs::write(existing.join("keep"), b"mine")?;
                let worker = || {
                    |_: &Resolution, _: &Path, _: &Path, _: &mut String| -> Result<()> {
                        panic!("no row is checked in an existing directory")
                    }
                };
                assert!(check_rows(work.path(), &[fixture()], 1, worker, |_, _| panic!()).is_err());
                assert_eq!(fs::read(existing.join("keep"))?, b"mine");
            }

            let work = tempfile::tempdir()?;
            let calls = AtomicUsize::new(0);
            let worker = || {
                |_: &Resolution, _: &Path, prefix: &Path, _: &mut String| -> Result<()> {
                    calls.fetch_add(1, SeqCst);
                    fs::remove_dir(prefix)?;
                    Ok(())
                }
            };
            let result = check_rows(work.path(), &[fixture(), fixture()], 1, worker, |_, _| {
                panic!("a row without a reclaimed prefix is not reported")
            });
            assert!(result.is_err());
            assert_eq!(calls.load(SeqCst), 1);

            // One worker's failure stops the others from taking more batches.
            let work = tempfile::tempdir()?;
            let rows = numbered(8 * STORE_BATCH);
            let calls = AtomicUsize::new(0);
            let worker = || {
                |row: &Resolution, _: &Path, prefix: &Path, _: &mut String| -> Result<()> {
                    calls.fetch_add(1, SeqCst);
                    if row.version == "0" {
                        fs::remove_dir(prefix)?;
                    } else {
                        std::thread::sleep(std::time::Duration::from_millis(2));
                    }
                    Ok(())
                }
            };
            let mut reported = 0;
            let result = check_rows(work.path(), &rows, 2, worker, |_, outcome| {
                assert!(outcome.error.is_none());
                reported += 1;
            });
            assert!(result.unwrap_err().to_string().starts_with("check worker "));
            assert!(calls.load(SeqCst) < rows.len());
            assert!(reported < rows.len());
            Ok(())
        }

        #[test]
        fn detects_wrong_architecture_or_file_type_without_running_code() {
            let mut elf = [0; 20];
            elf[..6].copy_from_slice(b"\x7fELF\x02\x01");
            elf[16..].copy_from_slice(&[3, 0, 62, 0]);
            assert!(executable("x86_64-linux", &elf));
            assert!(!executable("aarch64-linux", &elf));
            elf[18] = 183; // EM_AARCH64
            assert!(!executable("x86_64-linux", &elf));
            assert!(executable("aarch64-linux", &elf));
            elf[16] = 1; // ET_REL
            assert!(!executable("aarch64-linux", &elf));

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
            assert!(mentions(&bytes[..], prefix).unwrap().prefix);
            assert!(
                !mentions(&b"/tmp/p2/object/bin/demo"[..], prefix)
                    .unwrap()
                    .prefix
            );
        }

        #[test]
        fn finds_original_store_paths_across_reads() {
            let prefix = Path::new("/tmp/p");
            let found = |bytes: &[u8]| mentions(bytes, prefix).unwrap();
            assert_eq!(found(b"static"), Mentions::default());
            let mut bytes = vec![0; 65531];
            bytes.extend_from_slice(b"/nix/store/0000-lib");
            assert_eq!(
                found(&bytes),
                Mentions {
                    prefix: false,
                    store: true
                }
            );
            bytes.extend_from_slice(b" /tmp/p/0000-lib");
            assert_eq!(
                found(&bytes),
                Mentions {
                    prefix: true,
                    store: true
                }
            );
        }

        fn elf(interpreter: bool) -> Result<File> {
            let mut bytes = vec![0; 64 + 2 * 56];
            bytes[..6].copy_from_slice(b"\x7fELF\x02\x01");
            bytes[16..20].copy_from_slice(&[2, 0, 62, 0]);
            bytes[0x20..0x28].copy_from_slice(&64_u64.to_le_bytes());
            bytes[0x36..0x38].copy_from_slice(&56_u16.to_le_bytes());
            bytes[0x38..0x3a].copy_from_slice(&2_u16.to_le_bytes());
            bytes[64..68].copy_from_slice(&1_u32.to_le_bytes()); // PT_LOAD
            let second = if interpreter { 3_u32 } else { 4 }; // PT_INTERP or PT_NOTE
            bytes[120..124].copy_from_slice(&second.to_le_bytes());
            let mut file = tempfile::tempfile()?;
            io::Write::write_all(&mut file, &bytes)?;
            Ok(file)
        }

        #[test]
        fn a_static_executable_has_no_interpreter() -> Result<()> {
            assert!(!has_interpreter(&mut elf(false)?)?);
            assert!(has_interpreter(&mut elf(true)?)?);
            let mut truncated = tempfile::tempfile()?;
            io::Write::write_all(&mut truncated, b"\x7fELF\x02\x01")?;
            assert!(has_interpreter(&mut truncated).is_err());
            Ok(())
        }

        fn installed(contents: &[u8], mode: u32) -> Result<tempfile::TempDir> {
            let dir = tempfile::tempdir()?;
            fs::create_dir_all(dir.path().join("p0/out/bin"))?;
            let bin = dir.path().join("p0/out/bin/demo");
            fs::write(&bin, contents)?;
            fs::set_permissions(&bin, fs::Permissions::from_mode(mode))?;
            Ok(dir)
        }

        #[test]
        fn looks_for_the_program_of_the_tool() -> Result<()> {
            let mut file = elf(false)?;
            let mut contents = Vec::new();
            io::Seek::rewind(&mut file)?;
            file.read_to_end(&mut contents)?;
            for (tool, program) in [
                ("kubernetes-helm", "helm"),
                ("miller", "mlr"),
                ("opentofu", "tofu"),
                ("ripgrep", "rg"),
                ("yq-go", "yq"),
            ] {
                let dir = installed(&contents, 0o555)?;
                let prefix = dir.path().join("p0").canonicalize()?;
                let bin = prefix.join("out/bin");
                let mut row = fixture();
                row.system = "x86_64-linux".into();
                row.tool = tool.into();
                fs::rename(bin.join("demo"), bin.join(tool))?;
                assert!(check_bin(&row, &prefix.join("out"), &prefix).is_err());
                fs::rename(bin.join(tool), bin.join(program))?;
                check_bin(&row, &prefix.join("out"), &prefix)?;
            }
            Ok(())
        }

        #[test]
        fn accepts_relocated_or_self_contained_linux_executables() -> Result<()> {
            let check = |contents: &[u8]| -> Result<()> {
                let dir = installed(contents, 0o555)?;
                let prefix = dir.path().join("p0").canonicalize()?;
                let mut row = fixture();
                row.system = "x86_64-linux".into();
                row.tool = "demo".into();
                check_bin(&row, &prefix.join("out"), &prefix)
            };
            let mut file = elf(false)?;
            let mut static_elf = Vec::new();
            io::Seek::rewind(&mut file)?;
            file.read_to_end(&mut static_elf)?;
            check(&static_elf)?;

            let mut file = elf(true)?;
            let mut dynamic = Vec::new();
            io::Seek::rewind(&mut file)?;
            file.read_to_end(&mut dynamic)?;
            let error = check(&dynamic).unwrap_err().to_string();
            assert!(
                error.starts_with("expected relocated native executable"),
                "{error}"
            );
            // A relocated dynamic executable names the prefix, as any path
            // under it ends up in the installed file.
            let dir = installed(&dynamic, 0o555)?;
            let prefix = dir.path().join("p0").canonicalize()?;
            let mut relocated = dynamic.clone();
            relocated.extend_from_slice(
                prefix
                    .join("0000-glibc/lib/ld.so")
                    .as_os_str()
                    .as_encoded_bytes(),
            );
            fs::set_permissions(
                prefix.join("out/bin/demo"),
                fs::Permissions::from_mode(0o755),
            )?;
            fs::write(prefix.join("out/bin/demo"), &relocated)?;
            let mut row = fixture();
            row.system = "x86_64-linux".into();
            row.tool = "demo".into();
            check_bin(&row, &prefix.join("out"), &prefix)?;

            let mut unrelocated = static_elf.clone();
            unrelocated.extend_from_slice(b"/nix/store/0000-lib");
            assert!(check(&unrelocated).is_err());

            let error = check(b"#!/nix/store/0000-bash/bin/bash\n")
                .unwrap_err()
                .to_string();
            assert!(error.ends_with("found a script"), "{error}");
            let error = check(b"#!/bin/sh\n").unwrap_err().to_string();
            assert!(error.ends_with("found a script"), "{error}");
            Ok(())
        }
    }
}
