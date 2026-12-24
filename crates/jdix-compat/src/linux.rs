use super::{Case, Failure, Key, Report};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Instant;

fn hash_file(mut input: impl Read, hash: &mut Sha256) -> io::Result<u64> {
    let mut buf = [0; 32768];
    let mut total = 0;
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            return Ok(total);
        }
        hash.update(&buf[..n]);
        total += n as u64;
    }
}

fn field(hash: &mut Sha256, path: &Path) {
    let bytes = path.as_os_str().as_encoded_bytes();
    hash.update((bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}

// Frame paths and payloads independently. Do not follow staged symlinks.
fn tree(root: &Path, dir: &Path, hash: &mut Sha256) -> io::Result<u64> {
    if dir == root {
        hash.update(root.metadata()?.permissions().mode().to_le_bytes());
    }
    let mut entries = fs::read_dir(dir)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<io::Result<Vec<_>>>()?;
    entries.sort();
    let mut bytes = 0;
    for path in entries {
        let meta = fs::symlink_metadata(&path)?;
        field(hash, path.strip_prefix(root).unwrap());
        hash.update(meta.permissions().mode().to_le_bytes());
        if meta.is_dir() {
            bytes += tree(root, &path, hash)?;
        } else if meta.is_symlink() {
            field(hash, &fs::read_link(path)?);
        } else if meta.is_file() {
            hash.update(meta.len().to_le_bytes());
            bytes += hash_file(fs::File::open(path)?, hash)?;
        } else {
            return Err(io::Error::other("unsupported special file in staged tree"));
        }
    }
    Ok(bytes)
}

#[derive(Default)]
struct Trace {
    libraries: BTreeSet<String>,
    children: Vec<String>,
    child_failed: bool,
}

// strace filters unsuccessful syscalls and writes pid-prefixed, complete lines.
// Ignore the tracer wrapper's own mappings before the requested exec.
fn parse(log: &str, program: &str) -> io::Result<Trace> {
    let mut trace = Trace::default();
    let mut wrapper = false;
    let mut main = None;
    let mut main_exited = false;
    let mut children = BTreeSet::new();
    for line in log.lines() {
        let Some((pid, call)) = line.split_once(' ') else {
            continue;
        };
        let call = call.trim_start();
        if let Some(exec) = call.strip_prefix("execve(\"") {
            let (path, _) = exec
                .split_once("\", ")
                .ok_or_else(|| io::Error::other("incomplete exec trace"))?;
            if !wrapper {
                if path != "/usr/bin/bwrap" {
                    return Err(io::Error::other("unexpected sandbox executable"));
                }
                wrapper = true;
            } else if main == Some(pid) {
                return Err(io::Error::other("main process re-exec is unsupported"));
            } else if main.is_some() {
                trace.children.push(path.to_owned());
                children.insert(pid);
            } else if path == program {
                main = Some(pid);
            }
        } else if main.is_some() && (call.starts_with("mmap(") || call.starts_with("mmap2(")) {
            let args: Vec<_> = call.splitn(5, ", ").collect();
            if args.len() == 5
                && args[2].contains("PROT_EXEC")
                && !args[3].contains("MAP_ANONYMOUS")
            {
                let path = args[4]
                    .split_once('<')
                    .and_then(|(_, fd)| fd.split_once(">, "))
                    .ok_or_else(|| io::Error::other("missing executable mapping path"))?
                    .0;
                trace.libraries.insert(path.to_owned());
            }
        } else if let Some(thread) = call
            .strip_prefix("+++ superseded by execve in pid ")
            .and_then(|s| s.strip_suffix(" +++"))
        {
            // A worker's exec takes over the leader PID. Only a later exit
            // or signal tells us whether the replacement succeeded.
            if main == Some(pid) {
                return Err(io::Error::other("main process re-exec is unsupported"));
            }
            if children.remove(thread) {
                children.insert(pid);
            }
        } else if call.starts_with("+++ exited with ") || call.starts_with("+++ killed by ") {
            if main == Some(pid) {
                main_exited = true;
            } else if children.remove(pid) && call != "+++ exited with 0 +++" {
                trace.child_failed = true;
            }
        }
    }
    if !main_exited || !children.is_empty() {
        return Err(io::Error::other(
            "missing program exec or incomplete child trace",
        ));
    }
    trace.children.sort();
    Ok(trace)
}

// A single Linux PIPE_BUF fits in a fresh empty pipe. Preload it and close
// the writer so even probes that read to EOF or exit early need no feeder.
fn probe_input(input: &[u8]) -> io::Result<Stdio> {
    if input.is_empty() {
        return Ok(Stdio::null());
    }
    if input.len() > 4096 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "probe stdin exceeds 4096 bytes",
        ));
    }
    let (reader, mut writer) = io::pipe()?;
    writer.write_all(input)?;
    Ok(reader.into())
}

