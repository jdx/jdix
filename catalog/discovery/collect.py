"""Collect bounded public metadata observations for offline candidate replay."""

import argparse
from collections import Counter
from contextlib import contextmanager
from datetime import datetime, timezone
import fcntl
import http.client
import json
import os
from pathlib import Path
import re
import stat
import subprocess
from tempfile import NamedTemporaryFile
import time
from urllib.parse import urlsplit

from catalog.discovery.candidates import Closures, build_evidence, resolve
from catalog.discovery.capture import Capture, Missing, digest, read
from catalog.discovery.discover import BASE32, GITHUB, HYDRA, SYSTEMS, require
from catalog.discovery.release import (
    BASE, RELEASE, RELEASE_FILES, package_hint, packages, release_inputs, release_page,
    release_revision, store_paths,
)

CACHE = "cache.nixos.org"
RELEASE_HOST = "releases.nixos.org"
HYDRA_JOB = re.compile(r"/eval/[1-9][0-9]{0,10}/job/[A-Za-z0-9_+.-]+")
HYDRA_BUILD = r"/build/[1-9][0-9]{0,10}"
PATHS = {
    HYDRA: re.compile(rf"{HYDRA_JOB.pattern}|{HYDRA_BUILD}|/eval/[1-9][0-9]{{0,10}}"),
    GITHUB: re.compile(r"/repos/NixOS/nixpkgs/git/commits/[0-9a-f]{40}"),
    CACHE: re.compile(rf"/{BASE32}{{32}}\.narinfo"),
    RELEASE_HOST: re.compile(rf"/nixpkgs/{RELEASE.pattern}(?:/(?:{'|'.join(map(re.escape, RELEASE_FILES))}))?"),
}
MAX_JOBS = 20
MAX_NARINFO = 128


class Transport:
    def __init__(self, budget):
        self.budget = Counter(budget)
        self.next_request = {}
        self.stop = time.monotonic() + 600

    def get(self, url, limit):
        target = urlsplit(url)
        host = target.netloc
        require(
            target.scheme == "https" and host in PATHS and PATHS[host].fullmatch(target.path)
            and not target.query and not target.fragment,
            "unsupported metadata URL",
        )
        now = time.monotonic()
        earliest = max(now, self.next_request.get(host, now))
        if self.budget[host] < 1 or earliest >= self.stop:
            raise Missing(f"request_budget_{host}")
        time.sleep(earliest - now)
        self.budget[host] -= 1
        self.next_request[host] = time.monotonic() + (0.2 if host == CACHE else 0.5)

        conn = http.client.HTTPSConnection(host, timeout=20)
        try:
            conn.request("GET", target.path, headers={
                "User-Agent": "mise-pkg-candidate-metadata",
                "Accept": "application/json" if host in (HYDRA, GITHUB) else "*/*",
            })
            with conn.getresponse() as response:
                status = response.status
                if status in (403, 429) or status >= 500:
                    self.budget[host] = 0
                    raise Missing(f"http_{status}")
                if status == 404:
                    raise Missing("http_404")
                if host == HYDRA and HYDRA_JOB.fullmatch(target.path):
                    location = response.getheader("Location", "")
                    require(
                        status == 302 and re.fullmatch(
                            rf"https://{re.escape(HYDRA)}{HYDRA_BUILD}", location
                        ),
                        "unexpected Hydra redirect",
                    )
                    return location.encode("ascii")
                if status != 200:
                    raise Missing(f"http_{status}")
                expected = response.length
                require(expected is None or expected <= limit, f"oversized metadata: {url}")
                raw = response.read(limit + 1)
                require(len(raw) <= limit, f"oversized metadata: {url}")
                require(expected is None or len(raw) == expected, f"incomplete metadata: {url}")
                return raw
        except (OSError, http.client.HTTPException) as error:
            self.budget[host] = 0
            raise Missing(f"transport_failure_{host}") from error
        finally:
            conn.close()


