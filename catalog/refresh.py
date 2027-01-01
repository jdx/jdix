"""Renew the signed feed for reviewed resolutions. No package execution."""

import base64
from collections import deque
from concurrent.futures import FIRST_COMPLETED, ThreadPoolExecutor, wait
from hashlib import sha256
from http.client import HTTPSConnection
import json
import os
from pathlib import Path
import re
import shutil
from ssl import SSLCertVerificationError
import subprocess
from tempfile import TemporaryDirectory
import time

from catalog.journal import Journal, checkpoint, github
from catalog import r2
from catalog.rows import approved, failures, resolution
from catalog.select import left_out

ROOT = Path(__file__).resolve().parents[1]
TTL = 7 * 86400
# Bound the union across reviewed rows separately from Rust's per-closure
# checks. Sized for three catalog platforms (x86_64-linux, aarch64-linux,
# aarch64-darwin) and broader mise registry coverage.
MAX_OBJECTS = 16384
MAX_METADATA = 128 << 20
CAPTURE_WORKERS = 4
OBJECT = re.compile(
    r"([0123456789abcdfghijklmnpqrsvwxyz]{32})-[a-zA-Z0-9+._?=-]{1,211}"
)


class Unavailable(RuntimeError):
    """The cache does not deliver an object. It says nothing about its bytes."""


def fetch(name, method="GET"):
    failure = None
    for attempt in range(3):
        conn = HTTPSConnection("cache.nixos.org", timeout=20)
        try:
            conn.request(
                method,
                "/" + name,
                headers={
                    "User-Agent": "mise-pkg-index/1",
                    "Cache-Control": "no-cache",
                },
            )
            response = conn.getresponse()
            # Judge the status first: reading the body can fail as well.
            if response.status == 404:
                raise Unavailable(f"the cache has no {name}")
            if response.status >= 500:
                failure = f"HTTP {response.status}"
            else:
                data = response.read(65537) if response.status == 200 else b""
                if response.status != 200 or len(data) > 65536:
                    raise ValueError(
                        f"bad response for {name} ({response.status})"
                    )
                return data
        except SSLCertVerificationError:
            raise
        except OSError as error:
            failure = str(error)
        finally:
            conn.close()
        time.sleep(2**attempt)
    raise Unavailable(f"could not fetch {name}: {failure}")


def _root(row):
    return row["store_path"].removeprefix("/nix/store/")


def _references(name, data):
    refs = [
        line[11:].strip()
        for line in data.decode().splitlines()
        if line.startswith("References:")
    ]
    if len(refs) > 1:
        raise ValueError(f"invalid references for {name}")
    return refs[0].split() if refs else []


def capture(rows, dest, check=None):
    """Only discover object names here. Rust verifies the complete signed closure.

    Returns the rows whose closure the cache does not deliver, each with the
    reason. `check` gets that list each time it grows and can stop the capture.
    Without it, the first such object does.
    """
    dest.mkdir()
    remaining = deque()
    seen = {}
    users = {}
    missing = {}

    def enqueue(item, user=None):
        match = OBJECT.fullmatch(item)
        if not match:
            raise ValueError("invalid reference")
        name = match[1] + ".narinfo"
        if user is not None:
            users.setdefault(name, set()).add(user)
        if name in seen:
            if seen[name] != item:
                raise ValueError(f"conflicting store paths for {name}")
            return
        if len(seen) >= MAX_OBJECTS:
            raise ValueError(f"catalog capture exceeds {MAX_OBJECTS} objects")
        seen[name] = item
        remaining.append(name)

    def unusable():
        reasons = {}
        for name, reason in missing.items():
            reach = [name]
            while reach:
                name = reach.pop()
                if name not in reasons:
                    reasons[name] = reason
                    reach.extend(users.get(name, ()))
        roots = [(row, _root(row).split("-", 1)[0] + ".narinfo") for row in rows]
        return [{"row": row, "reason": reasons[name]} for row, name in roots if name in reasons]

    for row in rows:
        enqueue(_root(row))

    # Only the coordinator expands the graph and writes files. Count queued
    # names against the limit before issuing any requests for them.
    total = 0
    active = {}
    with ThreadPoolExecutor(max_workers=CAPTURE_WORKERS) as pool:
        while remaining or active:
            while remaining and len(active) < CAPTURE_WORKERS:
                name = remaining.popleft()
                active[pool.submit(fetch, name)] = name
            done, _ = wait(active, return_when=FIRST_COMPLETED)
            for future in done:
                name = active.pop(future)
                try:
                    data = future.result()
                except Unavailable as error:
                    if check is None:
                        raise
                    missing[name] = str(error)
                    check(unusable())
                    continue
                total += len(data)
                if total > MAX_METADATA:
                    raise ValueError(f"catalog capture exceeds {MAX_METADATA} metadata bytes")
                for item in _references(name, data):
                    enqueue(item, name)
                (dest / name).write_bytes(data)
    # A missing object can gain users after its own request failed.
    return unusable()


