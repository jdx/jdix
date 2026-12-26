#!/usr/bin/env python3
"""Compare native evaluation of real locked flakes with official Nix 2.36.

Local only. See README.md. Reads `cohort.tsv`, `git/<id>/` and `nars/`
from the data directory and writes `results/` there (or `--results`). Both
evaluators run in Bubblewrap with no network, an empty home and no
credentials. On macOS only the native side runs, under Seatbelt, against the
official rows a Linux run recorded (`--recorded-nix`). Comparing builds and
runs nothing from a project, except the derivations that `--ifd` builds for
import from derivation; `--realize`, `--develop` and `--develop-local` do,
sandboxed.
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
import stat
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
# The limit of a package's smoke run.
SMOKE_TIMEOUT = 30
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
# With `--ifd`, as Nix's defaults: realize what evaluation reads by
# substitution, then local builds. The substituter is a file:// copy of
# the signed cache.nixos.org objects in the mirror, so Nix needs no
# network. Nix cannot create its build sandbox inside Bubblewrap (no
# nested user namespaces), so its builds run in the outer one.
IFD_OPTIONS = {
    "substituters": "file:///ifd-cache",
    "max-jobs": "1",
    "allow-import-from-derivation": "true",
}
CATEGORY = {"package": "packages", "shell": "devShells", "app": "apps"}
FLAKE = "git+file:///project?shallow=1"


# Lines like those that Nix quotes in an evaluation error: numbered source
# lines, and a caret below one of them.
NUMBERED = re.compile(r"(?:^[ \t]*(?:\d+\|.*|\|[ \t]*\^[ \t]*)(?:\n|\Z))+", re.M)
CARET = re.compile(r"^[ \t]*\|", re.M)
# The line above them, with a line and a column.
POSITION = re.compile(r"[ \t]at .*:\d+:\d+:\n\Z")


def drop_excerpt(match):
    """Nothing for quoted source, but a command can print `1|text` too."""
    start = match.start()
    above = match.string[match.string.rfind("\n", 0, max(start - 1, 0)) + 1:start]
    return "" if CARET.search(match[0]) or POSITION.search(above) else match[0]


def error_tail(path, limit):
    """The last `limit` characters of an error log, without the source lines
    that Nix quotes. Some come from expressions built into Nix, whose source
    this project does not read. The position above each one stays."""
    try:
        return NUMBERED.sub(drop_excerpt, Path(path).read_text(errors="replace"))[-limit:]
    except OSError:
        return ""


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


def measured(sandbox, inner, stdout, stderr, timeout=TIMEOUT, stdin=subprocess.DEVNULL, mounts=TIME_MOUNTS,
             final=()):
    """Run inner inside sandbox and return (exit code, wall seconds, peak RSS in MiB).
    `sandbox` is a Bubblewrap command line ending before `--`; `final`
    follows every mount, such as a read-only remount of the root."""
    with tempfile.TemporaryDirectory() as report:
        # Only the file is writable inside: with `--ifd`, Nix's builds run
        # in this sandbox, and a tree they left here would have to be removed.
        time_file = Path(report, "time")
        time_file.touch()
        cmd = [*prlimit(), *sandbox, *mounts, "--bind", str(time_file), "/report/time", *final, "--",
               "/usr/bin/time", "-f", "%e %M", "-o", "/report/time", *inner]
        rc = run_limited(cmd, timeout, 5, stdout=stdout, stderr=stderr, stdin=stdin)
        return rc, *read_time(time_file)


def prlimit():
    return ["prlimit", f"--as={MEMORY}", "--core=0", "--"]


def time_command(report):
    """The host's time(1) writing wall seconds and peak RSS to `report`."""
    if DARWIN:
        return ["/usr/bin/time", "-l", "-o", str(report)]
    return ["/usr/bin/time", "-f", "%e %M", "-o", str(report)]


def read_time(report):
    """(wall seconds, peak RSS in MiB) from a time_command report, or Nones.
    GNU time reports KiB; macOS reports bytes. With `--ifd`, Nix's builds can
    write the report directory, so read only a regular file, without
    following a link or blocking, and only its first 4 KiB."""
    try:
        text = read_small(report)
        if DARWIN:
            seconds = float(re.search(r"([0-9.]+) real", text).group(1))
            rss = int(re.search(r"(\d+)\s+maximum resident set size", text).group(1))
            return seconds, round(rss / (1 << 20))
        fields = text.split()
        return float(fields[-2]), round(int(fields[-1]) / 1024)
    except (OSError, AttributeError, IndexError, ValueError, OverflowError, UnicodeDecodeError):
        return None, None


def read_small(path, limit=4096):
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    try:
        if not stat.S_ISREG(os.fstat(fd).st_mode):
            raise OSError(f"{path} is not a regular file")
        return os.read(fd, limit).decode()
    finally:
        os.close(fd)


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


def darwin_eval_profile(out, nars=None):
    """Seatbelt for the native evaluator on macOS: our own code, reading
    verified inputs. Writes only to its output directory. With `nars`, it
    may also download sources that evaluation locks itself into that NAR
    cache (`--fetch`); otherwise it has no network."""
    return (
        "(version 1)\n(allow default)\n"
        + ("" if nars else "(deny network*)\n")
        + "(deny file-write*)\n"
        f"(allow file-write* (subpath {sbpl_string(out)}))\n"
        + (f"(allow file-write* (subpath {sbpl_string(nars)}))\n" if nars else "")
        + '(allow file-write-data (literal "/dev/null"))\n'
    )


