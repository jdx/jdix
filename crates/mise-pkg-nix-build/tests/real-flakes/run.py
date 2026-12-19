#!/usr/bin/env python3
"""Compare native evaluation of real locked flakes with official Nix 2.36.

Local only. See README.md. Reads `cohort.tsv`, `git/<id>/` and `nars/`
from the data directory and writes `results/` there (or `--results`). Both
evaluators run in Bubblewrap with no network, an empty home and no
credentials. On macOS only the native side runs, under Seatbelt, against the
official rows a Linux run recorded (`--recorded-nix`). Comparing builds and
runs nothing from a project; `--realize`, `--develop` and `--develop-local`
do, sandboxed.
"""

import argparse
import concurrent.futures
import contextlib
import fcntl
import hashlib
import json
import os
import platform
import re
import select
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

DARWIN = platform.system() == "Darwin"
NIX_ARCHIVE_SHA256 = "c4d1aed088f62aa729823cffa3269e880de6ce6102fecb8909f2821eedb2f2eb"
NIX = "/nix/store/wmva6d5hsanyh2lbl08fcc5a3xhn1szq-nix-2.36.0/bin/nix"
TIMEOUT = 900
MEMORY = 24 << 30
# The selection order of `nix build`, `nix develop` and `nix run`.
CHAINS = {
    "package": [("packages", "default"), ("defaultPackage", None)],
    "shell": [
        ("devShells", "default"),
        ("devShell", None),
        ("packages", "default"),
        ("defaultPackage", None),
    ],
    "app": [
        ("apps", "default"),
        ("defaultApp", None),
        ("packages", "default"),
        ("defaultPackage", None),
    ],
}
NIX_OPTIONS = [
    "--extra-experimental-features", "nix-command flakes",
    "--offline", "--no-accept-flake-config", "--no-eval-cache",
    "--no-substitute", "--option", "substituters", "",
    "--option", "builders", "", "--option", "max-jobs", "0",
    "--option", "allow-import-from-derivation", "false",
    "--option", "use-registries", "false",
]
# Selections use explicit attribute paths, so this only matters where an
# expression consults the evaluating host's system.
SYSTEM_OPTION = "system"
CATEGORY = {"package": "packages", "shell": "devShells", "app": "apps"}
FLAKE = "git+file:///project?shallow=1"


def enumerate_expressions(system):
    """One evaluation per category, so a category that fails to evaluate (for
    example a flake-parts partition that fetches a second lock) is unknown,
    not absent, and does not hide the others."""
    expressions = {
        category: f"""
let
  o = (builtins.getFlake "{FLAKE}").outputs;
  s = "{system}";
in
  if o ? {category} && o.{category} ? ${{s}} then builtins.attrNames o.{category}.${{s}} else [ ]
"""
        for category in ("packages", "apps", "devShells")
    }
    expressions["legacy"] = f"""
let
  o = (builtins.getFlake "{FLAKE}").outputs;
in
  builtins.filter (a: o ? ${{a}} && o.${{a}} ? "{system}") [ "defaultPackage" "defaultApp" "devShell" ]
"""
    return expressions

MAIN_PROGRAM = "p: p.meta.mainProgram or null"
APP_PROGRAM = (
    "a: { program = builtins.unsafeDiscardStringContext a.program; "
    "drvs = builtins.attrNames (builtins.getContext a.program); }"
)


# GNU time runs inside each sandbox. Outside, Bubblewrap's PID namespace
# hides the evaluator's resource usage, and a child forked directly from
# Python would inherit this process's RSS high-water mark.
TIME_MOUNTS = [
    "--ro-bind", "/usr/bin/time", "/usr/bin/time",
    "--ro-bind", "/usr/lib/x86_64-linux-gnu/libc.so.6", "/usr/lib/x86_64-linux-gnu/libc.so.6",
    "--ro-bind", "/usr/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2", "/lib64/ld-linux-x86-64.so.2",
]


def measured(sandbox, inner, stdout, stderr, timeout=TIMEOUT, stdin=subprocess.DEVNULL, mounts=TIME_MOUNTS):
    """Run inner inside sandbox and return (exit code, wall seconds, peak RSS in MiB).
    `sandbox` is a Bubblewrap command line ending before `--`."""
    with tempfile.TemporaryDirectory() as report:
        cmd = [*prlimit(), *sandbox, *mounts, "--bind", report, "/report", "--",
               "/usr/bin/time", "-f", "%e %M", "-o", "/report/time", *inner]
        rc = run_limited(cmd, timeout, 5, stdout=stdout, stderr=stderr, stdin=stdin)
        try:
            fields = Path(report, "time").read_text().split()
            return rc, float(fields[-2]), round(int(fields[-1]) / 1024)
        except (OSError, IndexError, ValueError):
            return rc, None, None


def prlimit():
    return ["prlimit", f"--as={MEMORY}", "--core=0", "--"]


def time_command(report):
    """The host's time(1) writing wall seconds and peak RSS to `report`."""
    if DARWIN:
        return ["/usr/bin/time", "-l", "-o", str(report)]
    return ["/usr/bin/time", "-f", "%e %M", "-o", str(report)]


def read_time(report):
    """(wall seconds, peak RSS in MiB) from a time_command report, or Nones.
    GNU time reports KiB; macOS reports bytes."""
    try:
        text = Path(report).read_text()
        if DARWIN:
            seconds = float(re.search(r"([0-9.]+) real", text).group(1))
            rss = int(re.search(r"(\d+)\s+maximum resident set size", text).group(1))
            return seconds, round(rss / (1 << 20))
        fields = text.split()
        return float(fields[-2]), round(int(fields[-1]) / 1024)
    except (OSError, AttributeError, IndexError, ValueError):
        return None, None