class Recorder:
    def __init__(self, root, transport):
        root.mkdir(mode=0o700, exist_ok=True)
        require(stat.S_ISDIR(root.lstat().st_mode), f"expected capture directory: {root}")
        self.capture = Capture(root)
        self.transport = transport

    def get(self, name, url, limit, expected=None):
        if name in self.capture.records:
            data = self.capture.get(name, url, limit)
            require(expected is None or digest(data) == expected, f"bad release digest for {name}")
            return data
        try:
            data = self.transport.get(url, limit)
        except Missing as error:
            if str(error) == "http_404":
                self.record(name, url, None, limit)
            raise
        require(expected is None or digest(data) == expected, f"bad release digest for {name}")
        self.record(name, url, data, limit)
        return data

    def record(self, name, url, data, limit):
        root = self.capture.root
        relative = Path(name)
        require(not relative.is_absolute() and ".." not in relative.parts, "invalid observation name")
        parent = root
        for part in relative.parent.parts:
            parent /= part
            parent.mkdir(mode=0o700, exist_ok=True)
            require(stat.S_ISDIR(parent.lstat().st_mode), f"invalid capture directory: {parent}")
        dest = root / relative
        item = dict(file=name, url=url)
        if data is None:
            require(not dest.exists() and not dest.is_symlink(), f"ambiguous observation: {dest}")
            item["status"] = 404
        else:
            # A complete observation may remain after interruption before ledger append.
            with NamedTemporaryFile(dir=parent) as pending:
                pending.write(data)
                pending.flush()
                os.fsync(pending.fileno())
                try:
                    os.link(pending.name, dest)
                except FileExistsError:
                    require(read(dest, limit) == data, f"changed observation: {dest}")
            item.update(size=len(data), sha256=digest(data))
        item["time"] = datetime.now(timezone.utc).isoformat()

        line = (json.dumps(item, sort_keys=True) + "\n").encode()
        flags = os.O_WRONLY | os.O_CREAT | os.O_APPEND | os.O_NONBLOCK | os.O_NOFOLLOW
        fd = os.open(root / "sources.jsonl", flags, 0o600)
        try:
            info = os.fstat(fd)
            require(stat.S_ISREG(info.st_mode), "expected regular observation ledger")
            if os.write(fd, line) != len(line):
                os.ftruncate(fd, info.st_size)
                os.fsync(fd)
                raise OSError("incomplete observation ledger write")
            os.fsync(fd)
        finally:
            os.close(fd)
        self.capture.records[name] = item


@contextmanager
def private_capture(root):
    root.mkdir(mode=0o700, exist_ok=True)
    info = root.lstat()
    require(
        stat.S_ISDIR(info.st_mode) and info.st_uid == os.getuid() and info.st_mode & 0o077 == 0,
        "expected a private capture directory",
    )
    fd = os.open(root / ".collector-lock", os.O_CREAT | os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, 0o600)
    try:
        require(stat.S_ISREG(os.fstat(fd).st_mode), "expected a regular capture lock")
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        yield
    finally:
        os.close(fd)


def initialize(root, name):
    require(RELEASE.fullmatch(name), "expected an immutable nixpkgs release name")
    transport = Transport({RELEASE_HOST: 4, HYDRA: 1, GITHUB: 1})
    capture = Recorder(root / "inputs", transport)
    url = BASE + name
    html = capture.get("release.html", url, 128 << 10).decode()
    evaluation, expected = release_page(html, name)
    blobs = {
        file: capture.get(file, f"{url}/{file}", limit, expected[file])
        for file, limit in RELEASE_FILES.items()
    }
    revision = release_revision(blobs["git-revision"], name)
    capture.get(f"eval-{evaluation}", f"https://{HYDRA}/eval/{evaluation}", 4 << 20)
    capture.get("commit.json", f"https://{GITHUB}/repos/NixOS/nixpkgs/git/commits/{revision}", 128 << 10)
    source, _, _, _ = release_inputs(root / "inputs")
    print(json.dumps(source, sort_keys=True))


def collect(root, jobs, narinfos):
    require(0 < len(jobs) == len(set(jobs)) <= MAX_JOBS, f"expected up to {MAX_JOBS} distinct jobs")
    require(0 <= narinfos <= MAX_NARINFO, f"narinfo budget must be at most {MAX_NARINFO}")
    source, members, blobs, _ = release_inputs(root / "inputs")
    names = packages(blobs["packages.json.br"])
    paths = store_paths(blobs["store-paths.xz"])
    batch = []
    for job in jobs:
        attr, _, system = job.rpartition(".")
        require(system in SYSTEMS and attr in names, f"unknown release job: {job}")
        hint = package_hint(attr, names[attr], paths)
        require(system in hint["systems"], f"job is outside declared platforms: {job}")
        batch.append((job, system, hint))

    transport = Transport({HYDRA: 2 * len(jobs), CACHE: narinfos})
    builds = Recorder(root / "hydra", transport)
    cache = Closures(Recorder(root / "evidence", transport))
    for job, system, hint in batch:
        try:
            build, _ = build_evidence(builds, job, source["evaluation"])
            pin = resolve(hint, system, build, source, members)
            cache.resolve(pin["store_path"])
            observe = "signed_closure"
        except (KeyError, TypeError, ValueError, Missing) as error:
            observe = str(error)
        print(json.dumps(dict(job=job, result=observe), sort_keys=True))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    subcommands = parser.add_subparsers(dest="command", required=True)
    seed = subcommands.add_parser("init", help="acquire one immutable release")
    seed.add_argument("release")
    seed.add_argument("capture", type=Path)
    batch = subcommands.add_parser("batch", help="extend a capture with selected jobs")
    batch.add_argument("capture", type=Path)
    batch.add_argument("--job", action="append", required=True)
    batch.add_argument("--narinfos", type=int, default=64)
    args = parser.parse_args()
    try:
        with private_capture(args.capture):
            if args.command == "init":
                initialize(args.capture, args.release)
            else:
                collect(args.capture, args.job, args.narinfos)
    except (KeyError, Missing, OSError, RuntimeError, TypeError, ValueError, subprocess.SubprocessError) as error:
        parser.exit(1, f"{parser.prog}: {error}\n")


if __name__ == "__main__":
    main()
