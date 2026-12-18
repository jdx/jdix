"""Stage pinned cache bytes and run only the trusted offline installation checker."""

from concurrent.futures import ThreadPoolExecutor
import hashlib
from itertools import chain
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
from tempfile import TemporaryDirectory, mkdtemp
import time
from zipfile import ZipFile

from catalog.discovery.native_fetch import ALPHABET, ARCHIVE
from tools import native_batches as native

BUDGET = dict(jobs=60, objects=384, archive_bytes=768 << 20, nar_bytes=3 << 30, install_bytes=8 << 30)
FETCHER = Path(__file__).with_name("native_fetch.py").resolve()
PROFILE = Path(__file__).with_name("native.sb")
FETCH_SECONDS = 6 * 60
INSTALL_CUTOFF = 41 * 60
TIMEOUT = 60
WORKERS = 2
MAX_RETRIES = 2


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


def fetch(key, size, timeout):
    # A socket timeout resets on each read. Give the complete request its
    # own wall-clock limit, including connection retries and trickling data.
    result = subprocess.run(
        [sys.executable, "-I", "-B", FETCHER, key, str(size)], env={}, stdin=subprocess.DEVNULL,
        capture_output=True, timeout=timeout,
    )
    if result.returncode:
        raise ValueError(result.stderr[:384].decode(errors="replace"))
    return result.stdout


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
                    or not ARCHIVE.fullmatch(key)):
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
    # Only wall-clock stalls may retry, once, after every other archive
    # has had its first turn. Charge the full object against the same cap.
    retries = []
    spare = min(MAX_RETRIES, BUDGET["objects"] - work["costs"]["objects"])
    total = work["costs"]["archive_bytes"]
    for key in chain(archives, retries):
        size, checksum = archives[key]
        remaining = deadline - time.monotonic()
        if remaining < 0.01:
            failures[key] = f"{key}: staging budget exhausted"
            continue
        try:
            data = fetch(key, size, min(30, remaining))
        except (subprocess.TimeoutExpired, OSError, ValueError) as error:
            failures[key] = f"{key}: {type(error).__name__}: {error}"[:512]
            if (isinstance(error, subprocess.TimeoutExpired) and key not in retries
                    and len(retries) < spare and total + size <= BUDGET["archive_bytes"]):
                retries.append(key)
                total += size
            continue
        if len(data) != size or nix_hash(data) != checksum:
            failures[key] = f"incorrect archive length or digest for {key}"
            continue
        (cache / key).write_bytes(data)
        failures.pop(key, None)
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
        command = sandbox(system, checker, cache, work)
        if not rows:
            command.append("--probe-store")
        return subprocess.run(command, cwd=work, env={"TMPDIR": str(work)},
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
                  budget=BUDGET, fetcher=native.sha(FETCHER.read_bytes()), runner=native.sha(Path(__file__).read_bytes()),
                  sandbox=native.sha(PROFILE.read_bytes() if system == "aarch64-darwin"
                                     else Path("/usr/bin/bwrap").read_bytes()))
    policy_digest = native.sha(json.dumps(policy, sort_keys=True).encode())
    plan = native.plan(work["records"], policy_digest, native.sha(checker.read_bytes()), set(), 10)
    with TemporaryDirectory(prefix="cache.", dir=os.environ.get("TMPDIR", "/tmp")) as directory:
        cache = Path(directory).resolve()
        probe = check(system, checker, cache, [])
        if probe.returncode != 0 or probe.stdout != b"read-only store publication succeeded\n":
            detail = probe.stderr[:512].decode(errors="replace")
            raise RuntimeError(f"sandbox cannot publish a read-only store directory: {detail}")
        failures = stage(work, cache, cutoff=cutoff)

        def install(job):
            start = time.monotonic()
            if start >= cutoff:
                return dict(test_sha256=job["test_sha256"], passed=False, expires_at=int(time.time()) + 86400,
                            seconds=0, status="worker_deadline")
            for path in job["closure"]:
                if path in failures:
                    return dict(test_sha256=job["test_sha256"], passed=False, expires_at=int(time.time()) + 86400,
                                seconds=0, status="archive_unavailable", diagnostic=failures[path])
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
        # A busy host can stall one checker. Give timeouts a single
        # isolated turn after the first pass, within the original limits.
        jobs = [job for batch in plan["batches"] for job in batch]
        remaining = BUDGET["install_bytes"] - costs(jobs)["install_bytes"]
        retries = min(MAX_RETRIES, BUDGET["jobs"] - len(jobs))
        for i, (job, result) in enumerate(zip(jobs, results, strict=True)):
            if retries <= 0 or time.monotonic() + TIMEOUT >= cutoff:
                break
            if result["status"] != "timeout":
                continue
            size = costs([job])["install_bytes"]
            if size <= remaining:
                remaining -= size
                retries -= 1
                results[i] = dict(install(job), retried_timeout=True)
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