def sbpl_string(path):
    """A Seatbelt (SBPL) string literal: only `\\` and `"` are escaped, and
    other characters, including non-ASCII ones, stand for themselves."""
    text = str(path)
    if any(ord(c) < 0x20 or c == "\x7f" for c in text):
        raise ValueError(f"control character in sandbox path {text!r}")
    return '"' + text.replace("\\", "\\\\").replace('"', '\\"') + '"'


# Commands started by run_limited and not yet waited for. Each runs in its
# own session, out of reach of the terminal's signals, so an interrupted
# driver stops them itself.
RUNNING = set()
RUNNING_LOCK = threading.Lock()
STOPPING = threading.Event()


def run_limited(cmd, limit, grace, **kwargs):
    """Run `cmd` in a new process group and return its exit status, or 124 as
    timeout(1) does after `limit` seconds. When it exits or times out, the
    rest of its group gets SIGTERM, and SIGKILL once it has had `grace`
    seconds to exit, so the programs it started stop too. A descendant that
    leaves the group gets neither; pass files, not pipes, for output, which
    such a process could hold open."""
    with RUNNING_LOCK:
        if STOPPING.is_set():
            raise KeyboardInterrupt
        proc = subprocess.Popen(cmd, start_new_session=True, **kwargs)
        RUNNING.add(proc)
    try:
        exited = wait_unreaped(proc, limit)
    finally:
        # Also after a normal exit: a program it forked may still run.
        stop_groups([proc], grace)
        # Reap the leader only now and under the lock: until then its pid,
        # which names the group, cannot be reused by another process.
        with RUNNING_LOCK:
            status = proc.wait()
            RUNNING.discard(proc)
    return status if exited else 124


def wait_unreaped(proc, limit):
    """Whether `proc` exits within `limit` seconds. It is left unreaped."""
    deadline = time.monotonic() + limit
    delay = 0.005
    while not leader_exited(proc):
        if time.monotonic() >= deadline:
            return False
        time.sleep(delay)
        delay = min(delay * 2, 0.1)
    return True


def leader_exited(proc):
    """Whether `proc` has exited, without reaping it."""
    if hasattr(os, "waitid"):
        # macOS reports a stopped child too, even without WSTOPPED.
        result = os.waitid(os.P_PID, proc.pid, os.WEXITED | os.WNOHANG | os.WNOWAIT)
        return result is not None and result.si_code in (os.CLD_EXITED, os.CLD_KILLED, os.CLD_DUMPED)
    # macOS before Python 3.13 has no waitid. A kqueue exit filter fires at
    # once for an exited process or refuses one that is a zombie already.
    kqueue = select.kqueue()
    try:
        event = select.kevent(proc.pid, filter=select.KQ_FILTER_PROC,
                              flags=select.KQ_EV_ADD | select.KQ_EV_ONESHOT, fflags=select.KQ_NOTE_EXIT)
        return bool(kqueue.control([event], 1, 0))
    except ProcessLookupError:
        return True
    finally:
        kqueue.close()


def descendant_groups(pgids):
    """The groups of descendants of the members of `pgids` that left their
    group, as the library's local builders do on macOS. Seatbelt does not
    stop a builder whose parent died, so the driver stops these groups too.
    Found while a tracked group still links them: an orphan's parent is no
    longer its ancestor."""
    table = subprocess.run(["ps", "-A", "-o", "pid=,ppid=,pgid="], capture_output=True, text=True).stdout
    children, group = {}, {}
    for line in table.splitlines():
        pid, ppid, pgid = map(int, line.split())
        children.setdefault(ppid, []).append(pid)
        group[pid] = pgid
    # From every member, as a leader may be gone.
    found, stack = set(), [pid for pid, pgid in group.items() if pgid in pgids]
    while stack:
        for child in children.get(stack.pop(), []):
            stack.append(child)
            found.add(group[child])
    return found - set(pgids) - {os.getpgrp()}


def stopped(pgids, limit=2):
    """Wait up to `limit` seconds until every process in `pgids` is stopped
    or a zombie. `killpg` returns before a signal lands, and a process
    still running could start another group after a scan."""
    deadline = time.monotonic() + limit
    while True:
        table = subprocess.run(["ps", "-A", "-o", "pgid=,stat="], capture_output=True, text=True).stdout
        states = [line.split() for line in table.splitlines()]
        if all(state[0] in "TZ" for pgid, state in states if int(pgid) in pgids):
            return True
        if time.monotonic() >= deadline:
            return False
        time.sleep(0.01)


