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
import subprocess
from tempfile import TemporaryDirectory
import time

from catalog.journal import Journal, checkpoint, github
from catalog import r2
from catalog.rows import approved, resolution

ROOT = Path(__file__).resolve().parents[1]
TTL = 7 * 86400
# Bound the union across reviewed rows separately from Rust's per-closure
# checks. Keep the previous 1,024 × 64 KiB worst-case metadata budget.
MAX_OBJECTS = 8192
MAX_METADATA = 64 << 20
CAPTURE_WORKERS = 4
OBJECT = re.compile(
    r"([0123456789abcdfghijklmnpqrsvwxyz]{32})-[a-zA-Z0-9+._?=-]{1,211}"
)


def fetch(name):
    for attempt in range(3):
        conn = HTTPSConnection("cache.nixos.org", timeout=20)
        try:
            conn.request(
                "GET",
                "/" + name,
                headers={
                    "User-Agent": "mise-pkg-index/1",
                    "Cache-Control": "no-cache",
                },
            )
            response = conn.getresponse()
            data = response.read(65537)
            if response.status == 200 and len(data) <= 65536:
                return data
            if response.status < 500:
                raise ValueError(
                    f"bad metadata response for {name} ({response.status})"
                )
        except OSError:
            if attempt == 2:
                raise
        finally:
            conn.close()
        time.sleep(2**attempt)
    raise RuntimeError(f"could not fetch {name}")


def _references(name, data):
    refs = [
        line[11:].strip()
        for line in data.decode().splitlines()
        if line.startswith("References:")
    ]
    if len(refs) > 1:
        raise ValueError(f"invalid references for {name}")
    return refs[0].split() if refs else []


def capture(rows, dest):
    """Only discover object names here. Rust verifies the complete signed closure."""
    dest.mkdir()
    remaining = deque()
    seen = {}

    def enqueue(item):
        match = OBJECT.fullmatch(item)
        if not match:
            raise ValueError("invalid reference")
        name = match[1] + ".narinfo"
        if name in seen:
            if seen[name] != item:
                raise ValueError(f"conflicting store paths for {name}")
            return
        if len(seen) >= MAX_OBJECTS:
            raise ValueError(f"catalog capture exceeds {MAX_OBJECTS} objects")
        seen[name] = item
        remaining.append(name)

    for row in rows:
        enqueue(row["store_path"].removeprefix("/nix/store/"))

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
                data = future.result()
                total += len(data)
                if total > MAX_METADATA:
                    raise ValueError(f"catalog capture exceeds {MAX_METADATA} metadata bytes")
                for item in _references(name, data):
                    enqueue(item)
                (dest / name).write_bytes(data)


# The GitHub app whose `final` check counts.
BUILDKITE = 805657


# What main may change during a run for a list, except the crates that the
# catalog CLI is built from. Everything else counts, because tool and build
# settings can have many names.
FREE = r"(?:docs|crates|src|test|tests)/.+|[^/]+\.md"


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
    fixed = tuple(cli_crates())
    for file in files:
        for name in (file["filename"], file.get("previous_filename", "")):
            if name and (name.startswith(fixed) or not re.fullmatch(FREE, name)):
                raise RuntimeError(f"main changed {name}; dispatch the list again")


def check_build(wait=0, listed=False):
    # Deployment must follow a successful Buildkite run on this exact main commit.
    # Allow up to `wait` seconds for an unfinished build. A failed one stops at once.
    sha = os.environ["GITHUB_SHA"]
    deadline = time.monotonic() + wait
    while True:
        if listed:
            check_unmoved()
        elif github("git/ref/heads/main")["object"]["sha"] != sha:
            raise RuntimeError("main advanced; run the workflow again")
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


def refresh(work, live, executable):
    rows = json.loads(approved(executable))
    resolutions = [resolution(row) for row in rows]
    files = []
    for i, row in enumerate(rows):
        path = work / f"row-{i}.json"
        path.write_text(json.dumps(row))
        files.append(path)
    if not files:
        raise ValueError("empty catalog")
    staging, serving = work / "staging", work / "serving"
    capture(resolutions, staging)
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
