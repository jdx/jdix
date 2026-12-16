# Local compatibility probes

`mise_pkg_compat::run(root, artifact, relocation_version, case)` runs one Linux
probe. Supply a dedicated immutable staging directory with its own loader,
libraries, program and empty `tmp/`, a reader for the original artifact bytes,
an exact relocation implementation ID, and a `Case`. Paths are absolute inside
the sandbox. Use only public fixture data in the case, including arguments.

Serialize the returned `Report` with Serde. Compare the entire `key` when grouping
results. Schema 1 includes SHA-256 of the input stream, a separate staged tree
digest (relative paths, modes, file contents and symlink targets), kernel
release, architecture, a fingerprint of the first CPU's model, features and
microcode where available, relocation version and expectations. Tree bytes
count regular files per path. Timing includes tracing and sandbox startup.
An empty failure list means success. Setup errors and incomplete traces return
an I/O error and must never count as a pass.

The runner uses `/usr/bin/{timeout,strace,bwrap}`, clears the environment,
mounts only the supplied root read-only, uses private tmpfs for HOME and
unshares the network and other namespaces. There is no unsandboxed fallback.
The ten-second timeout bounds execution. Use small, controlled probes only.
Captured output and traces have no size quota.

The trace checks successful descendant `execve` paths visible to strace and the union of executable
file-backed `mmap` and `mmap2` paths across the process tree. Use ordinary unescaped UTF-8
paths. A threaded re-exec may expose only a resumed syscall without a path.
The probe does not cover fork-only work, `execveat`, main process re-exec,
later `mprotect` changes or per-process library attribution.

## Local proof

On x86-64 glibc Linux with cc, bubblewrap user namespaces and a recent strace,
run the opt-in fixture and print its JSON report with

```sh
cargo test --locked --offline -p mise-pkg-compat --test linux -- --ignored --nocapture
```

The probe checks for loopback alone, a clean environment and no host passwd
file. It calls a shared library and runs a child. The test then forces a
fallback to an identical library at a different path and removes the child.
Ordinary workspace tests exercise synthetic traces without sandbox privileges.
