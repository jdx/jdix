"""Stage pinned cache bytes and run only the trusted offline installation checker."""

from concurrent.futures import ThreadPoolExecutor
import hashlib
from itertools import chain
import json
import os
from pathlib import Path
import platform
import re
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
# Installation time grows with the bytes each check extracts and verifies.
# Hosted Apple Silicon runners checked about 3 MiB/s with two workers, so a
# fixed minute timed out closures above roughly 180 MiB. Add a second per
# MiB, up to five minutes.
TIMEOUT_BYTES_PER_SECOND = 1 << 20
MAX_TIMEOUT = 300
POLICY_TIMEOUT = dict(base=TIMEOUT, bytes_per_second=TIMEOUT_BYTES_PER_SECOND, max=MAX_TIMEOUT)
WORKERS = 2
MAX_RETRIES = 2
# Each archive may retry once after a transient transport error: a stalled
# transfer, a dropped connection, or HTTP 429 or 5xx. A 404, a wrong length
# or a wrong digest never retries.
MAX_FETCH_RETRIES = 8
TRANSIENT_STATUS = re.compile(r": (?:429|5[0-9][0-9])$")
TRANSIENT_ERRORS = ("OSError", "TimeoutError", "ConnectionError", "ConnectionResetError",
                    "ConnectionRefusedError", "ConnectionAbortedError", "BrokenPipeError",
                    "RemoteDisconnected", "IncompleteRead", "socket.timeout", "gaierror",
                    "SSLEOFError")


def costs(records):
    objects = {path: obj for r in records for path, obj in r["closure"].items()}
    return dict(jobs=len(records), objects=len(objects),
                archive_bytes=sum(obj["file_bytes"] for obj in objects.values()),
                nar_bytes=sum(obj["nar_bytes"] for obj in objects.values()),
                install_bytes=sum(obj["nar_bytes"] for r in records for obj in r["closure"].values()))


