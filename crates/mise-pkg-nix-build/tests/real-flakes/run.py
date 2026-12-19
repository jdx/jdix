#!/usr/bin/env python3
"""Compare native evaluation of real locked flakes with official Nix 2.36.

Local only. See README.md. Reads `cohort.tsv`, `projects/<id>/` and `nars/`
from the data directory and writes `results/` there. Both evaluators run in
Bubblewrap with no network, an empty home and no credentials. Nothing from
a project is built or run here, except the derivations that `--ifd` builds
for import from derivation (see README.md).
"""

import argparse
import concurrent.futures
import fcntl
import hashlib
import json
import os
import shutil
import stat
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

SYSTEM = "x86_64-linux"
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
# One evaluation per category, so a category that fails to evaluate (for
# example a flake-parts partition that fetches a second lock) is unknown,
# not absent, and does not hide the others.
ENUMERATE = {
    category: f"""
let
  o = (builtins.getFlake "{FLAKE}").outputs;
  s = "{SYSTEM}";
in
  if o ? {category} && o.{category} ? ${{s}} then builtins.attrNames o.{category}.${{s}} else [ ]
"""
    for category in ("packages", "apps", "devShells")
}
ENUMERATE["legacy"] = f"""
let
  o = (builtins.getFlake "{FLAKE}").outputs;
in
  builtins.filter (a: o ? ${{a}} && o.${{a}} ? "{SYSTEM}") [ "defaultPackage" "defaultApp" "devShell" ]
"""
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
        cmd = ["timeout", "-k", "5", str(timeout), *prlimit(), *sandbox, *mounts,
               "--bind", report, "/report", "--",
               "/usr/bin/time", "-f", "%e %M", "-o", "/report/time", *inner]
        rc = subprocess.run(cmd, stdout=stdout, stderr=stderr, stdin=stdin).returncode
        return rc, *report_time(report)


def report_time(report):
    """GNU time's (wall seconds, peak RSS in MiB). With `--ifd`, Nix's builds
    can write the report directory, so read only a regular file, without
    following a link or blocking, and only its first 4 KiB."""
    try:
        fd = os.open(Path(report, "time"), os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except OSError:
        return None, None
    try:
        if not stat.S_ISREG(os.fstat(fd).st_mode):
            return None, None
        fields = os.read(fd, 4096).decode().split()
        return float(fields[-2]), round(int(fields[-1]) / 1024)
    except (OSError, IndexError, ValueError, UnicodeDecodeError):
        return None, None
    finally:
        os.close(fd)


def prlimit():
    return ["prlimit", f"--as={MEMORY}", "--core=0", "--"]


# DNS and CA certificates for `--fetch`, which shares the host network.
CERTS = "/etc/ssl/certs/ca-certificates.crt"
ONLINE_MOUNTS = ["--ro-bind", "/etc/resolv.conf", "/etc/resolv.conf",
                 "--ro-bind", "/etc/ssl", "/etc/ssl"]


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

    def __init__(self, data, online=False, ifd=False):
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
        options = NIX_OPTIONS if program == NIX else []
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
                "--setenv", "PATH", "/usr/bin", "--setenv", "NIX_SSL_CERT_FILE", CERTS,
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


IFD_CACHE_LOCK = threading.Lock()
# The directory Nix 2.36 writes build traces to in a file:// binary cache.
TRACE = "build-trace-v2"


def publish(path, text):
    """Write a file other projects' Nix may be reading, atomically."""
    tmp = path.with_name(f".{path.name}.{threading.get_ident()}")
    tmp.write_text(text)
    os.replace(tmp, path)


def ifd_cache(data):
    """A file:// binary cache of the signed cache.nixos.org objects in the
    mirror: every narinfo by its hash part, every NAR by its URL. Keys the
    mirror lacks or recorded as 404 are absent here too. Workers refresh it
    one at a time, and each file appears whole, after its NAR."""
    with IFD_CACHE_LOCK:
        refresh_ifd_cache(data)


def refresh_ifd_cache(data):
    cache, mirror = data / "ifd-cache", data / "mirror" / "cache"
    (cache / "nar").mkdir(parents=True, exist_ok=True)
    # The mount point for each project's own trace.
    (cache / TRACE).mkdir(exist_ok=True)
    info = cache / "nix-cache-info"
    if not info.exists():
        publish(info, "StoreDir: /nix/store\nWantMassQuery: 0\nPriority: 30\n")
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
            publish(info, text)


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


def seed(nix, data, pid, dirs, extra=()):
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
        publish(marker, f"{sri}\n{added.read_text().strip()}\n")
    return None


def nix_attribute(names, kind):
    """The attribute the Nix CLI would select, or ("unknown", "") when a
    category it would consult first could not be enumerated."""
    for category, name in CHAINS[kind]:
        legacy = category in ("defaultPackage", "defaultApp", "devShell")
        known = names["legacy" if legacy else category]
        if known is None:
            return "unknown", ""
        if legacy and category in known:
            return f"{category}.{SYSTEM}", ""
        if not legacy and name in known:
            return f"{category}.{SYSTEM}.{name}", ""
    explicit = names[CATEGORY[kind]]
    if explicit:
        return f"{CATEGORY[kind]}.{SYSTEM}.{explicit[0]}", explicit[0]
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


def native_ifd(data, binary, pid, kind, name, out, ifd, stdout, stderr):
    """The native side with import from derivation, outside Bubblewrap: its
    builds run in the library's own Bubblewrap sandbox, which cannot nest.
    It may download sources that evaluation locks itself, and fills the
    cache.nixos.org mirror. Returns (exit code, seconds, peak RSS in MiB)."""
    project = data / "git" / pid
    rev, last_modified = (data / "git" / f"{pid}.meta").read_text().split()
    (data / "mirror").mkdir(exist_ok=True)
    env = {"PATH": "/usr/bin:/bin", "HOME": str(ifd), "REAL_FLAKES_FETCH": "1",
           "REAL_FLAKES_MIRROR": str(data / "mirror"), "REAL_FLAKES_IFD": str(ifd)}
    with tempfile.TemporaryDirectory() as report:
        cmd = ["timeout", "-k", "5", str(TIMEOUT), *prlimit(), "/usr/bin/time", "-f", "%e %M",
               "-o", f"{report}/time", str(binary), "eval", str(data / "nars"), kind, name, str(out),
               str(project), str(data / "git" / f"{pid}.tracked"), rev, last_modified]
        rc = subprocess.run(cmd, stdout=stdout, stderr=stderr, stdin=subprocess.DEVNULL, env=env).returncode
        return rc, *report_time(report)


def native_command(data, binary, pid, kind, name, out, online=False):
    """With `online`, the tool may download sources that evaluation locks
    itself into the NAR cache. Otherwise it has no network and reads the
    cache only."""
    project = data / "git" / pid
    rev, last_modified = (data / "git" / f"{pid}.meta").read_text().split()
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
    ], ["/real-flakes", "eval", "/nars", kind, name, f"/out/{out.name}",
        "/project", "/tracked", rev, last_modified,
    ]