def stop_groups(procs, grace):
    """SIGTERM each process's group and the groups its descendants started,
    then SIGKILL the groups still running once `grace` seconds have passed.
    A leader may exit before the rest of its group, so wait for the groups,
    not the leaders. The leaders must not have been reaped, or their pids
    could name an unrelated group.

    Every group found is stopped, and once its members are, the groups they
    started are found and stopped in turn, until none appears, so no
    process can start another group unseen. This happens before SIGTERM
    and before SIGKILL. In between, the groups that any tracked group
    starts are found on every poll, the first right after the groups are
    continued. A process that starts a group and is reaped between two
    polls leaves no link to find it by. A descendant group is signalled
    only while it has members."""
    def kill(pgid, sig):
        try:
            os.killpg(pgid, sig)
        # macOS refuses to signal a group holding only a zombie leader.
        except (ProcessLookupError, PermissionError):
            pass
    leaders = {proc.pid for proc in procs}
    # Every descendant group found, kept so a group of zombies is not found
    # again and again.
    others = set()

    def live():
        # One snapshot for every group, as there can be many.
        table = subprocess.run(["ps", "-A", "-o", "pid=,pgid="], capture_output=True, text=True).stdout
        members = {}
        for line in table.splitlines():
            pid, pgid = map(int, line.split())
            members.setdefault(pgid, set()).add(pid)
        running = [pgid for pgid in sorted(others) if members.get(pgid)]
        # A leader stays a zombie in its group until reaped.
        return running + [proc.pid for proc in procs
                          if not leader_exited(proc) or members.get(proc.pid, set()) - {proc.pid}]

    def freeze():
        nonlocal others
        while True:
            groups = live()
            for pgid in groups:
                kill(pgid, signal.SIGSTOP)
            stopped(set(groups))
            found = descendant_groups(leaders | others) - others
            if not found:
                return live()
            others |= found

    frozen = freeze()
    for pgid in frozen:
        kill(pgid, signal.SIGTERM)
    # A stopped process acts on SIGTERM once continued.
    for pgid in frozen:
        kill(pgid, signal.SIGCONT)
    deadline = time.monotonic() + grace
    while True:
        found = descendant_groups(leaders | others) - others
        for pgid in sorted(found):
            kill(pgid, signal.SIGTERM)
        others |= found
        if not live() or time.monotonic() >= deadline:
            break
        time.sleep(0.05)
    for pgid in freeze():
        kill(pgid, signal.SIGKILL)


@contextlib.contextmanager
def interruptible(jobs):
    """A thread pool whose commands stop when the driver is interrupted or
    told to stop: queued work is cancelled, no command starts, and every
    running group gets SIGTERM and then SIGKILL. Results are published
    only by the main thread, so an interrupted run publishes nothing more."""
    with concurrent.futures.ThreadPoolExecutor(jobs) as pool:
        try:
            yield pool
        except BaseException:
            STOPPING.set()
            pool.shutdown(wait=False, cancel_futures=True)
            # Holding the lock keeps workers from reaping these leaders.
            with RUNNING_LOCK:
                stop_groups(list(RUNNING), 10)
            raise


def interrupt(signum, frame):
    raise KeyboardInterrupt


def darwin_eval_profile(out):
    """Seatbelt for the native evaluator on macOS: our own code, reading
    verified inputs. No network, and writes only to its output directory."""
    return (
        "(version 1)\n(allow default)\n(deny network*)\n(deny file-write*)\n"
        f"(allow file-write* (subpath {sbpl_string(out)}))\n"
        '(allow file-write-data (literal "/dev/null"))\n'
    )


# DNS and CA certificates for `--fetch`, which shares the host network.
CERTS = "/etc/ssl/certs/ca-certificates.crt"
ONLINE_MOUNTS = ["--ro-bind", "/etc/resolv.conf", "/etc/resolv.conf",
                 "--ro-bind", "/etc/ssl", "/etc/ssl"]


class Nix:
    """Official Nix in a network-less sandbox with a private chroot store.
    With `online`, the sandbox shares the network so Nix can fill its own
    fetcher cache for sources that evaluation fetches."""

    def _unpack(self, data):
        self.data = data
        self.store = data / "nix" / "store"
        if not (self.store / NIX[len("/nix/store/"):]).exists():
            archive = data / "nix-2.36.0-x86_64-linux.tar.xz"
            digest = hashlib.sha256(archive.read_bytes()).hexdigest()
            if digest != NIX_ARCHIVE_SHA256:
                sys.exit(f"unexpected Nix archive digest {digest}")
            (data / "nix").mkdir(exist_ok=True)
            subprocess.run(
                ["tar", "-xJf", archive, "-C", data / "nix", "--strip-components=1",
                 "nix-2.36.0-x86_64-linux/store"],
                check=True,
            )

    def __init__(self, data, system, online=False):
        self.system = system
        self.online = online
        self._unpack(data)

    def command(self, work, project, args, extra_mounts=(), program=NIX):
        mounts = []
        for source, target in extra_mounts:
            mounts += ["--ro-bind", str(source), target]
        options = NIX_OPTIONS + ["--option", SYSTEM_OPTION, self.system] if program == NIX else []
        network = []
        if self.online and program == NIX:
            # Only to fill Nix's own fetcher cache in the work directory.
            # Its shallow Git fetches run the host's `git`.
            options = [o for o in options if o != "--offline"]
            network = ONLINE_MOUNTS + [
                "--ro-bind", "/usr", "/usr", "--symlink", "usr/lib", "/lib",
                "--symlink", "usr/lib64", "/lib64", "--symlink", "usr/bin", "/bin",
                "--setenv", "PATH", "/usr/bin", "--setenv", "NIX_SSL_CERT_FILE", CERTS,
            ]
        return [
            "/usr/bin/bwrap", "--unshare-all", *(["--share-net"] if network else []),
            "--die-with-parent", "--new-session",
            "--clearenv", "--ro-bind", str(self.store), "/nix/store",
            "--ro-bind", str(project), "/project", *mounts, *network,
            "--bind", str(work), "/work", "--chdir", "/work", "--proc", "/proc",
            "--dev", "/dev", "--setenv", "HOME", "/work/home", "--setenv", "TMPDIR", "/work/tmp",
            "--setenv", "NIX_REMOTE", "/work/root", "--setenv", "NIX_CONFIG", "",
        ], [program, *options, *args]

    def run(self, work, project, args, out, err, extra_mounts=(), program=NIX, stdin=None):
        with open(out, "wb") as stdout, open(err, "wb") as stderr:
            sandbox, inner = self.command(work, project, args, extra_mounts, program)
            if stdin is None:
                return measured(sandbox, inner, stdout, stderr)
            with open(stdin, "rb") as source:
                return measured(sandbox, inner, stdout, stderr, stdin=source)