def timeout_for(job):
    return min(MAX_TIMEOUT, TIMEOUT + costs([job])["install_bytes"] // TIMEOUT_BYTES_PER_SECOND)


class TransientFetchError(ValueError):
    pass


def transient(error):
    return isinstance(error, (subprocess.TimeoutExpired, TransientFetchError))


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
        message = result.stderr[:384].decode(errors="replace").strip()
        # native_fetch.py prints the exception type, then its message.
        if message.startswith(TRANSIENT_ERRORS) or TRANSIENT_STATUS.search(message):
            raise TransientFetchError(message)
        raise ValueError(message)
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
    # Only transient transport errors may retry, once, after every other
    # archive has had its first turn. Charge the full object against the
    # same caps. A retried archive passes the same length and digest checks.
    retries = []
    spare = min(MAX_FETCH_RETRIES, BUDGET["objects"] - work["costs"]["objects"])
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
            if (transient(error) and key not in retries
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


# Failure classes for the summary, in the order they are tried. The checker's
# diagnostic is untrusted text: it only selects a label and never changes
# whether a receipt passed.
REASONS = (
    ("found a script", "script_entry_point"),
    ("expected relocated native executable", "executable_not_relocated"),
    ("binary outside the installed output", "executable_outside_output"),
    ("No such file or directory", "missing_executable"),
    ("unsupported binary format", "unsupported_file_format"),
    ("unsupported static archive", "unsupported_file_format"),
    ("CPython bytecode", "unsupported_file_format"),
    ("unmapped store reference", "reference_outside_closure"),
    ("symlink may escape", "unsupported_symlink"),
    ("unsupported dependency symlink", "unsupported_symlink"),
    ("invalid installed Mach-O signature", "invalid_signature"),
    # Older checkers also report "and a relocated binary" when no file changed.
    ("expected the pinned output", "unexpected_output"),
)


def reason_counts(results):
    counts = {}
    for result in results:
        if not result["passed"]:
            counts[result["reason"]] = counts.get(result["reason"], 0) + 1
    return dict(sorted(counts.items()))


def reason(result):
    if isinstance(result["status"], str):
        return result["status"]
    diagnostic = result.get("diagnostic", "")
    return next((label for text, label in REASONS if text in diagnostic), "other")


def sandbox(system, checker, cache, work):
    if system in ("x86_64-linux", "aarch64-linux"):
        command = [
            "/usr/bin/bwrap", "--unshare-all", "--die-with-parent", "--new-session", "--clearenv",
            "--ro-bind", "/usr/lib", "/usr/lib",
        ]
        if Path("/usr/lib64").is_dir():
            command += ["--ro-bind", "/usr/lib64", "/usr/lib64", "--symlink", "usr/lib64", "lib64"]
        command += [
            "--symlink", "usr/lib", "lib", "--dev", "/dev",
            "--ro-bind", checker, "/check", "--ro-bind", cache, "/cache", "--bind", work, "/work",
            "--chdir", "/work", "--setenv", "HOME", "/work", "--setenv", "TMPDIR", "/work",
            "--", "/check", "/work", "/cache",
        ]
        return command
    if system != "aarch64-darwin":
        raise ValueError("unknown native sandbox")
    return [
        "/usr/bin/sandbox-exec", "-f", PROFILE.resolve(), "-D", f"CHECKER={checker}",
        "-D", f"CACHE={cache}", "-D", f"WORK={work}", checker, work, cache,
    ]


def check(system, checker, cache, rows, timeout=TIMEOUT):
    work = Path(mkdtemp(prefix="v.", dir=cache.parent)).resolve()
    try:
        command = sandbox(system, checker, cache, work)
        if not rows:
            command.append("--probe-store")
        return subprocess.run(command, cwd=work, env={"TMPDIR": str(work)},
                              input=json.dumps(rows).encode(), capture_output=True, timeout=timeout)
    finally:
        # A failed checker may leave read-only store directories. Never follow
        # a package symlink when restoring directory permissions for removal.
        for directory, _, _ in os.walk(work, followlinks=False):
            os.chmod(directory, 0o700, follow_symlinks=False)
        shutil.rmtree(work)


def verify(work, checker, output, image, *, started):
    cutoff = time.monotonic() + INSTALL_CUTOFF - max(0, time.time() - started)
    system = work["system"]
    host = {
        ("Linux", "x86_64"): "x86_64-linux",
        ("Linux", "aarch64"): "aarch64-linux",
        ("Darwin", "arm64"): "aarch64-darwin",
    }.get((platform.system(), platform.machine()))
    if system != host:
        raise ValueError("wrong native host")
    policy = dict(system=system, image=image, kernel=platform.release(), timeout=POLICY_TIMEOUT, workers=WORKERS,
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
            # The cutoff leaves room for one base timeout before the job
            # limit. A larger check must also finish within that room.
            if start + timeout_for(job) - TIMEOUT >= cutoff:
                return dict(test_sha256=job["test_sha256"], passed=False, expires_at=int(time.time()) + 86400,
                            seconds=0, status="worker_deadline")
            for path in job["closure"]:
                if path in failures:
                    return dict(test_sha256=job["test_sha256"], passed=False, expires_at=int(time.time()) + 86400,
                                seconds=0, status="archive_unavailable", diagnostic=failures[path])
            pin = job["resolution"]
            limit = timeout_for(job)
            try:
                result = check(system, checker, cache, [pin], timeout=limit)
            except subprocess.TimeoutExpired:
                return dict(test_sha256=job["test_sha256"], passed=False, expires_at=int(time.time()) + 86400,
                            seconds=limit, status="timeout")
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
            if retries <= 0:
                break
            if result["status"] != "timeout" or time.monotonic() + timeout_for(job) >= cutoff:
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
    for result in results:
        if not result["passed"]:
            result["reason"] = reason(result)
    summary.update(native_passes=sum(r["passed"] for r in results), checked=len(results) - blocked, blocked=blocked,
                   reasons=reason_counts(results))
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