def results(data, ifd):
    """IFD rows go apart: `--realize` evaluates without import from derivation."""
    return data / ("results-ifd" if ifd else "results")


def setup_error(pid, slug, kinds, error):
    return [{"project": slug, "id": pid, "kind": k, "name": "", "nix_attribute": None,
             "native": {"status": "error", "error": f"setup: {error}"}, "nix": {"status": "skipped"},
             "verdict": "setup-error"} for k in kinds]


def run_project(data, binary, nix, pid, slug, kinds):
    if not nix.ifd:
        return compare_project(data, binary, nix, pid, slug, kinds)
    # Each run resets the project's IFD state, which another invocation
    # may be using.
    (data / "ifd-state").mkdir(exist_ok=True)
    with open(data / "ifd-state" / f"{pid}.lock", "w") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return setup_error(pid, slug, kinds, "another invocation is comparing it with --ifd")
        return compare_project(data, binary, nix, pid, slug, kinds)


def compare_project(data, binary, nix, pid, slug, kinds):
    dirs = Dirs(data, pid, nix.ifd)
    out = results(data, nix.ifd) / pid
    out.mkdir(parents=True, exist_ok=True)
    if nix.ifd:
        dirs.reset()
    else:
        dirs.make()
    rows = []
    error = seed(nix, data, pid, dirs)
    if error:
        return setup_error(pid, slug, kinds, error)
    project = data / "git" / pid
    rc, *_ = nix.run(dirs, project, ["flake", "metadata", "--json", FLAKE], out / "metadata.json", out / "metadata.err")
    try:
        nix_root_hash = json.loads((out / "metadata.json").read_text())["locked"]["narHash"]
    except (ValueError, KeyError):
        nix_root_hash = None
    names, enumerate_errors = {}, {}
    for category, expr in ENUMERATE.items():
        rc, *_ = nix.run(dirs, project, ["eval", "--impure", "--json", "--expr", expr],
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
        attribute, name = nix_attribute(names, kind)
        row["nix_attribute"] = attribute
        row["name"] = name
        # Native, with the same selection rule as the CLI.
        native_out = out / f"{kind}.native.json"
        with open(out / f"{kind}.native.out", "wb") as so, open(out / f"{kind}.native.err", "wb") as se:
            if nix.ifd:
                ifd = dirs.own / f"native-{kind}"
                clear(ifd)
                ifd.mkdir(mode=0o700)
                rc, secs, rss = native_ifd(data, binary, pid, kind, name, native_out, ifd, so, se)
            else:
                rc, secs, rss = measured(*native_command(data, binary, pid, kind, name, native_out, nix.online),
                                         so, se, mounts=[])
        try:
            native = json.loads((out / f"{kind}.native.out").read_text().splitlines()[-1])
        except (IndexError, json.JSONDecodeError):
            native = {"status": "error", "stage": "crash",
                      "error": f"exit {rc}: {(out / f'{kind}.native.err').read_text()[-1500:]}"}
        native.update({"exit": rc, "seconds": secs, "rss_mib": rss})
        if nix_root_hash and native.get("root_nar_hash") and native["root_nar_hash"] != nix_root_hash:
            native["root_hash_mismatch"] = nix_root_hash
        row["native"] = native
        if nix.ifd:
            ifd_cache(data)
            error = seed(nix, data, pid, dirs, native.get("timing", {}).get("fetched_nar_hashes", []))
            if error:
                native["seed_error"] = error
        # Official.
        nix_row = {}
        if native.get("seed_error"):
            nix_row = {"status": "skipped"}
        elif attribute is None:
            nix_row = {"status": "absent"}
        elif attribute == "unknown":
            nix_row = {"status": "error", "error": "enumerating outputs: " + " | ".join(
                f"{k}: {v[-600:]}" for k, v in enumerate_errors.items())}
        else:
            target = attribute
            # A timeout or a failed sandbox start can leave no time report.
            timed, seconds, peak = True, 0.0, 0
            if attribute.startswith(("apps.", "defaultApp.")):
                rc, secs, rss = nix.run(dirs, project, ["eval", "--json", f"{FLAKE}#{attribute}",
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
                rc, secs, rss = nix.run(dirs, project, ["derivation", "show", "--recursive", installable],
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
                rc, *_ = nix.run(dirs, project, ["eval", "--json", f"{FLAKE}#{attribute}", "--apply", MAIN_PROGRAM],
                                 out / f"{kind}.nix.main.json", out / f"{kind}.nix.main.err")
                if not rc:
                    row["mainProgram"] = json.loads((out / f"{kind}.nix.main.json").read_text())
        row["nix"] = nix_row
        row["verdict"] = verdict(row, out, kind)
        rows.append(row)
    return rows


def clear(path):
    """Remove a tree whose objects may be read-only, such as a private store.
    With `--ifd`, Nix's builds may plant anything in it: symlinks are
    unlinked, never followed, as are FIFOs and sockets, and each directory
    is made accessible before it is listed."""
    try:
        mode = os.lstat(path).st_mode
    except FileNotFoundError:
        return
    if not stat.S_ISDIR(mode):
        os.unlink(path)
        return
    os.chmod(path, 0o700)
    with os.scandir(path) as entries:
        children = [Path(entry.path) for entry in entries]
    for child in children:
        clear(child)
    os.rmdir(path)


def verdict(row, out, kind):
    native, nix = row["native"], row["nix"]
    if native.get("seed_error"):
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


def realize_project(data, binary, row):
    """Realize the package selection through ClosurePlan. `online` fills the
    mirror of cache.nixos.org and upstream fixed-output sources and may run
    local builds. The cold and warm runs then use only the mirror: any key
    it lacks fails closed without a network request."""
    pid = row["id"]
    project = data / "git" / pid
    rev, last_modified = (data / "git" / f"{pid}.meta").read_text().split()
    out = data / "results" / pid
    result = {"id": pid, "project": row["project"], "kind": row["kind"], "name": row["name"]}
    # The build library needs exclusive use of its directories, which
    # another invocation for the same project would remove.
    SHORT_ROOT.mkdir(mode=0o700, parents=True, exist_ok=True)
    os.chmod(SHORT_ROOT, 0o700)
    with open(SHORT_ROOT / f"{pid}.lock", "w") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return dict(result, online={"status": "error", "error": "another invocation is realizing it"})
        return realize_locked(data, binary, row, project, rev, last_modified, out, result)


def realize_locked(data, binary, row, project, rev, last_modified, out, result):
    pid = row["id"]
    for mode in ("online", "offline"):
        # Relocation needs a private prefix shorter than every store path
        # in the closure, so realize under a short root.
        work = SHORT_ROOT / f"{pid}{mode[:2]}"
        if work.exists():
            subprocess.run(["chmod", "-R", "u+w", work], check=False)
            shutil.rmtree(work)
        work.mkdir(mode=0o700)
        cmd = [str(binary), "realize", str(data / "nars"), str(data / "mirror"), mode, str(work),
               row["kind"], row["name"], str(project), str(data / "git" / f"{pid}.tracked"), rev,
               last_modified]
        start = time.monotonic()
        with open(out / f"realize.{mode}.out", "wb") as so, open(out / f"realize.{mode}.err", "wb") as se:
            try:
                rc = subprocess.run(["timeout", "-k", "10", str(REALIZE_TIMEOUT), *cmd], stdout=so,
                                    stderr=se, env={"PATH": "/usr/bin:/bin", "HOME": str(work)}).returncode
            except OSError as error:
                rc = str(error)
        try:
            value = json.loads((out / f"realize.{mode}.out").read_text().splitlines()[-1])
        except (IndexError, ValueError):
            value = {"status": "error", "error": f"exit {rc}: {(out / f'realize.{mode}.err').read_text()[-1500:]}"}
        value["wall_seconds"] = round(time.monotonic() - start, 2)
        # Build only what the comparison qualified.
        matched = row["native"].get("drv_path")
        if value.get("status") == "ok" and value.get("drv_path") != matched:
            value.update(status="error", error=f"realized {value.get('drv_path')}, but {matched} matched")
        result[mode] = value
        if value.get("status") != "ok":
            break
    offline = result.get("offline", {})
    if offline.get("status") == "ok":
        result["smoke"] = smoke(offline, row)
    return result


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
    cmd = ["timeout", "-k", "5", "30", "/usr/bin/bwrap", "--unshare-all", "--die-with-parent",
           "--new-session", "--clearenv", "--ro-bind", str(prefix), str(prefix), "--proc", "/proc",
           "--dev", "/dev", "--tmpfs", "/tmp", "--setenv", "HOME", "/tmp", "--setenv", "PATH",
           str(package / "bin"), "--", program, "--version"]
    proc = subprocess.run(cmd, capture_output=True)
    text = (proc.stdout + proc.stderr).decode(errors="replace").strip()
    return {"status": "ok" if proc.returncode == 0 else "error", "exit": proc.returncode,
            "program": program, "output": text[:300]}


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("data", type=Path)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--only", nargs="*")
    parser.add_argument("--jobs", type=int, default=4)
    parser.add_argument("--kinds", nargs="*", default=["package", "app", "shell"])
    parser.add_argument("--realize", action="store_true",
                        help="realize one matching package per project instead of comparing")
    parser.add_argument("--fetch", action="store_true",
                        help="compare with the network, so both sides can fetch and cache "
                             "sources that evaluation locks itself")
    parser.add_argument("--ifd", action="store_true",
                        help="allow import from derivation on both sides: substitution from "
                             "cache.nixos.org, then local builds (see README)")
    args = parser.parse_args()
    if args.ifd and (args.fetch or args.realize):
        # `--fetch` shares the network, and Nix's IFD builds run unsandboxed.
        parser.error("--ifd cannot be combined with --fetch or --realize")
    data = args.data.resolve()
    binary = data / "bin" / "real-flakes"
    binary.parent.mkdir(exist_ok=True)
    shutil.copy2(args.binary, binary)
    nix = Nix(data, online=args.fetch, ifd=args.ifd)
    if args.ifd:
        ifd_cache(data)
    cohort = [line.split("\t") for line in (data / "cohort.tsv").read_text().splitlines() if line]
    if args.only:
        cohort = [row for row in cohort if row[0] in args.only]
    if args.realize:
        compared = json.loads((data / "results" / "results.json").read_text())
        # A matching package, else a matching app, realized as compared:
        # an app keeps its own selection and program.
        ids = {c[0] for c in cohort}
        chosen = {}
        for kind in ("package", "app"):
            for row in compared:
                if row["id"] in ids and row["id"] not in chosen and row["kind"] == kind \
                        and row.get("verdict") == "match":
                    chosen[row["id"]] = row
        realized_file = data / "results" / "realize.json"
        realized = json.loads(realized_file.read_text()) if realized_file.exists() else {}
        with concurrent.futures.ThreadPoolExecutor(args.jobs) as pool:
            for result in pool.map(lambda r: realize_project(data, binary, r), chosen.values()):
                realized[result["id"]] = result
                runs = result.get("offline", {}).get("runs", [])
                print(result["id"], result["project"], result.get("online", {}).get("status"),
                      result.get("offline", {}).get("status"), [r.get("seconds") for r in runs],
                      result.get("smoke", {}).get("status"), file=sys.stderr, flush=True)
                realized_file.write_text(json.dumps(realized, indent=1))
        return
    results_file = results(data, args.ifd) / "results.json"
    previous = {}
    if results_file.exists():
        for row in json.loads(results_file.read_text()):
            previous[(row["id"], row["kind"])] = row
    with concurrent.futures.ThreadPoolExecutor(args.jobs) as pool:
        futures = {
            pool.submit(run_project, data, binary, nix, row[0], row[1], args.kinds): row for row in cohort
        }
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