def lock_nar_hashes(project):
    lock = json.loads((project / "flake.lock").read_text())
    return sorted({
        node["locked"]["narHash"]
        for name, node in lock["nodes"].items()
        if name != lock["root"] and "locked" in node and "narHash" in node["locked"]
    })


def seed(nix, data, pid, work):
    """Restore each verified input NAR and add it to the private store under
    the name every fetcher here uses, `source`."""
    project = data / "git" / pid
    log = work / "seed.log"
    for sri in lock_nar_hashes(project):
        key = hashlib.sha256(sri.encode()).hexdigest()
        marker = work / "seeded" / key
        if marker.exists():
            continue
        nar = data / "nars" / f"{key}.nar"
        if not nar.exists():
            return f"input {sri} is not in the verified cache"
        dest = work / "tmp" / key
        # An interrupted earlier restore can leave its destination behind.
        if dest.exists() or dest.is_symlink():
            subprocess.run(["chmod", "-R", "u+w", dest], check=False)
            shutil.rmtree(dest, ignore_errors=True)
            dest.unlink(missing_ok=True)
        rc, *_ = nix.run(work, project, ["--restore", f"/work/tmp/{key}"], log, work / "seed.err",
                         program=NIX.replace("/bin/nix", "/bin/nix-store"), stdin=nar)
        if rc:
            return f"unpacking {sri} failed: {(work / 'seed.err').read_text()[-500:]}"
        rc, *_ = nix.run(work, project, ["store", "add", "--name", "source", "--hash-algo", "sha256",
                                         f"/work/tmp/{key}"], work / "seed.out", work / "seed.err")
        subprocess.run(["chmod", "-R", "u+w", dest], check=False)
        shutil.rmtree(dest, ignore_errors=True)
        if rc:
            return f"adding {sri} failed: {(work / 'seed.err').read_text()[-500:]}"
        marker.write_text(sri)
    return None


def nix_attribute(names, kind, system):
    """The attribute the Nix CLI would select, or ("unknown", "") when a
    category it would consult first could not be enumerated."""
    for category, name in CHAINS[kind]:
        legacy = category in ("defaultPackage", "defaultApp", "devShell")
        known = names["legacy" if legacy else category]
        if known is None:
            return "unknown", ""
        if legacy and category in known:
            return f"{category}.{system}", ""
        if not legacy and name in known:
            return f"{category}.{system}.{name}", ""
    explicit = names[CATEGORY[kind]]
    if explicit:
        return f"{CATEGORY[kind]}.{system}.{explicit[0]}", explicit[0]
    return None, ""


def graph(document):
    """Normalize a `nix derivation show --recursive` document and find its root.

    A derivation that names another one only as a source, as
    `unsafeDiscardOutputDependency` makes it, still references it."""
    derivations = document.get("derivations", document)
    referenced = set()
    for drv in derivations.values():
        inputs = drv.get("inputs", {}).get("drvs", drv.get("inputDrvs", {}))
        referenced.update(inputs)
        sources = drv.get("inputs", {}).get("srcs", drv.get("inputSrcs", []))
        referenced.update(strip(s) for s in sources if s.endswith(".drv"))
    roots = sorted(set(derivations) - referenced)
    return derivations, roots


def strip(path):
    return path.removeprefix("/nix/store/")


def compare(native_doc, nix_doc, nix_root):
    native, _ = graph(native_doc)
    nix, _ = graph(nix_doc)
    only_native = sorted(set(native) - set(nix))
    only_nix = sorted(set(nix) - set(native))
    differing = sorted(k for k in set(native) & set(nix) if native[k] != nix[k])
    return {
        "native_count": len(native),
        "nix_count": len(nix),
        "only_native": only_native[:20],
        "only_nix": only_nix[:20],
        "only_native_count": len(only_native),
        "only_nix_count": len(only_nix),
        "differing": differing[:20],
        "differing_count": len(differing),
        "root_in_native": nix_root in native,
    }


def native_command(data, binary, pid, kind, name, out, system, online=False):
    """With `online`, the tool may download sources that evaluation locks
    itself into the NAR cache. Otherwise it has no network and reads the
    cache only."""
    project = data / "git" / pid
    rev, last_modified = (data / "git" / f"{pid}.meta").read_text().split()
    if DARWIN:
        return ["/usr/bin/sandbox-exec", "-p", darwin_eval_profile(out.parent)], [
            str(binary), "eval", str(data / "nars"), system, kind, name, str(out),
            str(project), str(data / "git" / f"{pid}.tracked"), rev, last_modified,
        ]
    network = ["--share-net", *ONLINE_MOUNTS, "--setenv", "REAL_FLAKES_FETCH", "1"] if online else []
    return [
        "/usr/bin/bwrap", "--unshare-all", "--die-with-parent", "--new-session", "--clearenv", *network,
        "--ro-bind", "/usr", "/usr", "--symlink", "usr/lib", "/lib", "--symlink", "usr/lib64",
        "/lib64", "--symlink", "usr/bin", "/bin", "--proc", "/proc", "--dev", "/dev",
        "--tmpfs", "/tmp", "--ro-bind", str(binary), "/real-flakes",
        "--ro-bind", str(project), "/project",
        "--bind" if online else "--ro-bind", str(data / "nars"), "/nars",
        "--ro-bind", str(data / "git" / f"{pid}.tracked"), "/tracked",
        "--bind", str(out.parent), "/out", "--setenv", "HOME", "/tmp",
    ], ["/real-flakes", "eval", "/nars", system, kind, name, f"/out/{out.name}",
        "/project", "/tracked", rev, last_modified,
    ]