def without_archive(rows, cache, check):
    """The rows whose closure names an archive that the cache does not deliver.

    `cache` holds the captured metadata. Only ask whether each archive exists:
    main's Buildkite build and the macOS check download and verify them.
    `check` gets the list each time it grows, as in `capture`.
    """
    users = {}
    for i, row in enumerate(rows):
        todo, seen = [_root(row)], set()
        while todo:
            item = todo.pop()
            file = cache / (item[:32] + ".narinfo")
            # Rows with missing metadata are left out already.
            if item in seen or not file.exists():
                continue
            seen.add(item)
            data = file.read_bytes()
            todo.extend(_references(file.name, data))
            url = re.findall(rb"^URL: (nar/[0-9A-Za-z._+-]+)$", data, re.MULTILINE)
            if len(url) != 1:
                raise ValueError(f"invalid archive address in {file.name}")
            users.setdefault(url[0].decode(), set()).add(i)

    def absent(url):
        try:
            fetch(url, "HEAD")
        except Unavailable as error:
            return str(error)

    reasons = {}
    with ThreadPoolExecutor(max_workers=CAPTURE_WORKERS) as pool:
        try:
            for url, reason in zip(users, pool.map(absent, users)):
                if reason:
                    reasons.update(dict.fromkeys(users[url], reason))
                    check([{"row": rows[i], "reason": reasons[i]} for i in reasons])
        except BaseException:
            pool.shutdown(cancel_futures=True)
            raise
    return [{"row": rows[i], "reason": reasons[i]} for i in reasons]


# The GitHub app whose `final` check counts.
BUILDKITE = 805657


def cli_crates():
    """Directories of the workspace crates that the catalog CLI is built from."""
    output = subprocess.check_output(
        ["cargo", "tree", "--locked", "-p", "mise-pkg-cli", "-e", "normal,build", "--prefix", "none"],
        cwd=ROOT, timeout=300, text=True,
        env={k: os.environ[k] for k in ("PATH", "HOME", "CARGO_HOME", "RUSTUP_HOME") if k in os.environ},
    )
    crates = set()
    for path in re.findall(r"\((/[^()]+)\)", output):
        crates.add(Path(path).resolve().relative_to(ROOT).as_posix() + "/")
    if not any(crate.endswith("/mise-pkg-cli/") for crate in crates):
        raise RuntimeError("cannot tell what the catalog CLI is built from")
    return crates


def check_unmoved():
    """Require that main has nothing newer that a list of tools depends on.

    A list verifies its tools for longer than main usually stands still.
    Documentation, tests and crates that the catalog CLI doesn't use can't
    change the proposed rows or how main was checked.
    """
    sha = os.environ["GITHUB_SHA"]
    head = github("git/ref/heads/main")["object"]["sha"]
    if head == sha:
        return
    comparison = github(f"compare/{sha}...{head}")
    files = comparison["files"]
    # GitHub lists at most 300 files.
    if comparison["status"] != "ahead" or len(files) >= 300:
        raise RuntimeError("main moved too far; dispatch the list again")
    # Everything else counts: tool and build settings can have many names.
    free = re.compile(r"(?:docs|crates|src|test|tests)/.+|[^/]+\.md")
    fixed = tuple(cli_crates())
    for file in files:
        for name in (file["filename"], file.get("previous_filename", "")):
            if name and (name.startswith(fixed) or not free.fullmatch(name)):
                raise RuntimeError(f"main changed {name}; dispatch the list again")