/// Probe a small, immutable, self-contained root with a ten-second deadline.
/// Supply the original artifact stream and the exact relocation implementation ID.
/// Setup and missing trace evidence are errors, never compatibility passes.
pub fn run(
    root: &Path,
    artifact: impl Read,
    relocation_version: &str,
    mut case: Case,
) -> io::Result<Report> {
    let root = root.canonicalize()?;
    if root == Path::new("/")
        || relocation_version.trim().is_empty()
        || !case.program.starts_with('/')
    {
        return Err(io::Error::other(
            "expected staged root, relocation version and absolute program",
        ));
    }
    let stdin = probe_input(&case.stdin)?;
    case.children.sort();
    let mut hash = Sha256::new();
    let artifact_bytes = hash_file(artifact, &mut hash)?;
    let artifact_sha256 = hex::encode(hash.finalize_reset());
    let tree_bytes = tree(&root, &root, &mut hash)?;
    let tree_sha256 = hex::encode(hash.finalize());
    let cpuinfo = fs::read_to_string("/proc/cpuinfo")?;
    let cpu = cpuinfo
        .lines()
        .take_while(|line| !line.is_empty())
        .filter(|line| {
            matches!(
                line.split(':').next().unwrap().trim(),
                "model name" | "flags" | "Features" | "microcode"
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let host = format!(
        "linux-{}-{}-{}",
        std::env::consts::ARCH,
        fs::read_to_string("/proc/sys/kernel/osrelease")?.trim(),
        hex::encode(Sha256::digest(cpu))
    );
    // strace can lose individual records on a full filesystem. A blocking
    // pipe provides backpressure and keeps trace data separate from probe I/O.
    let (reader, writer) = io::pipe()?;
    let log = format!("/proc/{}/fd/{}", std::process::id(), writer.as_raw_fd());
    let capture = std::thread::Builder::new().spawn(move || io::read_to_string(reader))?;
    let start = Instant::now();
    let mut command = Command::new("/usr/bin/timeout");
    command
        .env_clear()
        .stdin(stdin)
        .args([
            "-s",
            "KILL",
            "10",
            "/usr/bin/strace",
            "--kill-on-exit",
            "-f",
            "-o",
        ])
        .arg(&log)
        .args([
            "-s",
            "4096",
            "-yy",
            "-e",
            "status=successful",
            "-e",
            "trace=execve,?mmap,?mmap2",
            "/usr/bin/bwrap",
            "--unshare-all",
            "--die-with-parent",
            "--new-session",
            "--clearenv",
            "--setenv",
            "HOME",
            "/tmp",
            "--ro-bind",
        ])
        .arg(root)
        .args(["/", "--tmpfs", "/tmp", "--chdir", "/", "--"])
        .arg(&case.program)
        .args(&case.args);
    // The sandbox gets only the descriptors it needs.
    agent_bridle_fdguard::deny_inherited_fds(&mut command);
    let output = command.output();
    drop(writer);
    let elapsed_us = start.elapsed().as_micros() as u64;
    let log = capture
        .join()
        .map_err(|_| io::Error::other("trace reader panicked"))??;
    let output = output?;
    let trace = parse(&log, &case.program).map_err(|err| {
        io::Error::other(format!(
            "{err}: {}",
            String::from_utf8_lossy(&output.stderr)
        ))
    })?;
    let mut failures = Vec::new();
    if !output.status.success() {
        failures.push(Failure::Exit);
    }
    if output.stdout != case.stdout {
        failures.push(Failure::Stdout);
    }
    if trace.libraries != case.libraries {
        failures.push(Failure::Libraries);
    }
    if trace.children != case.children {
        failures.push(Failure::Children);
    }
    if trace.child_failed {
        failures.push(Failure::ChildExit);
    }
    Ok(Report {
        key: Key {
            schema: if case.stdin.is_empty() { 1 } else { 2 },
            artifact_sha256,
            tree_sha256,
            host,
            relocation_version: relocation_version.into(),
            case,
        },
        artifact_bytes,
        tree_bytes,
        elapsed_us,
        stdout_bytes: output.stdout.len() as u64,
        stderr_bytes: output.stderr.len() as u64,
        exit_code: output.status.code(),
        libraries: trace.libraries,
        children: trace.children,
        failures,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_input_is_bounded_before_launch() {
        probe_input(&[0; 4096]).unwrap();
        assert_eq!(
            probe_input(&[0; 4097]).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    const START: &str = r#"1 execve("/usr/bin/bwrap", [], []) = 0
1 mmap(NULL, 4096, PROT_EXEC, MAP_PRIVATE, 3</host/lib.so>, 0) = 0x1000
2 execve("/probe", [], []) = 0
"#;

    #[test]
    fn tracks_exec_mappings_and_child_failure_even_if_parent_succeeds() {
        let log = format!(
            r#"{START}2 mmap(NULL, 4096, PROT_READ, MAP_PRIVATE, 3</data>, 0) = 0x2000
2 mmap(NULL, 4096, PROT_READ|PROT_EXEC, MAP_PRIVATE, 3</lib/a.so>, 0) = 0x3000
3 execve("/child", [], []) = 0
3 mmap2(NULL, 4096, PROT_EXEC, MAP_PRIVATE, 3</other/a.so>, 0) = 0x4000
3 +++ killed by SIGSEGV +++
2 +++ exited with 0 +++"#
        );
        let actual = parse(&log, "/probe").unwrap();
        assert_eq!(
            actual.libraries,
            ["/lib/a.so".into(), "/other/a.so".into()].into()
        );
        assert_eq!(actual.children, ["/child"]);
        assert!(actual.child_failed);
    }

    #[test]
    fn threaded_exec_waits_for_the_leaders_real_exit() {
        let log = format!(
            r#"{START}3 execve("/child", [], []) = 0
3 +++ superseded by execve in pid 4 +++
3 <... execve resumed>) = 0
2 +++ exited with 0 +++"#
        );
        assert!(parse(&log, "/probe").is_err());
        let success = format!("{log}\n3 +++ exited with 0 +++");
        assert!(!parse(&success, "/probe").unwrap().child_failed);
        let failed = format!("{log}\n3 +++ exited with 1 +++");
        assert!(parse(&failed, "/probe").unwrap().child_failed);
        let main_exec = success.replace("3 +++ superseded", "2 +++ superseded");
        assert!(parse(&main_exec, "/probe").is_err());
        let worker = success.replace("3 execve", "4 execve");
        assert!(!parse(&worker, "/probe").unwrap().child_failed);
    }

    #[test]
    fn rejects_missing_or_incomplete_evidence() {
        assert!(parse(START, "/probe").is_err());
        assert!(parse(START, "/other").is_err());
        let log = format!("{START}3 execve(\"/child\", [], []) = 0\n2 +++ exited with 0 +++");
        assert!(parse(&log, "/probe").is_err());
        let log = format!(
            "{START}2 mmap(NULL, 4096, PROT_EXEC, MAP_PRIVATE, 3, 0) = 0x3000\n2 +++ exited with 0 +++"
        );
        assert!(parse(&log, "/probe").is_err());
    }

    #[test]
    fn walks_deep_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let leaf = root.join("d/".repeat(48));
        fs::create_dir_all(&leaf).unwrap();
        fs::write(leaf.join("lib"), b"abc").unwrap();
        assert_eq!(tree(root, root, &mut Sha256::new()).unwrap(), 3);
    }

    #[test]
    fn tree_identity_is_location_independent_and_tracks_same_size_edits() {
        let mut hashes = vec![];
        for (content, mode) in [
            ("abc", 0o700),
            ("abc", 0o700),
            ("abd", 0o700),
            ("abc", 0o755),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            fs::set_permissions(root, fs::Permissions::from_mode(mode)).unwrap();
            fs::write(root.join("lib"), content).unwrap();
            std::os::unix::fs::symlink("/missing", root.join("link")).unwrap();
            let mut hash = Sha256::new();
            assert_eq!(tree(root, root, &mut hash).unwrap(), 3);
            hashes.push(hash.finalize());
        }
        assert_eq!(hashes[0], hashes[1]);
        assert_ne!(hashes[0], hashes[2]);
        assert_ne!(hashes[0], hashes[3]);
    }
}
