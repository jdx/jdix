"""Stage pinned cache bytes and run only the trusted offline installation checker."""

from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
import hashlib
import http.client
import json
import os
from pathlib import Path
import platform
import re
import shutil
import signal
import subprocess
import sys
from tempfile import TemporaryDirectory, mkdtemp
import time
from zipfile import ZipFile

from tools import native_batches as native

BUDGET = dict(jobs=60, objects=384, archive_bytes=768 << 20, nar_bytes=3 << 30, install_bytes=8 << 30)
ALPHABET = "0123456789abcdfghijklmnpqrsvwxyz"
PROFILE = Path(__file__).with_name("native.sb")
FETCH_SECONDS = 6 * 60
INSTALL_CUTOFF = 41 * 60
TIMEOUT = 60
WORKERS = 2


def costs(records):
    objects = {path: obj for r in records for path, obj in r["closure"].items()}
    return dict(jobs=len(records), objects=len(objects),
                archive_bytes=sum(obj["file_bytes"] for obj in objects.values()),
                nar_bytes=sum(obj["nar_bytes"] for obj in objects.values()),
                install_bytes=sum(obj["nar_bytes"] for r in records for obj in r["closure"].values()))


def within_budget(totals):
    return all(0 < totals[k] <= bound for k, bound in BUDGET.items())


def nix_hash(raw):
    n = int.from_bytes(hashlib.sha256(raw).digest(), "little")
    return "sha256:" + "".join(ALPHABET[(n >> bit) & 31] for bit in range(255, -1, -5))


def fetch(key, size):
    with closing(http.client.HTTPSConnection("cache.nixos.org", timeout=30)) as conn:
        conn.request("GET", "/" + key, headers={"User-Agent": "mise-pkg-native-verification"})
        with conn.getresponse() as response:
            if response.status != 200 or response.length not in (None, size):
                raise ValueError(f"unexpected cache response for {key}: {response.status}")
            return response.read(size + 1)


class FetchDeadline(Exception):
    """Bypass socket.create_connection's OSError retries across addresses."""


def timed_fetch(key, size, remaining):
    # Socket timeouts alone reset with every read. Staging runs on the main
    # thread before the worker pool starts on both supported Unix hosts.
    def expired(signum, frame):
        raise FetchDeadline("archive transfer deadline reached")

    previous = signal.signal(signal.SIGALRM, expired)
    try:
        signal.setitimer(signal.ITIMER_REAL, min(30, remaining))
        return fetch(key, size)
    finally:
        signal.setitimer(signal.ITIMER_REAL, 0)
        signal.signal(signal.SIGALRM, previous)


def stage(work, cache, *, cutoff=float("inf")):
    deadline = min(cutoff, time.monotonic() + FETCH_SECONDS)
    # The Linux planner authenticated these exact bytes. check_platform checks
    # the upstream signatures and NAR contents again during every installation.
    if work["costs"] != costs(work["records"]) or not within_budget(work["costs"]):
        raise ValueError("native verification exceeds budget")
    archives, keys = {}, {}
    (cache / "nar").mkdir()
    for record in work["records"]:
        for path, obj in record["closure"].items():
            match = native.STORE_PATH.fullmatch(path)
            data = work["metadata"][path].encode("ascii")
            if not match or native.sha(data) != obj["sha256"]:
                raise ValueError("native cache metadata mismatch")
            info = native.unique([line.split(": ", 1) for line in data.decode().splitlines()
                                 if not line.startswith("Sig: ")])
            key = info["URL"]
            size = obj["file_bytes"]
            if (info["StorePath"] != path or str(size) != info["FileSize"]
                    or not re.fullmatch(rf"nar/[01][{ALPHABET}]{{51}}\.nar(?:\.zst)?", key)):
                raise ValueError("unexpected cache path or size")
            keys[path] = key
            spec = size, info["FileHash"]
            if archives.setdefault(key, spec) != spec:
                raise ValueError("conflicting archive metadata")
            target = cache / (match[1] + ".narinfo")
            if target.exists() and target.read_bytes() != data:
                raise ValueError("conflicting store path hash")
            target.write_bytes(data)
    failures = {}
    for key, (size, checksum) in archives.items():
        remaining = deadline - time.monotonic()
        if remaining < 0.01:
            failures[key] = f"{key}: staging budget exhausted"
            continue
        try:
            data = timed_fetch(key, size, remaining)
        except (FetchDeadline, OSError, http.client.HTTPException, ValueError) as error:
            failures[key] = f"{key}: {type(error).__name__}: {error}"[:512]
            continue
        if len(data) != size or nix_hash(data) != checksum:
            failures[key] = f"incorrect archive length or digest for {key}"
            continue
        (cache / key).write_bytes(data)
    return {path: failures[key] for path, key in keys.items() if key in failures}


def sandbox(system, checker, cache, work):
    if system == "x86_64-linux":
        return [
            "/usr/bin/bwrap", "--unshare-all", "--die-with-parent", "--new-session", "--clearenv",
            "--ro-bind", "/usr/lib", "/usr/lib", "--ro-bind", "/usr/lib64", "/usr/lib64",
            "--symlink", "usr/lib", "lib", "--symlink", "usr/lib64", "lib64", "--dev", "/dev",
            "--ro-bind", checker, "/check", "--ro-bind", cache, "/cache", "--bind", work, "/work",
            "--chdir", "/work", "--setenv", "HOME", "/work", "--setenv", "TMPDIR", "/work",
            "--", "/check", "/work", "/cache",
        ]
    if system != "aarch64-darwin":
        raise ValueError("unknown native sandbox")
    return [
        "/usr/bin/sandbox-exec", "-f", PROFILE.resolve(), "-D", f"CHECKER={checker}",
        "-D", f"CACHE={cache}", "-D", f"WORK={work}", checker, work, cache,
    ]