def stale_main_error():
    message = (
        "main advanced. Do not rerun this attempt because it uses the same stale commit. "
        "Dispatch a new run on current main."
    )
    inputs = {
        "publish": "publish=true, propose=false",
        "propose": "publish=false, propose=true",
        "stage": "publish=false, propose=false",
    }.get(os.environ.get("NIX_INDEX_RECOVERY"))
    if inputs:
        workflow = "https://github.com/jdx/jdix/actions/workflows/nix-index.yml"
        message += f" Open {workflow} and select Run workflow with {inputs} for this job."
        if summary := os.environ.get("GITHUB_STEP_SUMMARY"):
            with open(summary, "a") as file:
                file.write(f"\n### Nix index stopped\n\n{message}\n")
    return RuntimeError(message)


def check_build(wait=0, listed=False):
    # Deployment must follow a successful Buildkite run on this exact main commit.
    # Allow up to `wait` seconds for an unfinished build. A failed one stops at once.
    sha = os.environ["GITHUB_SHA"]
    deadline = time.monotonic() + wait
    while True:
        if listed:
            check_unmoved()
        elif github("git/ref/heads/main")["object"]["sha"] != sha:
            raise stale_main_error()
        checks = github(f"commits/{sha}/check-runs?check_name=final&filter=latest")
        conclusions = [
            r["conclusion"]
            for r in checks["check_runs"]
            if r["head_sha"] == sha and r["app"]["id"] == BUILDKITE and r["name"] == "final"
        ]
        if conclusions == ["success"]:
            return
        # No check yet, or one without a conclusion: the build has not finished.
        if conclusions not in ([], [None]):
            raise RuntimeError("main must pass Buildkite final before publishing")
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise RuntimeError("main's Buildkite final check has not finished")
        print("Waiting for main's Buildkite final check to finish", flush=True)
        time.sleep(min(30, remaining))


def reconcile():
    """Confirm an interrupted pointer write without fetching rows or reserving a sequence."""
    key = bytes.fromhex((ROOT / "catalog/signing-key.hex").read_text())
    key_id = sha256(key).hexdigest()
    return key, Journal(key_id, r2.get_pointer(key_id))


def confirm(executable, row, staging, work):
    """Verify what the cache delivered for a row before leaving it out.

    `capture` follows references that nobody has verified. The verifier checks
    an object's signature before it asks for the ones it refers to, but stops
    at the first that is missing. So start it at each delivered object of the
    closure. Any failure except a missing object stops here.
    """
    todo, seen = [_root(row)], set()
    while todo:
        item = todo.pop()
        file = staging / (item[:32] + ".narinfo")
        if item in seen or not file.exists():
            continue
        seen.add(item)
        todo.extend(_references(file.name, file.read_bytes()))
        _confirm(executable, row | {"store_path": "/nix/store/" + item}, staging, work)


def _confirm(executable, row, staging, work):
    file = work / "left-out.json"
    file.write_text(json.dumps(row))
    now = int(time.time())
    result = subprocess.run(
        [executable, "catalog", "stage-install", work / "left-out", "1", str(now),
         str(now + TTL), staging, file],
        input=bytes(32), capture_output=True, env={}, timeout=60,
    )
    if result.returncode == 0:
        shutil.rmtree(work / "left-out")
        return
    error = result.stderr.decode(errors="replace").strip()
    missing = re.search(r"cache request ([0-9a-z]{32}\.narinfo) failed: ", error)
    if not missing or (staging / missing[1]).exists():
        raise RuntimeError(f"cannot leave out {row['tool']} on {row['system']}: {error}")


