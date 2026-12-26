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
# Main's Buildkite run takes about 10 minutes. The workflows' job timeouts
# leave room for one full wait.
BUILD_WAIT = 15 * 60
BUILD_POLL = 30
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


def check_build():
    # Deployment must follow a successful Buildkite run on this exact main commit.
    # A run can start minutes after a merge, so wait for a build in progress.
    sha = os.environ["GITHUB_SHA"]
    deadline = time.monotonic() + BUILD_WAIT
    while True:
        if github("git/ref/heads/main")["object"]["sha"] != sha:
            raise RuntimeError("main advanced; run the workflow again")
        checks = github(f"commits/{sha}/check-runs?check_name=final&filter=latest")
        runs = [
            r
            for r in checks["check_runs"]
            if r["head_sha"] == sha
            and r["app"]["id"] == 805657
            and r["name"] == "final"
        ]
        if len(runs) == 1 and runs[0]["conclusion"] == "success":
            return
        # No check yet, or one without a conclusion, means Buildkite is not done.
        if len(runs) > 1 or (runs and runs[0]["conclusion"] is not None):
            raise RuntimeError("main must pass Buildkite final before publishing")
        if time.monotonic() >= deadline:
            raise RuntimeError("Buildkite final did not finish on main in time")
        print("Waiting for Buildkite final on main", flush=True)
        time.sleep(BUILD_POLL)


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