# DNS and CA certificates for `--fetch`, which shares the host network.
CERTS = "/etc/ssl/certs/ca-certificates.crt"
ONLINE_MOUNTS = ["--ro-bind", "/etc/resolv.conf", "/etc/resolv.conf",
                 "--ro-bind", "/etc/ssl", "/etc/ssl"]
# With REAL_FLAKES_KEEP_PROXY=1, the one part of the caller's environment that
# networked steps keep: the HTTP proxy, in a container whose only way out it is.
PROXY_VARIABLES = tuple(name for base in ("http_proxy", "https_proxy", "all_proxy", "no_proxy")
                        for name in (base, base.upper()))


def proxy_env():
    if os.environ.get("REAL_FLAKES_KEEP_PROXY") != "1":
        return {}
    return {name: os.environ[name] for name in PROXY_VARIABLES if name in os.environ}


def proxy_setenv():
    return [arg for name, value in proxy_env().items() for arg in ("--setenv", name, value)]


class Dirs:
    """One project's official-Nix state. Without `--ifd` it all lives in
    `work/<id>`, with the store a chroot at `/work/root`.

    With `--ifd`, Nix's builds run unsandboxed and can write every writable
    mount. So `ifd-state/<id>` itself is never mounted. `work`, `nix`,
    `trace` and `seed` are each a mount of their own, so a build cannot
    replace one with a symlink. `own` holds what the runner trusts: its
    markers, its logs and the native side's directories. It is never
    mounted. Each run starts the whole state afresh."""

    def __init__(self, data, pid, ifd):
        self.ifd = ifd
        if ifd:
            self.base = data / "ifd-state" / pid
            self.work, self.nix, self.trace, self.seed, self.own = (
                self.base / name for name in ("work", "nix", "trace", "seed", "own"))
            self.seed_guest = "/seed"
        else:
            self.work = self.own = data / "work" / pid
            self.seed, self.seed_guest = self.work / "tmp", "/work/tmp"
        self.seeded = self.own / "seeded"

    def make(self):
        for path in (self.work / "home", self.work / "tmp", self.seeded, self.seed,
                     *((self.nix / "store", self.trace) if self.ifd else ())):
            path.mkdir(parents=True, exist_ok=True)

    def reset(self):
        """Start the `--ifd` state afresh: nothing a build wrote survives."""
        clear(self.base)
        self.make()

    def check(self):
        """Fail closed if a writable mount's source is not a plain directory."""
        for path in (self.work, self.nix, self.trace, self.seed):
            if path.is_symlink() or not path.is_dir():
                raise RuntimeError(f"{path} is not a directory")


class Nix:
    """Official Nix in a network-less sandbox with a private chroot store.
    With `online`, the sandbox shares the network so Nix can fill its own
    fetcher cache for sources that evaluation fetches. With `ifd`, the
    same private store is mounted at /nix, where Nix can build without
    its own sandbox, and Nix's own closure is mounted into it."""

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
        # Registers Nix's own closure in a store that --ifd mounts at /nix.
        self.reginfo = data / "nix" / ".reginfo"
        if self.ifd and not self.reginfo.exists():
            subprocess.run(
                ["tar", "-xJf", data / "nix-2.36.0-x86_64-linux.tar.xz", "-C", data / "nix",
                 "--strip-components=1", "nix-2.36.0-x86_64-linux/.reginfo"],
                check=True,
            )

    def __init__(self, data, system, online=False, ifd=False):
        self.system = system
        self.online = online
        self.ifd = ifd
        self._unpack(data)

    def store_mounts(self, dirs):
        if not self.ifd:
            return ["--ro-bind", str(self.store), "/nix/store", "--setenv", "NIX_REMOTE", "/work/root"]
        dirs.check()
        # Nix skips a file:// substituter it cannot write a build trace to.
        # Its builds run unsandboxed, so only this project's trace is
        # writable: never the shared narinfos or NARs, which are hard links
        # into the mirror.
        mounts = ["--bind", str(dirs.nix), "/nix", "--setenv", "NIX_REMOTE", "local",
                  "--ro-bind", str(self.data / "ifd-cache"), "/ifd-cache",
                  "--bind", str(dirs.trace), f"/ifd-cache/{TRACE}",
                  "--bind", str(dirs.seed), dirs.seed_guest]
        for path in sorted(self.store.iterdir()):
            mounts += ["--ro-bind", str(path), f"/nix/store/{path.name}"]
        return mounts

    def command(self, dirs, project, args, extra_mounts=(), program=NIX):
        mounts = []
        for source, target in extra_mounts:
            mounts += ["--ro-bind", str(source), target]
        options = NIX_OPTIONS + ["--option", SYSTEM_OPTION, self.system] if program == NIX else []
        if self.ifd and program == NIX:
            options = ifd_options(options)
        network = []
        if self.online and program == NIX:
            # Only to fill Nix's own fetcher cache in the work directory.
            # Its shallow Git fetches run the host's `git`.
            options = [o for o in options if o != "--offline"]
            network = ONLINE_MOUNTS + [
                "--ro-bind", "/usr", "/usr", "--symlink", "usr/lib", "/lib",
                "--symlink", "usr/lib64", "/lib64", "--symlink", "usr/bin", "/bin",
                "--setenv", "PATH", "/usr/bin", "--setenv", "NIX_SSL_CERT_FILE", CERTS, *proxy_setenv(),
            ]
        return [
            "/usr/bin/bwrap", "--unshare-all", *(["--share-net"] if network else []),
            "--die-with-parent", "--new-session",
            "--clearenv", "--ro-bind", str(project), "/project", *mounts, *network,
            "--bind", str(dirs.work), "/work", *self.store_mounts(dirs), "--chdir", "/work", "--proc", "/proc",
            "--dev", "/dev", "--setenv", "HOME", "/work/home", "--setenv", "TMPDIR", "/work/tmp",
            "--setenv", "NIX_CONFIG", "",
        ], [program, *options, *args]

    def run(self, dirs, project, args, out, err, extra_mounts=(), program=NIX, stdin=None):
        with open(out, "wb") as stdout, open(err, "wb") as stderr:
            sandbox, inner = self.command(dirs, project, args, extra_mounts, program)
            if stdin is None:
                return measured(sandbox, inner, stdout, stderr)
            with open(stdin, "rb") as source:
                return measured(sandbox, inner, stdout, stderr, stdin=source)