def native_eval(data, binary, pid, kind, name, out, system, nix_root_hash, online=False):
    """Evaluate natively, with the same selection rule as the CLI."""
    native_out = out / f"{kind}.native.json"
    sandbox, inner = native_command(data, binary, pid, kind, name, native_out, system, online)
    with open(out / f"{kind}.native.out", "wb") as so, open(out / f"{kind}.native.err", "wb") as se:
        if DARWIN:
            with tempfile.TemporaryDirectory() as report:
                time_file = Path(report, "time")
                rc = run_limited([*time_command(time_file), *sandbox, *inner], TIMEOUT, 5, stdout=so,
                                 stderr=se, stdin=subprocess.DEVNULL, env={"PATH": "/usr/bin:/bin"})
                secs, rss = read_time(time_file)
        else:
            rc, secs, rss = measured(sandbox, inner, so, se, mounts=[])
    try:
        native = json.loads((out / f"{kind}.native.out").read_text().splitlines()[-1])
    except (IndexError, json.JSONDecodeError):
        native = {"status": "error", "stage": "crash",
                  "error": f"exit {rc}: {(out / f'{kind}.native.err').read_text()[-1500:]}"}
    native.update({"exit": rc, "seconds": secs, "rss_mib": rss})
    if nix_root_hash and native.get("root_nar_hash") and native["root_nar_hash"] != nix_root_hash:
        native["root_hash_mismatch"] = nix_root_hash
    return native


def recorded_root_hash(out):
    try:
        return json.loads((out / "metadata.json").read_text())["locked"]["narHash"]
    except (OSError, ValueError, KeyError):
        return None


def recorded_project(data, results, binary, rows, system):
    """Evaluate natively again and compare with official rows recorded by an
    earlier run, on Linux, for the same system. Nix is not run."""
    out = results / rows[0]["id"]
    nix_root_hash = recorded_root_hash(out)
    updated = []
    for recorded in rows:
        row = dict(recorded)
        row.pop("diff", None)
        row.pop("program_mismatch", None)
        row["native"] = native_eval(data, binary, row["id"], row["kind"], row["name"], out, system, nix_root_hash)
        row["native_host"] = platform.system().lower() + "-" + platform.machine()
        if row["nix"].get("status") == "skipped":
            row["verdict"] = "setup-error"
        else:
            row["verdict"] = verdict(row, out, row["kind"])
        updated.append(row)
    return updated


def run_project(data, results, binary, nix, pid, slug, kinds, system):
    work = data / "work" / pid
    out = results / pid
    out.mkdir(parents=True, exist_ok=True)
    for sub in ("home", "tmp", "seeded"):
        (work / sub).mkdir(parents=True, exist_ok=True)
    rows = []
    error = seed(nix, data, pid, work)
    if error:
        return [{"project": slug, "id": pid, "kind": k, "name": "", "nix_attribute": None,
                 "native": {"status": "error", "error": f"setup: {error}"}, "nix": {"status": "skipped"},
                 "verdict": "setup-error"} for k in kinds]
    project = data / "git" / pid
    rc, *_ = nix.run(work, project, ["flake", "metadata", "--json", FLAKE], out / "metadata.json", out / "metadata.err")
    try:
        nix_root_hash = json.loads((out / "metadata.json").read_text())["locked"]["narHash"]
    except (ValueError, KeyError):
        nix_root_hash = None
    names, enumerate_errors = {}, {}
    for category, expr in enumerate_expressions(system).items():
        rc, *_ = nix.run(work, project, ["eval", "--impure", "--json", "--expr", expr],
                         out / f"names.{category}.json", out / f"names.{category}.err")
        if rc:
            names[category] = None
            enumerate_errors[category] = (out / f"names.{category}.err").read_text()[-2000:]
        else:
            names[category] = json.loads((out / f"names.{category}.json").read_text())
    enumerate_error = enumerate_errors or None
    for kind in kinds:
        row = {"project": slug, "id": pid, "kind": kind, "names": names.get(CATEGORY[kind]),
               "enumerate_error": enumerate_error}
        attribute, name = nix_attribute(names, kind, system)
        row["nix_attribute"] = attribute
        row["name"] = name
        row["native"] = native_eval(data, binary, pid, kind, name, out, system, nix_root_hash, nix.online)
        # Official.
        nix_row = {}
        if attribute is None:
            nix_row = {"status": "absent"}
        elif attribute == "unknown":
            nix_row = {"status": "error", "error": "enumerating outputs: " + " | ".join(
                f"{k}: {v[-600:]}" for k, v in enumerate_errors.items())}
        else:
            target = attribute
            # A timeout or a failed sandbox start can leave no time report.
            timed, seconds, peak = True, 0.0, 0
            if attribute.startswith(("apps.", "defaultApp.")):
                rc, secs, rss = nix.run(work, project, ["eval", "--json", f"{FLAKE}#{attribute}",
                                                        "--apply", APP_PROGRAM],
                                        out / f"{kind}.nix.app.json", out / f"{kind}.nix.err")
                timed, seconds, peak = timed and secs is not None, seconds + (secs or 0), max(peak, rss or 0)
                if rc:
                    nix_row = {"status": "error", "error": (out / f"{kind}.nix.err").read_text()[-3000:]}
                else:
                    app = json.loads((out / f"{kind}.nix.app.json").read_text())
                    nix_row["program"] = app["program"]
                    drvs = [d for d in app["drvs"] if d.endswith(".drv")]
                    if len(drvs) != 1:
                        nix_row = {"status": "error", "error": f"app context {app['drvs']}"}
                    else:
                        target = drvs[0] + "^*"
            if not nix_row.get("status"):
                installable = target if target.startswith("/nix/store/") else f"{FLAKE}#{target}"
                rc, secs, rss = nix.run(work, project, ["derivation", "show", "--recursive", installable],
                                        out / f"{kind}.nix.json", out / f"{kind}.nix.err")
                timed, seconds, peak = timed and secs is not None, seconds + (secs or 0), max(peak, rss or 0)
                if rc:
                    nix_row.update(status="error", error=(out / f"{kind}.nix.err").read_text()[-3000:])
                else:
                    document = json.loads((out / f"{kind}.nix.json").read_text())
                    derivations, roots = graph(document)
                    nix_row.update(status="ok", derivations=len(derivations), roots=roots)
                    if len(roots) == 1:
                        nix_row["drv_path"] = "/nix/store/" + roots[0]
                        nix_row["outputs"] = {
                            k: v.get("path") for k, v in derivations[roots[0]].get("outputs", {}).items()
                        }
            nix_row.update(seconds=round(seconds, 3) if timed else None, rss_mib=peak if timed else None)
            # The program `nix run` would choose; not part of the timing.
            if kind == "package" and nix_row.get("status") == "ok":
                rc, *_ = nix.run(work, project, ["eval", "--json", f"{FLAKE}#{attribute}", "--apply", MAIN_PROGRAM],
                                 out / f"{kind}.nix.main.json", out / f"{kind}.nix.main.err")
                if not rc:
                    row["mainProgram"] = json.loads((out / f"{kind}.nix.main.json").read_text())
        row["nix"] = nix_row
        row["verdict"] = verdict(row, out, kind)
        rows.append(row)
    return rows