def report(out, total):
    """Name the rows that this index leaves out in the log and the run's summary."""
    if not out:
        return
    table, lines = failures(f"{len(out)} of {total} approved rows left out of the index", out)
    for line in lines:
        print(f"::warning::Left out {line}", flush=True)
    if summary := os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(summary, "a") as file:
            file.write(table)


def refresh(work, live, executable):
    rows = json.loads(approved(executable))
    # The install checks on macOS and ARM64 Linux name the rows they could not install.
    failed = json.loads(os.environ["LEFT_OUT"]) if live else []
    if live and (arm64_left_out := os.environ.get("LEFT_OUT_LINUX_ARM64")):
        failed = failed + json.loads(arm64_left_out)
    everything = [resolution(row) for row in rows]
    staging, serving = work / "staging", work / "serving"

    def unusable(missing):
        return left_out(everything, failed + missing)

    missing = capture(everything, staging, unusable)
    linux = [row for row in everything if row["system"] in ("x86_64-linux", "aarch64-linux")]
    missing += without_archive(linux, staging, lambda more: unusable(missing + more))
    out = unusable(missing)
    dropped = [entry["row"] for entry in out]
    for row in dropped:
        confirm(executable, row, staging, work)
    report(out, len(rows))
    rows = [row for row in rows if resolution(row) not in dropped]
    resolutions = [resolution(row) for row in rows]
    files = []
    for i, row in enumerate(rows):
        path = work / f"row-{i}.json"
        path.write_text(json.dumps(row))
        files.append(path)
    if not files:
        raise ValueError("empty catalog")
    key = work / "trusted.pub"
    stage, mirror = work / "stage", work / "mirror"
    seed = os.urandom(32)
    previous = None
    sequence = 1
    if live:
        # Read after the slow public fetches, immediately before reservation.
        # A prior publisher's delayed write may have committed during capture.
        check_build()
        public, journal = reconcile()
        key.write_bytes(public)
        key_id = sha256(key.read_bytes()).hexdigest()
        seed = base64.b64decode(os.environ.pop("INDEX_SIGNING_SEED"), validate=True)
        if len(seed) != 32:
            raise ValueError("invalid signing seed")
        previous, sequence = journal.previous, journal.reserve()

    def catalog(*args, stdin=None):
        return (
            subprocess.check_output(
                [executable, "catalog", *map(str, args)],
                input=stdin,
                env={},
                timeout=60,
            )
            .decode()
            .strip()
        )

    issued = int(time.time())
    expires = issued + TTL
    catalog(
        "stage-install", stage, sequence, issued, expires, staging, *files, stdin=seed
    )
    del seed
    if not live:
        key.write_bytes((stage / "public.key").read_bytes())
        key_id = sha256(key.read_bytes()).hexdigest()
    capture(resolutions, serving)
    old = checkpoint(previous)
    verified = catalog(
        "verify-install", stage / "catalog", key, int(time.time()), old, serving, *files
    )
    catalog(
        "promote-install",
        mirror,
        stage / "catalog",
        key,
        int(time.time()),
        old,
        staging,
        serving,
        *files,
    )
    pointer = (mirror / "v1" / key_id / "stable.json").read_bytes()
    if checkpoint(pointer) != verified:
        raise RuntimeError("verified checkpoint differs from prepared channel")
    print(f"Verified {len(rows)} records at {verified}", flush=True)
    if live:
        check_build()
        journal.prepared(pointer)
        r2.publish(mirror, key_id, previous, expires)
        journal.confirm(pointer)
        print(f"Published https://nix.jdx.dev/v1/{key_id}/stable.json")
    else:
        print("Rehearsal only. No durable signing key, journal or R2 writes.")


def run(live: bool, executable: Path):
    with TemporaryDirectory() as tmp:
        refresh(Path(tmp), live, executable)