def ifd_options(options):
    # Without network, Nix also disables substitution unless told otherwise.
    # Each kind's evaluation follows a mirror refresh, so a miss is not cached.
    out = ["--option", "sandbox", "false", "--option", "substitute", "true",
           "--option", "narinfo-cache-negative-ttl", "0"]
    rest = list(options)
    while rest:
        option = rest.pop(0)
        if option in ("--no-substitute", "--offline"):
            continue
        if option == "--option" and rest[0] in IFD_OPTIONS:
            out += [option, rest[0], IFD_OPTIONS[rest[0]]]
            del rest[:2]
            continue
        out.append(option)
    return out


def lock_nar_hashes(project):
    lock = json.loads((project / "flake.lock").read_text())
    return sorted({
        node["locked"]["narHash"]
        for name, node in lock["nodes"].items()
        if name != lock["root"] and "locked" in node and "narHash" in node["locked"]
    })


def missing_inputs(project, nars, unavailable):
    """A line for each locked input whose verified archive is not in `nars`.
    The tool's `fetch` succeeds without an input it cannot have, because
    evaluation may not need it, and gives its reason in `unavailable`."""
    try:
        lock = json.loads((project / "flake.lock").read_text())
    except FileNotFoundError:
        return []  # Seeding reports that.
    missing = []
    for label, node in sorted(lock["nodes"].items()):
        sri = node.get("locked", {}).get("narHash") if label != lock["root"] else None
        if sri and not (nars / f"{hashlib.sha256(sri.encode()).hexdigest()}.nar").exists():
            missing.append(f"{label}: {unavailable.get(label, 'never fetched')}")
    return missing


def unavailable_inputs(data, pid):
    """The reasons that prepare.sh recorded for a project's inputs, by label."""
    try:
        report = json.loads((data / "fetch" / f"{pid}.json").read_text().splitlines()[-1])
        return report.get("unavailable") or {}
    except (OSError, ValueError, IndexError):
        return {}


IFD_CACHE_LOCK = threading.Lock()
# The directory Nix 2.36 writes build traces to in a file:// binary cache.
TRACE = "build-trace-v2"


def publish_text(path, text):
    """Write a file other projects' Nix may be reading, atomically."""
    tmp = path.with_name(f".{path.name}.{os.getpid()}.{threading.get_ident()}")
    tmp.write_text(text)
    os.replace(tmp, path)