def verdict(row, out, kind):
    native, nix = row["native"], row["nix"]
    if nix.get("status") == "absent":
        return "both-absent" if native.get("status") != "ok" else "native-only"
    if native.get("status") != "ok" and nix.get("status") != "ok":
        return "both-error"
    if native.get("status") != "ok":
        return "native-error"
    if nix.get("status") != "ok":
        return "nix-error"
    native_doc = json.loads((out / f"{kind}.native.json").read_text())
    nix_doc = json.loads((out / f"{kind}.nix.json").read_text())
    root = strip(nix.get("drv_path", ""))
    diff = compare(native_doc, nix_doc, root)
    row["diff"] = diff
    same_root = strip(native["drv_path"]) == root
    if nix.get("program") is not None and native.get("program") != nix["program"]:
        row["program_mismatch"] = True
        return "mismatch"
    if same_root and not (diff["only_native_count"] or diff["only_nix_count"] or diff["differing_count"]):
        return "match"
    return "mismatch"


REALIZE_TIMEOUT = 3600
SHORT_ROOT = Path(os.environ.get("REAL_FLAKES_WORK", Path.home() / ".cache" / "rf"))


# Work and lock directory suffix per tool subcommand.
SUFFIX = {"realize": "", "develop": "d", "develop-local": "l"}


def realize_project(data, results, binary, row, system, command="realize"):
    """Realize the package selection through ClosurePlan, or with `develop`
    stage the dev shell and run a command in it, or with `develop-local`
    build what the cache lacks first. `online` fills the mirror
    of cache.nixos.org and upstream fixed-output sources and may run local
    builds. The cold and warm runs then use only the mirror: any key it
    lacks fails closed without a network request."""
    pid = row["id"]
    project = data / "git" / pid
    rev, last_modified = (data / "git" / f"{pid}.meta").read_text().split()
    out = results / pid
    # A realize-only run can start from a fresh results directory.
    out.mkdir(parents=True, exist_ok=True)
    result = {"id": pid, "project": row["project"], "kind": row["kind"], "name": row["name"]}
    # The build library needs exclusive use of its directories, which
    # another invocation for the same project would remove.
    SHORT_ROOT.mkdir(mode=0o700, parents=True, exist_ok=True)
    os.chmod(SHORT_ROOT, 0o700)
    with open(SHORT_ROOT / f"{pid}{SUFFIX[command]}.lock", "w") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return dict(result, busy=True, online={"status": "error", "error": "another invocation is realizing it"})
        # Publication happens after the lock is released, so a later owner
        # may publish first. Its newer result must win.
        result["started"] = time.time()
        return realize_locked(data, binary, row, project, rev, last_modified, out, result, system, command)


def disk_mib(work):
    """Disk use of each top-level directory the tool left in `work`."""
    usage = {}
    for child in sorted(work.iterdir()):
        if child.is_dir() and not child.is_symlink():
            du = subprocess.run(["du", "-sk", str(child)], capture_output=True, text=True)
            if du.returncode == 0:
                usage[child.name] = round(int(du.stdout.split()[0]) / 1024)
    return usage