def check(system, checker, cache, rows):
    work = Path(mkdtemp(prefix="v.", dir=cache.parent)).resolve()
    try:
        return subprocess.run(sandbox(system, checker, cache, work), cwd=work, env={"TMPDIR": str(work)},
                              input=json.dumps(rows).encode(), capture_output=True, timeout=TIMEOUT)
    finally:
        # A failed checker may leave read-only store directories. Never follow
        # a package symlink when restoring directory permissions for removal.
        for directory, _, _ in os.walk(work, followlinks=False):
            os.chmod(directory, 0o700, follow_symlinks=False)
        shutil.rmtree(work)


def verify(work, checker, output, image, *, started):
    cutoff = time.monotonic() + INSTALL_CUTOFF - max(0, time.time() - started)
    system = work["system"]
    host = {"Linux": "x86_64-linux", "Darwin": "aarch64-darwin"}[platform.system()]
    if system != host or platform.machine() != {"x86_64-linux": "x86_64", "aarch64-darwin": "arm64"}[host]:
        raise ValueError("wrong native host")
    policy = dict(system=system, image=image, kernel=platform.release(), timeout=TIMEOUT, workers=WORKERS,
                  budget=BUDGET, runner=native.sha(Path(__file__).read_bytes()),
                  sandbox=native.sha(PROFILE.read_bytes() if system == "aarch64-darwin"
                                     else Path("/usr/bin/bwrap").read_bytes()))
    policy_digest = native.sha(json.dumps(policy, sort_keys=True).encode())
    plan = native.plan(work["records"], policy_digest, native.sha(checker.read_bytes()), set(), 10)
    with TemporaryDirectory(prefix="cache.", dir=os.environ.get("TMPDIR", "/tmp")) as directory:
        cache = Path(directory).resolve()
        probe = check(system, checker, cache, [])
        if probe.returncode == 0 or b"no approved outputs for" not in probe.stderr:
            raise RuntimeError("offline installation checker sandbox probe failed")
        failures = stage(work, cache, cutoff=cutoff)

        def install(job):
            for path in job["closure"]:
                if path in failures:
                    return dict(test_sha256=job["test_sha256"], passed=False, expires_at=int(time.time()) + 86400,
                                seconds=0, status="archive_unavailable", diagnostic=failures[path])
            start = time.monotonic()
            if start >= cutoff:
                return dict(test_sha256=job["test_sha256"], passed=False, expires_at=int(time.time()) + 86400,
                            seconds=0, status="worker_deadline")
            pin = job["resolution"]
            try:
                result = check(system, checker, cache, [pin])
            except subprocess.TimeoutExpired:
                return dict(test_sha256=job["test_sha256"], passed=False, expires_at=int(time.time()) + 86400,
                            seconds=TIMEOUT, status="timeout")
            prefix = f"Checking {system} {pin['tool']}@{pin['version']} ({pin['store_path']})\n".encode()
            passed = result.returncode == 0 and result.stdout.startswith(prefix) and b" verified objects," in result.stdout
            return dict(test_sha256=job["test_sha256"], passed=passed, expires_at=int(time.time()) + 86400,
                        seconds=round(time.monotonic() - start, 3), status=result.returncode,
                        diagnostic=result.stderr[:512].decode(errors="replace"), stderr_sha256=native.sha(result.stderr))

        with ThreadPoolExecutor(max_workers=WORKERS) as pool:
            results = [outcome for batch in plan["batches"] for outcome in pool.map(install, batch)]
    if native.sha(checker.read_bytes()) != plan["installer_sha256"]:
        raise ValueError("checker changed during verification")
    summary = {key: value for key, value in work.items() if key not in ("records", "metadata")}
    blocked = sum(r["status"] in {"archive_unavailable", "worker_deadline"} for r in results)
    summary.update(native_passes=sum(r["passed"] for r in results), checked=len(results) - blocked, blocked=blocked)
    output.mkdir(mode=0o700)
    for name, value in (("summary", summary), ("plan", plan), ("policy", policy), ("receipts", results)):
        (output / f"{name}.json").write_text(json.dumps(value, sort_keys=True) + "\n")
    print(json.dumps(summary, sort_keys=True))


if __name__ == "__main__":
    os.umask(0o077)
    archive, system, page, expected, checker, output, image = sys.argv[1:]
    with ZipFile(archive) as bundle:
        with bundle.open(f"{system}-{page}.json") as stream:
            data = stream.read((64 << 20) + 1)
    if len(data) > 64 << 20 or native.sha(data) != expected:
        raise ValueError("native plan digest mismatch")
    work = json.loads(data, object_pairs_hook=native.unique)
    if work["page"] != int(page) or work["system"] != system or work["approved"] is not False or work["budget"] != BUDGET:
        raise ValueError("unexpected native plan")
    verify(work, Path(checker).resolve(), Path(output), image, started=int(os.environ["NATIVE_STARTED"]))