def ifd_cache(data):
    """A file:// binary cache of the signed cache.nixos.org objects in the
    mirror: every narinfo by its hash part, every NAR by its URL. Keys the
    mirror lacks or recorded as 404 are absent here too. Workers refresh it
    one at a time, across invocations too, and each file appears whole,
    after its NAR."""
    (data / "ifd-cache").mkdir(exist_ok=True)
    with IFD_CACHE_LOCK, open(data / "ifd-cache.lock", "w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        refresh_ifd_cache(data)


def refresh_ifd_cache(data):
    cache, mirror = data / "ifd-cache", data / "mirror" / "cache"
    (cache / "nar").mkdir(parents=True, exist_ok=True)
    # The mount point for each project's own trace.
    (cache / TRACE).mkdir(exist_ok=True)
    info = cache / "nix-cache-info"
    if not info.exists():
        publish_text(info, "StoreDir: /nix/store\nWantMassQuery: 0\nPriority: 30\n")
    if not mirror.is_dir():
        return
    for entry in mirror.iterdir():
        if entry.suffix or entry.stat().st_size > 65536:
            continue
        try:
            text = entry.read_text()
        except (OSError, UnicodeDecodeError):
            continue
        if not text.startswith("StorePath: /nix/store/"):
            continue
        fields = dict(line.split(": ", 1) for line in text.splitlines() if ": " in line)
        url = fields.get("URL", "")
        nar = mirror / hashlib.sha256(url.encode()).hexdigest()
        if not url.startswith("nar/") or "/" in url[4:] or not nar.exists():
            continue
        target = cache / url
        if not target.exists():
            try:
                os.link(nar, target)
            except FileExistsError:
                pass
        info = cache / (fields["StorePath"][len("/nix/store/"):][:32] + ".narinfo")
        if not info.exists():
            publish_text(info, text)


NIX_STORE = NIX.replace("/bin/nix", "/bin/nix-store")


def intact(nix, project, dirs):
    """Whether every seeded path still holds the NAR its marker names. The
    markers are out of the builds' reach. The store and its database are not,
    so check both the contents against the database and the database's
    narHash against the marker."""
    expected = {}
    for marker in dirs.seeded.iterdir():
        if marker.name == "reginfo":
            continue
        lines = marker.read_text().splitlines()
        if len(lines) != 2 or not lines[1].startswith("/nix/store/"):
            return False
        expected[lines[1]] = lines[0]
    if not expected:
        return True
    paths, own = sorted(expected), dirs.own
    if nix.run(dirs, project, ["--verify-path", *paths], own / "verify.log", own / "verify.err",
               program=NIX_STORE)[0]:
        return False
    if nix.run(dirs, project, ["path-info", "--json", "--json-format", "1", *paths],
               own / "verify.json", own / "verify.err")[0]:
        return False
    try:
        infos = json.loads((own / "verify.json").read_text())
        return all((infos.get(path) or {}).get("narHash") == sri for path, sri in expected.items())
    except (ValueError, AttributeError):
        return False


def seed(nix, data, pid, dirs, extra=(), missing_ok=False):
    """Seed the private store; see `seed_inputs`. Returns an error message,
    or None. With `missing_ok`, an input the verified cache lacks is left
    for a networked Nix to fetch itself."""
    try:
        return seed_inputs(nix, data, pid, dirs, extra, missing_ok)
    except OSError as error:
        # A reset or cleanup that cannot remove what a build left.
        return f"seeding failed: {error}"


def seed_inputs(nix, data, pid, dirs, extra, missing_ok=False):
    """Restore each verified input NAR and add it to the private store under
    the name every fetcher here uses, `source`. `extra` lists the trees the
    native side fetched during evaluation, for Nix without network.

    With `--ifd`, builds may have run since the last call: a seeded path
    that no longer verifies starts the state afresh."""
    project = data / "git" / pid
    seeded, own = dirs.seeded, dirs.own
    log, err, added = own / "seed.log", own / "seed.err", own / "seed.out"
    if nix.ifd and not intact(nix, project, dirs):
        dirs.reset()
    if nix.ifd and not (seeded / "reginfo").exists():
        rc, *_ = nix.run(dirs, project, ["--load-db"], log, err, program=NIX_STORE, stdin=nix.reginfo)
        if rc:
            return f"registering Nix failed: {err.read_text()[-500:]}"
        (seeded / "reginfo").write_text("")
    for sri in sorted(set(lock_nar_hashes(project)) | set(extra)):
        key = hashlib.sha256(sri.encode()).hexdigest()
        marker = seeded / key
        if marker.exists():
            continue
        nar = data / "nars" / f"{key}.nar"
        if not nar.exists():
            if missing_ok:
                continue
            return f"input {sri} is not in the verified cache"
        # An interrupted earlier restore can leave its destination behind.
        clear(dirs.seed / key)
        rc, *_ = nix.run(dirs, project, ["--restore", f"{dirs.seed_guest}/{key}"], log, err,
                         program=NIX_STORE, stdin=nar)
        if rc:
            return f"unpacking {sri} failed: {err.read_text()[-500:]}"
        rc, *_ = nix.run(dirs, project, ["store", "add", "--name", "source", "--hash-algo", "sha256",
                                         f"{dirs.seed_guest}/{key}"], added, err)
        clear(dirs.seed / key)
        if rc:
            return f"adding {sri} failed: {err.read_text()[-500:]}"
        publish_text(marker, f"{sri}\n{added.read_text().strip()}\n")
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


def native_ifd(data, binary, pid, kind, name, out, system, ifd, stdout, stderr):
    """The native side with import from derivation, outside Bubblewrap: its
    builds run in the library's own Bubblewrap sandbox, which cannot nest.
    It may download sources that evaluation locks itself, and fills the
    cache.nixos.org mirror. Returns (exit code, seconds, peak RSS in MiB)."""
    project = data / "git" / pid
    rev, last_modified = (data / "git" / f"{pid}.meta").read_text().split()
    (data / "mirror").mkdir(exist_ok=True)
    env = {"PATH": "/usr/bin:/bin", "HOME": str(ifd), "REAL_FLAKES_FETCH": "1",
           "REAL_FLAKES_MIRROR": str(data / "mirror"), "REAL_FLAKES_IFD": str(ifd), **proxy_env()}
    with tempfile.TemporaryDirectory() as report:
        time_file = Path(report, "time")
        cmd = [*prlimit(), *time_command(time_file), str(binary), "eval", str(data / "nars"), system, kind,
               name, str(out), str(project), str(data / "git" / f"{pid}.tracked"), rev, last_modified]
        rc = run_limited(cmd, TIMEOUT, 5, stdout=stdout, stderr=stderr, stdin=subprocess.DEVNULL, env=env)
        return rc, *read_time(time_file)


def native_command(data, binary, pid, kind, name, out, system, online=False):
    """With `online`, the tool may download sources that evaluation locks
    itself into the NAR cache. Otherwise it has no network and reads the
    cache only."""
    project = data / "git" / pid
    rev, last_modified = (data / "git" / f"{pid}.meta").read_text().split()
    if DARWIN:
        profile = darwin_eval_profile(out.parent, data / "nars" if online else None)
        return ["/usr/bin/sandbox-exec", "-p", profile], [
            str(binary), "eval", str(data / "nars"), system, kind, name, str(out),
            str(project), str(data / "git" / f"{pid}.tracked"), rev, last_modified,
        ]
    network = ["--share-net", *ONLINE_MOUNTS, "--setenv", "REAL_FLAKES_FETCH", "1", *proxy_setenv()] if online else []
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


def native_eval(data, binary, pid, kind, name, out, system, nix_root_hash, online=False, ifd=None):
    """Evaluate natively, with the same selection rule as the CLI. With `ifd`,
    a fresh directory for import from derivation."""
    native_out = out / f"{kind}.native.json"
    sandbox, inner = native_command(data, binary, pid, kind, name, native_out, system, online)
    darwin_env = {"PATH": "/usr/bin:/bin", **({"REAL_FLAKES_FETCH": "1"} if online else {})}
    with open(out / f"{kind}.native.out", "wb") as so, open(out / f"{kind}.native.err", "wb") as se:
        if ifd is not None:
            try:
                clear(ifd)
                ifd.mkdir(mode=0o700)
            except OSError as error:
                message = f"preparing {ifd}: {error}"
                return {"status": "error", "stage": "setup", "error": message, "setup_error": message,
                        "exit": None, "seconds": None, "rss_mib": None}
            rc, secs, rss = native_ifd(data, binary, pid, kind, name, native_out, system, ifd, so, se)
        elif DARWIN:
            with tempfile.TemporaryDirectory() as report:
                time_file = Path(report, "time")
                rc = run_limited([*time_command(time_file), *sandbox, *inner], TIMEOUT, 5, stdout=so,
                                 stderr=se, stdin=subprocess.DEVNULL, env=darwin_env)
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
        # Publish only over the row this rerun read, not a successor.
        row["recorded_from"] = recorded.get("started")
        row["started"] = time.time()
        row.pop("diff", None)
        row.pop("program_mismatch", None)
        if recorded.get("verdict") == "not-ready":
            # The native result replaces the recorded one, which has the reason
            # only if nothing was evaluated then either.
            native = recorded.get("native", {})
            reason = native.get("error") if native.get("status") == "skipped" else None
            row.setdefault("not_ready", reason or "not ready: no recorded reason")
        row["native"] = native_eval(data, binary, row["id"], row["kind"], row["name"], out, system, nix_root_hash)
        row["native_host"] = platform.system().lower() + "-" + platform.machine()
        if row["nix"].get("status") == "skipped":
            row["verdict"] = "not-ready" if recorded.get("verdict") == "not-ready" else "setup-error"
        else:
            row["verdict"] = verdict(row, out, row["kind"])
        updated.append(row)
    return updated


def setup_error(pid, slug, kinds, error):
    return [{"project": slug, "id": pid, "kind": k, "name": "", "nix_attribute": None,
             "native": {"status": "error", "error": f"setup: {error}"}, "nix": {"status": "skipped"},
             "verdict": "setup-error"} for k in kinds]


def not_ready(pid, slug, kinds, missing):
    """Rows for a project that prepare.sh left without some archives. Nix gets
    every locked input from there, so nothing was evaluated on either side."""
    error = "not ready: missing input " + "; ".join(missing)
    return [dict(row, native={"status": "skipped", "error": error}, verdict="not-ready", not_ready=error)
            for row in setup_error(pid, slug, kinds, error)]


def run_project(data, results, binary, nix, pid, slug, kinds, system):
    if not nix.ifd:
        return compare_project(data, results, binary, nix, pid, slug, kinds, system)
    # Each run resets the project's IFD state, which another invocation
    # may be using.
    (data / "ifd-state").mkdir(exist_ok=True)
    with open(data / "ifd-state" / f"{pid}.lock", "w") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            # The owner publishes this project's rows.
            return [dict(row, busy=True, ifd=True) for row in
                    setup_error(pid, slug, kinds, "another invocation is comparing it with --ifd")]
        rows = compare_project(data, results, binary, nix, pid, slug, kinds, system)
    # Every row of an IFD invocation, setup errors included, so that
    # `--realize`, `--develop` and `--recorded-nix` never select one.
    return [dict(row, ifd=True) for row in rows]


def compare_project(data, results, binary, nix, pid, slug, kinds, system):
    # Taken under the project's lock: publishing keeps the later comparison.
    started = time.time()

    def failed(error):
        return [dict(row, started=started) for row in setup_error(pid, slug, kinds, error)]

    missing = missing_inputs(data / "git" / pid, data / "nars", unavailable_inputs(data, pid))
    if missing:
        return [dict(row, started=started) for row in not_ready(pid, slug, kinds, missing)]
    dirs = Dirs(data, pid, nix.ifd)
    # An IFD run's sidecars never sit behind an ordinary row, even when
    # `--results` names the ordinary directory.
    out = results / (f"{pid}-ifd" if nix.ifd else pid)
    out.mkdir(parents=True, exist_ok=True)
    try:
        if nix.ifd:
            dirs.reset()
        else:
            dirs.make()
    except OSError as error:
        return failed(f"preparing {dirs.work.parent}: {error}")
    rows = []
    error = seed(nix, data, pid, dirs)
    if error:
        return failed(error)
    project = data / "git" / pid
    rc, *_ = nix.run(dirs, project, ["flake", "metadata", "--json", FLAKE], out / "metadata.json", out / "metadata.err")
    try:
        nix_root_hash = json.loads((out / "metadata.json").read_text())["locked"]["narHash"]
    except (ValueError, KeyError):
        nix_root_hash = None
    names, enumerate_errors = {}, {}
    for category, expr in enumerate_expressions(system).items():
        rc, *_ = nix.run(dirs, project, ["eval", "--impure", "--json", "--expr", expr],
                         out / f"names.{category}.json", out / f"names.{category}.err")
        if rc:
            names[category] = None
            enumerate_errors[category] = error_tail(out / f"names.{category}.err", 2000)
        else:
            names[category] = json.loads((out / f"names.{category}.json").read_text())
    enumerate_error = enumerate_errors or None
    # A build during metadata or enumeration that changed a seeded input
    # may have changed the selection too, whatever later checks find.
    if nix.ifd and not intact(nix, project, dirs):
        return failed("an import-from-derivation build changed a seeded input "
                                             "while the outputs were enumerated")
    for kind in kinds:
        row = {"project": slug, "id": pid, "kind": kind, "names": names.get(CATEGORY[kind]),
               "enumerate_error": enumerate_error}
        attribute, name = nix_attribute(names, kind, system)
        row["name"] = name
        if attribute == "unknown":
            attribute = "unknown: " + " | ".join(f"{k}: {v[-600:]}" for k, v in enumerate_errors.items())
        compare_selection(data, binary, nix, dirs, pid, out, kind, name, attribute, system, nix_root_hash, row,
                          dirs.own / f"native-{kind}" if nix.ifd else None)
        row["started"] = started
        rows.append(row)
    return rows


def compare_selection(data, binary, nix, dirs, pid, out, kind, name, attribute, system, nix_root_hash, row,
                      ifd_dir=None):
    """Evaluate one selection on both sides and fill `row` with "native",
    "nix", "nix_attribute" and "verdict". `name` is the fragment the native
    side resolves as the CLI does. `attribute` is the attribute path official
    Nix shows: None when the output is absent, or "unknown: <why>" when it
    could not be found. Files go to `out`, one directory per selection."""
    project = data / "git" / pid
    row["nix_attribute"] = "unknown" if attribute and attribute.startswith("unknown") else attribute
    native = native_eval(data, binary, pid, kind, name, out, system, nix_root_hash, nix.online, ifd_dir)
    row["native"] = native
    if nix.ifd:
        ifd_cache(data)
        # Before `seed` repairs it: a change from the previous selection's
        # official side still makes this row a setup error.
        if not native.get("setup_error") and not intact(nix, project, dirs):
            native["setup_error"] = "an import-from-derivation build changed a seeded input"
        error = seed(nix, data, pid, dirs, native.get("timing", {}).get("fetched_nar_hashes", []))
        if error:
            native["setup_error"] = error
    if native.get("setup_error"):
        nix_row = {"status": "skipped"}
    elif attribute is None:
        nix_row = {"status": "absent"}
    elif attribute.startswith("unknown"):
        nix_row = {"status": "error", "error": "enumerating outputs: " + attribute[len("unknown: "):]}
    else:
        nix_row = official(nix, dirs, project, out, kind, attribute, row)
    row["nix"] = nix_row
    if nix.ifd:
        # The official side may have run a build since the last check.
        if not native.get("setup_error") and not intact(nix, project, dirs):
            native["setup_error"] = "an import-from-derivation build changed a seeded input"
    row["verdict"] = verdict(row, out, kind)
    return row


def official(nix, dirs, project, out, kind, attribute, row):
    """`nix derivation show --recursive` of one attribute, through the app's
    program context for an app. Sets row["mainProgram"] for a package."""
    nix_row = {}
    target = attribute
    # A timeout or a failed sandbox start can leave no time report.
    timed, seconds, peak = True, 0.0, 0
    if attribute.startswith(("apps.", "defaultApp.")):
        rc, secs, rss = nix.run(dirs, project, ["eval", "--json", f"{FLAKE}#{attribute}", "--apply", APP_PROGRAM],
                                out / f"{kind}.nix.app.json", out / f"{kind}.nix.err")
        timed, seconds, peak = timed and secs is not None, seconds + (secs or 0), max(peak, rss or 0)
        if rc:
            nix_row = {"status": "error", "exit": rc, "error": error_tail(out / f"{kind}.nix.err", 3000)}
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
        rc, secs, rss = nix.run(dirs, project, ["derivation", "show", "--recursive", installable],
                                out / f"{kind}.nix.json", out / f"{kind}.nix.err")
        timed, seconds, peak = timed and secs is not None, seconds + (secs or 0), max(peak, rss or 0)
        if rc:
            nix_row.update(status="error", exit=rc, error=error_tail(out / f"{kind}.nix.err", 3000))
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
        rc, *_ = nix.run(dirs, project, ["eval", "--json", f"{FLAKE}#{attribute}", "--apply", MAIN_PROGRAM],
                         out / f"{kind}.nix.main.json", out / f"{kind}.nix.main.err")
        if not rc:
            row["mainProgram"] = json.loads((out / f"{kind}.nix.main.json").read_text())
    return nix_row


def clear(path):
    """Remove a tree whose objects may be read-only, such as a private store.
    With `--ifd`, Nix's builds may plant anything in it. A symlink, FIFO or
    socket at the top is unlinked, never followed. Below it, GNU chmod and
    rm walk relative to each directory, so no depth or path length stops
    them, they follow no symlink, and chmod opens each directory up before
    rm lists it. Raises OSError if anything is left."""
    try:
        mode = os.lstat(path).st_mode
    except FileNotFoundError:
        return
    if not stat.S_ISDIR(mode):
        os.unlink(path)
        return
    subprocess.run(["chmod", "-R", "u+rwx", "--", str(path)], stderr=subprocess.DEVNULL, check=False)
    subprocess.run(["rm", "-rf", "--", str(path)], stderr=subprocess.DEVNULL, check=False)
    if os.path.lexists(path):
        raise OSError(f"could not remove {path}")


def verdict(row, out, kind):
    native, nix = row["native"], row["nix"]
    if native.get("setup_error"):
        return "setup-error"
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
        # With `--ifd`, a match also needs the offline replay to select the
        # same closure from the receipts alone.
        replay = (native.get("timing", {}).get("imports") or {}).get("replay", "ok")
        return "match" if replay == "ok" else "replay-error"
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


def store_is_empty():
    """Whether the user's /nix/store holds no objects. Never empties it."""
    try:
        return not any(Path("/nix/store").iterdir())
    except OSError:
        return None


def realize_locked(data, binary, row, project, rev, last_modified, out, result, system, command):
    # In the opt-in system store mode, objects go to the shared /nix/store,
    # so the offline run finds what the online run installed.
    # Only develop-local supports it, and only with a nonempty value, as in
    # develop_local.rs. Other commands keep their store under `work`.
    system_store = command == "develop-local" and bool(os.environ.get("REAL_FLAKES_SYSTEM_STORE"))
    # Projects share /nix/store, so another project's run could fill it
    # between the emptiness check and this run. Hold one lock across both.
    store_lock = None
    if system_store:
        store_lock = open(data / "system-store.lock", "w")
        fcntl.flock(store_lock, fcntl.LOCK_EX)
    try:
        return _realize_locked(data, binary, row, project, rev, last_modified, out, result, system, command,
                               system_store)
    finally:
        if store_lock is not None:
            store_lock.close()


def _realize_locked(data, binary, row, project, rev, last_modified, out, result, system, command, system_store):
    pid = row["id"]
    tag = command
    for mode in ("online", "offline"):
        cold = store_is_empty() if system_store else True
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
                env = {"PATH": "/usr/bin:/bin", "HOME": str(work)}
                if mode == "online":
                    # Never offline, which must reach nothing.
                    env.update(proxy_env())
                # The opt-in system store mode, see develop_local.rs.
                if system_store:
                    env["REAL_FLAKES_SYSTEM_STORE"] = os.environ["REAL_FLAKES_SYSTEM_STORE"]
                rc = run_limited([*time_command(time_file), *cmd], REALIZE_TIMEOUT, 10, stdout=so, stderr=se,
                                 env=env)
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
        # Whether it started from an empty store. In system store mode the
        # store is outside `work`, so disk_mib does not count it.
        value["cold_store"] = cold
        if system_store:
            value["disk_mib"]["/nix/store"] = None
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
        declared = row.get("mainProgram") if row.get("kind") != "app" else None
        if result["smoke"]["status"] == "no-program" and declared is not None:
            result["smoke"] = missing_program(declared)
    return result


def missing_program(name):
    """A smoke command that could not run because the package declares a
    program (`meta.mainProgram`) none of its outputs has, as `nix run`
    fails: a failure, unlike a package that declares none."""
    return {"status": "error", "error": f"declared mainProgram {name!r} is not an executable in any output's bin"}


def darwin_smoke_profile(prefix, home, program):
    """Seatbelt for the smoke test: the base rules of the library's build
    profile (dyld, its shared cache, a few devices), the relocated prefix
    read-only and an empty home. No network, Mach services, IPC or other
    host files."""
    rules = [
        "(version 1)", "(deny default)", "(allow process-fork)",
        "(deny process-info*)", "(allow process-info* (target same-sandbox))",
        # The program may stop the processes it started, and no others.
        "(allow signal (target same-sandbox))",
        "(allow sysctl-read)", '(deny sysctl-read (sysctl-name-prefix "kern.proc"))',
        r'(deny sysctl-read (sysctl-name-regex #"^net\..*pcb"))',
        '(deny iokit-get-properties (iokit-property "IOUserClientCreator"))',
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


def smoke(offline, row, args=("--version",)):
    """Run the main program with `args` (--version): no network, empty home,
    read-only prefix, no credentials, 30 seconds."""
    runs = offline.get("runs", [])
    package = Path(runs[-1]["package_path"]) if runs else None
    program = offline.get("program") or row["nix"].get("program")
    if program and package:
        # The logical program path lives in the relocated package output.
        store_path = runs[-1]["package_store_path"]
        program = str(package) + program[len(store_path):] if program.startswith(store_path) else None
    if not program and package and (package / "bin").is_dir():
        name = row.get("mainProgram")
        if name is not None:
            # As `nix run`: a declared program is a path under bin, nested
            # or not, as on the Nix side; it must stay in the prefix.
            # A declaration that is not a path (false, 0, a list) names no
            # program. `bin/` first, so `/tool` stays under bin.
            declared = package / f"bin/{name}" if isinstance(name, str) else None
            real = Path(os.path.realpath(declared)) if declared else None
            inside = real is not None and real.is_relative_to(Path(os.path.realpath(package.parent)))
            program = str(declared) if inside and real.is_file() and os.access(real, os.X_OK) else None
        else:
            # Else a lone executable.
            programs = sorted(p for p in (package / "bin").iterdir() if p.is_file() and os.access(p, os.X_OK))
            program = str(programs[0]) if len(programs) == 1 else None
    if not program:
        return {"status": "no-program"}
    prefix = package.parent
    if DARWIN:
        with tempfile.TemporaryDirectory(dir="/tmp") as home, tempfile.TemporaryFile() as output:
            home = Path(home).resolve()
            profile = darwin_smoke_profile(prefix.resolve(), home, program)
            # An absolute launcher: the environment's PATH is the package's.
            cmd = ["/usr/bin/sandbox-exec", "-p", profile, "--", program, *args]
            try:
                rc = run_limited(cmd, SMOKE_TIMEOUT, 5, stdout=output, stderr=output, cwd=home, stdin=subprocess.DEVNULL,
                                 env={"HOME": str(home), "PATH": str(package / "bin"), "TMPDIR": str(home)})
            except OSError as error:
                return {"status": "error", "program": program, "output": f"launch: {error}"}
            output.seek(0)
            text = output.read().decode(errors="replace").strip()
        return {"status": "ok" if rc == 0 else "error", "exit": rc, "program": program, "output": text[:300]}
    cmd = ["/usr/bin/bwrap", "--unshare-all", "--die-with-parent", "--new-session", "--clearenv",
           "--ro-bind", str(prefix), str(prefix), "--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp",
           "--setenv", "HOME", "/tmp", "--setenv", "PATH", str(package / "bin"), "--", program, *args]
    with tempfile.TemporaryFile() as output:
        rc = run_limited(cmd, SMOKE_TIMEOUT, 5, stdout=output, stderr=output, stdin=subprocess.DEVNULL)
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
    """The first matching row per project, trying `kinds` in order. Not one
    compared with `--ifd`: realizing evaluates without import from
    derivation."""
    chosen = {}
    for kind in kinds:
        for row in compared:
            if row["id"] in ids and row["id"] not in chosen and row["kind"] == kind \
                    and row.get("verdict") == "match" and not row.get("ifd"):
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
    parser.add_argument("--results",
                        help="results directory name inside the data directory: by default "
                             "results, or results-ifd with --ifd")
    parser.add_argument("--recorded-nix", action="store_true",
                        help="evaluate natively only, against the official rows already in the results")
    parser.add_argument("--realize", action="store_true",
                        help="realize one matching package per project instead of comparing")
    parser.add_argument("--develop", action="store_true",
                        help="stage each matching dev shell from the cache and run a command in it")
    parser.add_argument("--develop-local", action="store_true",
                        help="as --develop, but fetch or build what the cache lacks first")
    parser.add_argument("--fetch", action="store_true",
                        help="compare with the network, so both sides can fetch and cache "
                             "sources that evaluation locks itself")
    parser.add_argument("--ifd", action="store_true",
                        help="allow import from derivation on both sides: substitution from "
                             "cache.nixos.org, then local builds (see README)")
    args = parser.parse_args()
    if args.ifd and (platform.system() != "Linux" or args.fetch or args.realize or args.develop
                     or args.develop_local or args.recorded_nix):
        # `--fetch` shares the network, and Nix's IFD builds run unsandboxed.
        # `--realize`, `--develop` and `--develop-local` evaluate without
        # import from derivation.
        parser.error("--ifd runs on Linux only, and not with --fetch, --realize, --develop, "
                     "--develop-local or --recorded-nix")
    # Every command's cleanup looks up its process groups.
    if not shutil.which("ps"):
        sys.exit("ps is required to stop each command's process groups")
    # A closed terminal or a plain kill stops the commands as Ctrl-C does.
    for sig in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(sig, interrupt)
    if DARWIN and args.fetch:
        parser.error("--fetch compares with official Nix, which runs on Linux only")
    data = args.data.resolve()
    # IFD rows go apart: `--realize` evaluates without import from derivation.
    results = data / (args.results or ("results-ifd" if args.ifd else "results"))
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
    produced = {}
    with interruptible(args.jobs) as pool:
        if args.recorded_nix:
            if not previous:
                sys.exit(f"{results_file} has no recorded official rows")
            by_project = {}
            for (pid, kind), row in sorted(previous.items()):
                # An IFD row's official side imported from derivations, and
                # the native side here does not.
                if pid in ids and kind in args.kinds and not row.get("ifd"):
                    by_project.setdefault(pid, []).append(row)
            futures = [pool.submit(recorded_project, data, results, binary, rows, args.system)
                       for rows in by_project.values()]
        else:
            nix = Nix(data, args.system, online=args.fetch, ifd=args.ifd)
            if args.ifd:
                ifd_cache(data)
            futures = [pool.submit(run_project, data, results, binary, nix, row[0], row[1], args.kinds,
                                   args.system) for row in cohort]
        for future in concurrent.futures.as_completed(futures):
            for row in future.result():
                if not row.get("busy"):
                    produced[(row["id"], row["kind"])] = row
                n, x = row.get("native", {}), row.get("nix", {})
                print(f"{row['id']} {row['project']:36} {row['kind']:7} {row['verdict']}"
                      f" native={n.get('seconds')}s/{n.get('rss_mib')}MiB nix={x.get('seconds')}s/{x.get('rss_mib')}MiB",
                      file=sys.stderr, flush=True)
    unready = {row["id"]: row.get("not_ready", "not ready: no recorded reason")
               for row in produced.values() if row["verdict"] == "not-ready"}
    for pid, error in sorted(unready.items()):
        print(f"{pid} {error}", file=sys.stderr)
    if unready:
        print(f"{len(unready)} of {len(cohort)} projects were not ready and not compared", file=sys.stderr)
    if produced:
        publish_rows(results_file, produced)


def publish_rows(results_file, produced):
    """Merge this invocation's rows into the results file as it is now, not
    as it was at startup, so rows another invocation published meanwhile
    stay."""
    results_file.parent.mkdir(exist_ok=True)
    with open(results_file.with_name(results_file.name + ".lock"), "w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        current = {}
        if results_file.exists():
            for row in json.loads(results_file.read_text()):
                current[(row["id"], row["kind"])] = row
        for key, row in produced.items():
            before = current.get(key)
            if "recorded_from" in row:
                if before is None or before.get("started") != row.pop("recorded_from"):
                    continue
            # A later invocation that owned the project after this one has
            # already published its newer result.
            elif before and before.get("started", 0) > row.get("started", 0):
                continue
            current[key] = row
        rows = sorted(current.values(), key=lambda r: (r["id"], ["package", "app", "shell"].index(r["kind"])))
        staged = results_file.with_name(f".{results_file.name}.{os.getpid()}")
        staged.write_text(json.dumps(rows, indent=1))
        os.replace(staged, results_file)


if __name__ == "__main__":
    main()