def realize_locked(data, binary, row, project, rev, last_modified, out, result, system, command):
    pid = row["id"]
    tag = command
    for mode in ("online", "offline"):
        # Relocation needs a private prefix shorter than every store path
        # in the closure, so realize under a short root.
        work = SHORT_ROOT / f"{pid}{SUFFIX[command]}{mode[:2]}"
        if work.exists():
            subprocess.run(["chmod", "-R", "u+w", work], check=False)
            shutil.rmtree(work)
        work.mkdir(mode=0o700)
        selection = [row["name"]] if command == "develop" else [row["kind"], row["name"]]
        cmd = [str(binary), command, str(data / "nars"), str(data / "mirror"), mode, str(work), system,
               *selection, str(project), str(data / "git" / f"{pid}.tracked"), rev, last_modified]
        start = time.monotonic()
        with tempfile.TemporaryDirectory() as report, \
                open(out / f"{tag}.{mode}.out", "wb") as so, open(out / f"{tag}.{mode}.err", "wb") as se:
            time_file = Path(report, "time")
            try:
                # Rust's temporary directory falls back to /tmp, which is
                # short enough for relocated prefixes on macOS too.
                rc = run_limited([*time_command(time_file), *cmd], REALIZE_TIMEOUT, 10, stdout=so, stderr=se,
                                 env={"PATH": "/usr/bin:/bin", "HOME": str(work)})
            except OSError as error:
                rc = str(error)
            _, peak = read_time(time_file)
        try:
            value = json.loads((out / f"{tag}.{mode}.out").read_text().splitlines()[-1])
        except (IndexError, ValueError):
            value = {"status": "error", "error": f"exit {rc}: {(out / f'{tag}.{mode}.err').read_text()[-1500:]}"}
        value["wall_seconds"] = round(time.monotonic() - start, 2)
        # Peak RSS of the tool or of any builder it waited for.
        value["peak_rss_mib"] = peak
        value["disk_mib"] = disk_mib(work)
        # Build only what the comparison qualified.
        matched = row["native"].get("drv_path")
        if value.get("status") == "ok" and value.get("drv_path") != matched:
            value.update(status="error", error=f"realized {value.get('drv_path')}, but {matched} matched")
        result[mode] = value
        if value.get("status") != "ok":
            break
    offline = result.get("offline", {})
    if offline.get("status") == "ok" and command == "realize":
        result["smoke"] = smoke(offline, row)
    return result


def darwin_smoke_profile(prefix, home, program):
    """Seatbelt for the smoke test: the base rules of the library's build
    profile (dyld, its shared cache, a few devices), the relocated prefix
    read-only and an empty home. No network, Mach services, IPC or other
    host files."""
    rules = [
        "(version 1)", "(deny default)", "(allow process-fork)",
        "(allow signal (target same-sandbox))", "(allow process-info* (target self))",
        "(allow sysctl-read)", '(deny sysctl-read (sysctl-name-prefix "kern.proc"))',
        '(allow file-read* (literal "/") (literal "/usr/lib/dyld") (subpath "/System/Library/dyld")'
        ' (subpath "/System/Volumes/Preboot/Cryptexes/OS/System/Library/dyld")'
        ' (literal "/dev/random") (literal "/dev/urandom"))',
        '(allow file-read* file-write-data (literal "/dev/null") (literal "/dev/zero") (subpath "/dev/fd"))',
        f"(allow process-exec file-read* (subpath {sbpl_string(prefix)}))",
        f"(allow file-read* file-write* (subpath {sbpl_string(home)}))",
    ]
    # getcwd and path resolution stat every ancestor. Metadata never
    # includes a directory's entries.
    ancestors = {a for path in (prefix, home, Path(program)) for a in Path(path).parents if a != Path("/")}
    rules += [f"(allow file-read-metadata (literal {sbpl_string(a)}))" for a in sorted(ancestors)]
    return "\n".join(rules) + "\n"


def smoke(offline, row):
    """Run the main program with --version: no network, empty home, read-only
    prefix, no credentials, 30 seconds."""
    runs = offline.get("runs", [])
    package = Path(runs[-1]["package_path"]) if runs else None
    program = offline.get("program") or row["nix"].get("program")
    if program and package:
        # The logical program path lives in the relocated package output.
        store_path = runs[-1]["package_store_path"]
        program = str(package) + program[len(store_path):] if program.startswith(store_path) else None
    if not program and package and (package / "bin").is_dir():
        programs = sorted(p for p in (package / "bin").iterdir() if os.access(p, os.X_OK))
        name = row.get("mainProgram")
        chosen = [p for p in programs if p.name == name] or (programs if len(programs) == 1 else [])
        program = str(chosen[0]) if chosen else None
    if not program:
        return {"status": "no-program"}
    prefix = package.parent
    if DARWIN:
        with tempfile.TemporaryDirectory(dir="/tmp") as home, tempfile.TemporaryFile() as output:
            home = Path(home).resolve()
            profile = darwin_smoke_profile(prefix.resolve(), home, program)
            # An absolute launcher: the environment's PATH is the package's.
            cmd = ["/usr/bin/sandbox-exec", "-p", profile, "--", program, "--version"]
            try:
                rc = run_limited(cmd, 30, 5, stdout=output, stderr=output, cwd=home, stdin=subprocess.DEVNULL,
                                 env={"HOME": str(home), "PATH": str(package / "bin"), "TMPDIR": str(home)})
            except OSError as error:
                return {"status": "error", "program": program, "output": f"launch: {error}"}
            output.seek(0)
            text = output.read().decode(errors="replace").strip()
        return {"status": "ok" if rc == 0 else "error", "exit": rc, "program": program, "output": text[:300]}
    cmd = ["/usr/bin/bwrap", "--unshare-all", "--die-with-parent", "--new-session", "--clearenv",
           "--ro-bind", str(prefix), str(prefix), "--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp",
           "--setenv", "HOME", "/tmp", "--setenv", "PATH", str(package / "bin"), "--", program, "--version"]
    with tempfile.TemporaryFile() as output:
        rc = run_limited(cmd, 30, 5, stdout=output, stderr=output, stdin=subprocess.DEVNULL)
        output.seek(0)
        text = output.read().decode(errors="replace").strip()
    return {"status": "ok" if rc == 0 else "error", "exit": rc, "program": program, "output": text[:300]}


