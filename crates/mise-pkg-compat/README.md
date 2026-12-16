# Local compatibility probes

`mise_pkg_compat::run(root, artifact, relocation_version, case)` runs one Linux
probe. Supply a dedicated immutable staging directory with its own loader,
libraries, program and empty `tmp/`, a reader for the original artifact bytes,
an exact relocation implementation ID, and a `Case`. Paths are absolute inside
the sandbox. Use only public fixture data in the case, including arguments.

Serialize the returned `Report` as JSON. Compare the entire `key` when grouping
results. Schema 1 includes SHA-256 of the input stream, a separate staged tree
digest (relative paths, modes, file contents and symlink targets), kernel
release, architecture, a fingerprint of the first CPU's model, features and
microcode where available, relocation version and expectations. Tree bytes
count regular files per path. Timing includes tracing and sandbox startup.

When combining reports from different versions, group by the complete JSON
`key` or check `key.schema` before decoding with a typed reader. Schema 1 uses
the JSON number `1`. Schema 2 uses the string `"stdin-v2"` so older numeric
readers reject these reports before they can silently drop `case.stdin`.

JSON is the supported exchange format. The new reader needs a self-describing
format to distinguish the two tags. Before upgrading from a binary format
such as bincode, use the original reader to export schema 1 reports to JSON.
Keep the originals until the new reader decodes every report and you have
compared the keys and failure lists with the original reader's output.
Treat an unreadable report as missing evidence.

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

## Replay a filter locally

The Linux example reads a JSON case and prints a JSON report. It exits nonzero
on mismatches or setup errors. Verify and stage the artifact separately before
running the example. It hashes the supplied bytes but cannot authenticate them.

For example, with a statically linked echo filter at `/filter` in the staged
root, this case checks that the filter copies `42` and a newline unchanged.

```json
{
  "program": "/filter",
  "args": [],
  "stdin": [52, 50, 10],
  "stdout": [52, 50, 10],
  "libraries": [],
  "children": []
}
```

```sh
cargo run --offline --locked -p mise-pkg-compat --example probe -- \
  "$root" "$artifact" "$relocation_version" case.json
```

Use byte arrays for both streams. Schema 2 records nonempty stdin in the key
and sends up to 4096 bytes over a pipe followed by EOF. Larger inputs fail
before launch. Omit stdin or use an empty array for the original schema 1
behavior with stdin connected to `/dev/null`. Keep fixture data public.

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