def publish(path, result):
    """Add one project's result to `path`, which other invocations update too:
    merge under a lock and replace the file whole."""
    with open(path.with_name(path.name + ".lock"), "w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        published = json.loads(path.read_text()) if path.exists() else {}
        # A later invocation that owned the project after this one has
        # already published its newer result.
        if published.get(result["id"], {}).get("started", 0) > result.get("started", 0):
            return
        published[result["id"]] = result
        staged = path.with_name(f".{path.name}.{os.getpid()}")
        staged.write_text(json.dumps(published, indent=1))
        os.replace(staged, path)


def chosen_rows(compared, ids, kinds):
    """The first matching row per project, trying `kinds` in order."""
    chosen = {}
    for kind in kinds:
        for row in compared:
            if row["id"] in ids and row["id"] not in chosen and row["kind"] == kind \
                    and row.get("verdict") == "match":
                chosen[row["id"]] = row
    return chosen


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("data", type=Path)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--only", nargs="*")
    parser.add_argument("--jobs", type=int, default=4)
    parser.add_argument("--kinds", nargs="*", default=["package", "app", "shell"])
    parser.add_argument("--system", default="x86_64-linux",
                        help="the flake output system to select and evaluate")
    parser.add_argument("--results", default="results",
                        help="results directory name inside the data directory")
    parser.add_argument("--recorded-nix", action="store_true",
                        help="evaluate natively only, against the official rows already in the results")
    parser.add_argument("--realize", action="store_true",
                        help="realize one matching package per project instead of comparing")
    parser.add_argument("--develop", action="store_true",
                        help="stage each matching dev shell from the cache and run a command in it")
    parser.add_argument("--develop-local", action="store_true",
                        help="as --develop, but fetch or build what the cache lacks first (Linux only)")
    parser.add_argument("--fetch", action="store_true",
                        help="compare with the network, so both sides can fetch and cache "
                             "sources that evaluation locks itself")
    args = parser.parse_args()
    # Every command's cleanup looks up its process groups.
    if not shutil.which("ps"):
        sys.exit("ps is required to stop each command's process groups")
    # A closed terminal or a plain kill stops the commands as Ctrl-C does.
    for sig in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(sig, interrupt)
    if DARWIN and args.fetch:
        parser.error("--fetch compares with official Nix, which runs on Linux only")
    if DARWIN and args.develop_local:
        parser.error("--develop-local needs Linux local builds")
    data = args.data.resolve()
    results = data / args.results
    binary = data / "bin" / "real-flakes"
    binary.parent.mkdir(exist_ok=True)
    # Replace by rename: another run may be executing the old copy, and
    # macOS kills a process whose signed executable changes under it.
    staged = binary.with_name(f".real-flakes.{os.getpid()}")
    shutil.copy2(args.binary, staged)
    os.replace(staged, binary)
    cohort = [line.split("\t") for line in (data / "cohort.tsv").read_text().splitlines() if line]
    if args.only:
        cohort = [row for row in cohort if row[0] in args.only]
    ids = {c[0] for c in cohort}
    command = "develop-local" if args.develop_local else "develop" if args.develop else \
        "realize" if args.realize else None
    if command:
        compared = json.loads((results / "results.json").read_text())
        # A matching package, else a matching app, realized as compared:
        # an app keeps its own selection and program.
        shells = command != "realize"
        chosen = chosen_rows(compared, ids, ["shell"] if shells else ["package", "app"])
        realized_file = results / f"{command}.json"
        with interruptible(args.jobs) as pool:
            for result in pool.map(lambda r: realize_project(data, results, binary, r, args.system, command),
                                   chosen.values()):
                last = result.get("offline") or result.get("online", {})
                runs = last.get("runs", [])
                print(result["id"], result["project"], result.get("online", {}).get("status"),
                      result.get("offline", {}).get("status"), [r.get("seconds") for r in runs],
                      result.get("smoke", {}).get("status"), last.get("plan", {}).get("builds"),
                      last.get("seconds"), last.get("warm", {}).get("seconds"),
                      file=sys.stderr, flush=True)
                # Another invocation owns that project and publishes it.
                if not result.get("busy"):
                    publish(realized_file, result)
        return
    results_file = results / "results.json"
    previous = {}
    if results_file.exists():
        for row in json.loads(results_file.read_text()):
            previous[(row["id"], row["kind"])] = row
    with interruptible(args.jobs) as pool:
        if args.recorded_nix:
            if not previous:
                sys.exit(f"{results_file} has no recorded official rows")
            by_project = {}
            for (pid, kind), row in sorted(previous.items()):
                if pid in ids and kind in args.kinds:
                    by_project.setdefault(pid, []).append(row)
            futures = [pool.submit(recorded_project, data, results, binary, rows, args.system)
                       for rows in by_project.values()]
        else:
            nix = Nix(data, args.system, online=args.fetch)
            futures = [pool.submit(run_project, data, results, binary, nix, row[0], row[1], args.kinds,
                                   args.system) for row in cohort]
        for future in concurrent.futures.as_completed(futures):
            for row in future.result():
                previous[(row["id"], row["kind"])] = row
                n, x = row.get("native", {}), row.get("nix", {})
                print(f"{row['id']} {row['project']:36} {row['kind']:7} {row['verdict']}"
                      f" native={n.get('seconds')}s/{n.get('rss_mib')}MiB nix={x.get('seconds')}s/{x.get('rss_mib')}MiB",
                      file=sys.stderr, flush=True)
    rows = sorted(previous.values(), key=lambda r: (r["id"], ["package", "app", "shell"].index(r["kind"])))
    results_file.parent.mkdir(exist_ok=True)
    results_file.write_text(json.dumps(rows, indent=1))


if __name__ == "__main__":
    main()
