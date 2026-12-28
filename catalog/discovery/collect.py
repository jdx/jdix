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
from urllib.parse import unquote, urlsplit

from catalog.discovery.candidates import Closures, FailedBuild, build_evidence, resolve
from catalog.discovery.capture import Capture, LEDGER_LIMIT, Missing, decode, digest, read
from catalog.discovery.discover import BASE32, GITHUB, HYDRA, SYSTEMS, release_tag_observation, release_tag_segment, require
from catalog.discovery.release import (
    BASE, RELEASE, RELEASE_FILES, commit_tree, evaluation_members, package_hint, packages,
    release_inputs, release_page, release_revision, store_paths,
)

CACHE = "cache.nixos.org"
RELEASE_HOST = "releases.nixos.org"
HYDRA_JOB = re.compile(r"/eval/[1-9][0-9]{0,10}/job/[A-Za-z0-9_+.-]+")
HYDRA_BUILD = r"/build/[1-9][0-9]{0,10}"
GITHUB_COMPARE = re.compile(r"/repos/NixOS/nixpkgs/compare/([a-f0-9]{40})\.\.\.([a-f0-9]{40})")
GITHUB_RELEASE = re.compile(
    r"/repos/([a-z0-9-]{1,39}/[a-z0-9_.-]{1,100})/releases/(latest|tags/[A-Za-z0-9_.~%-]{1,512})",
)
PATHS = {
    HYDRA: re.compile(rf"{HYDRA_JOB.pattern}|{HYDRA_BUILD}|/eval/[1-9][0-9]{{0,10}}"),
    GITHUB: re.compile(r"/repos/NixOS/nixpkgs/git/commits/[0-9a-f]{40}"),
    CACHE: re.compile(rf"/{BASE32}{{32}}\.narinfo"),
    RELEASE_HOST: re.compile(rf"/nixpkgs/{RELEASE.pattern}(?:/(?:{'|'.join(map(re.escape, RELEASE_FILES))}))?"),
}
MAX_JOBS = 20
MAX_NARINFO = 192


def update_observation(path, query):
    """Map exact public update endpoints to their observation names."""
    compare = GITHUB_COMPARE.fullmatch(path)
    if compare and query == "page=2&per_page=1":
        return f"ancestry/{compare[1]}...{compare[2]}.json"
    release = GITHUB_RELEASE.fullmatch(path)
    if release and not query and release[1].split("/")[1] not in {".", ".."}:
        repository, endpoint = release.groups()
        if endpoint != "latest":
            encoded = endpoint[5:]
            try:
                tag = unquote(encoded, errors="strict")
                if release_tag_segment(tag) != encoded:
                    return None
            except ValueError:
                return None
            return release_tag_observation(repository, tag)
        return f"releases/{repository}/latest.json"
    return None


class Transport:
    def __init__(self, budget, token=None):
        """All requests are anonymous, except that GitHub gets `token` if there is one."""
        self.budget = Counter(budget)
        self.token = token
        self.next_request = {}
        self.stop = time.monotonic() + 600

    def get(self, url, limit):
        target = urlsplit(url)
        host = target.netloc
        route = PATHS.get(host)
        allowed = route and route.fullmatch(target.path) and not target.query
        if host == GITHUB:
            allowed = allowed or update_observation(target.path, target.query)
        require(
            target.scheme == "https" and not target.fragment and allowed,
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
            path = target.path + ("?" + target.query if target.query else "")
            headers = {
                "User-Agent": "mise-pkg-candidate-metadata",
                "Accept": "application/json" if host in (HYDRA, GITHUB) else "*/*",
            }
            if host == GITHUB and self.token:
                headers["Authorization"] = "Bearer " + self.token
            conn.request("GET", path, headers=headers)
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
                    self.budget[host] = 0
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
        except ValueError:
            self.budget[host] = 0
            raise
        finally:
            conn.close()


def replace_bytes(path, data):
    with NamedTemporaryFile(dir=path.parent, delete=False) as pending:
        tmp = Path(pending.name)
        try:
            require(pending.write(data) == len(data), f"incomplete write for {path.name}")
            pending.flush()
            os.fsync(pending.fileno())
            os.replace(tmp, path)
        finally:
            tmp.unlink(missing_ok=True)


def sync_directory(path):
    fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


class Recorder:
    def __init__(self, root, transport):
        root.mkdir(mode=0o700, exist_ok=True)
        require(stat.S_ISDIR(root.lstat().st_mode), f"expected capture directory: {root}")
        self.capture = Capture(root)
        self.transport = transport
        self.ledger = read(root / "sources.jsonl", LEDGER_LIMIT) if self.capture.ledger else b""
        self.pending = None

    @contextmanager
    def transaction(self):
        require(self.pending is None, "capture transaction already open")
        self.pending = []
        try:
            yield
            self.record_all(self.pending)
        finally:
            self.pending = None

    def get(self, name, url, limit, expected=None, *, parse=None):
        previous = self.capture.records.get(name)
        if previous is not None and previous["url"] != url:
            raise RuntimeError(f"observation origin mismatch: {name}")
        recorded = previous is not None and previous.get("status") != 404
        data = self.capture.get(name, url, limit) if recorded else self.transport.get(url, limit)
        require(expected is None or digest(data) == expected, f"bad release digest for {name}")
        result = data if parse is None else parse(data)
        if not recorded:
            observation = (name, url, data)
            if self.pending is None:
                self.record_all([observation])
            else:
                self.pending.append(observation)
        return result

    def record_all(self, observations):
        if not observations:
            return
        root = self.capture.root
        directories = {root}
        records, additions, replacements = {}, [], {}
        for name, url, data in observations:
            relative = Path(name)
            require(not relative.is_absolute() and ".." not in relative.parts, "invalid observation name")
            previous = self.capture.records.get(name)
            require(
                name not in records and (previous is None or (previous.get("status") == 404 and previous["url"] == url)),
                f"duplicate observation: {name}",
            )
            parent = root
            for part in relative.parent.parts:
                parent /= part
                parent.mkdir(mode=0o700, exist_ok=True)
                require(stat.S_ISDIR(parent.lstat().st_mode), f"invalid capture directory: {parent}")
                directories.add(parent)
            item = dict(file=name, url=url, size=len(data), sha256=digest(data), time=datetime.now(timezone.utc).isoformat())
            records[name] = item
            line = (json.dumps(item, sort_keys=True) + "\n").encode()
            if previous is None:
                additions.append(line)
            else:
                replacements[name] = line

        ledger = self.ledger
        if replacements:
            ledger = b"".join(
                replacements.get(decode(entry)["file"], entry)
                for entry in ledger.splitlines(keepends=True)
            )
        if additions:
            separator = b"\n" if ledger and not ledger.endswith(b"\n") else b""
            ledger += separator + b"".join(additions)
        require(len(ledger) <= LEDGER_LIMIT, "oversized observation ledger")
        # A whole transaction becomes visible with the ledger rename.
        for name, _, data in observations:
            replace_bytes(root / name, data)
        for directory in sorted(directories, key=lambda path: len(path.parts), reverse=True):
            sync_directory(directory)
        sync_directory(root.parent.resolve(strict=True))
        replace_bytes(root / "sources.jsonl", ledger)
        sync_directory(root)
        self.ledger = ledger
        self.capture.records.update(records)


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
        sync_directory(root.parent.resolve(strict=True))
        yield
    finally:
        os.close(fd)


def initialize(root, name, token=None):
    require(RELEASE.fullmatch(name), "expected an immutable nixpkgs release name")
    transport = Transport({RELEASE_HOST: 4, HYDRA: 1, GITHUB: 1}, token)
    capture = Recorder(root / "inputs", transport)
    url = BASE + name
    with capture.transaction():
        evaluation, expected = capture.get(
            "release.html", url, 128 << 10, parse=lambda raw: release_page(raw.decode(), name),
        )
        blobs = {
            file: capture.get(file, f"{url}/{file}", limit, expected[file])
            for file, limit in RELEASE_FILES.items()
        }
        revision = release_revision(blobs["git-revision"], name)
        capture.get(
            f"eval-{evaluation}", f"https://{HYDRA}/eval/{evaluation}", 4 << 20,
            parse=lambda raw: evaluation_members(raw, evaluation, revision),
        )
        tree = capture.get(
            "commit.json", f"https://{GITHUB}/repos/NixOS/nixpkgs/git/commits/{revision}", 128 << 10,
            parse=lambda raw: commit_tree(decode(raw), revision),
        )
        packages(blobs["packages.json.br"])
        store_paths(blobs["store-paths.xz"])
    source = dict(release=url, evaluation=evaluation, revision=revision, tree=tree)
    print(json.dumps(source, sort_keys=True))


def collect(root, jobs, narinfos, *, expected_source=None):
    require(0 < len(jobs) == len(set(jobs)) <= MAX_JOBS, f"expected up to {MAX_JOBS} distinct jobs")
    require(0 <= narinfos <= MAX_NARINFO, f"narinfo budget must be at most {MAX_NARINFO}")
    source, members, blobs, _ = release_inputs(root / "inputs")
    require(expected_source is None or source == expected_source, "update report does not match release capture")
    names = packages(blobs["packages.json.br"])
    paths = store_paths(blobs["store-paths.xz"])
    batch, results = [], {}
    for job in jobs:
        attr, _, system = job.rpartition(".")
        require(system in SYSTEMS and attr in names, f"unknown release job: {job}")
        # A saved batch can name a job that a newer rule no longer allows.
        # Drop it with its reason, or every resumed run stops at it again.
        try:
            hint = package_hint(attr, names[attr], paths)
            require(system in hint["systems"], "no_target_platform")
        except (KeyError, TypeError, ValueError) as error:
            results[job] = str(error)
            print(json.dumps(dict(job=job, result=results[job], dropped=True), sort_keys=True))
            continue
        batch.append((job, system, hint))

    transport = Transport({HYDRA: 2 * len(batch), CACHE: narinfos})
    builds = Recorder(root / "hydra", transport)
    cache = Closures(Recorder(root / "evidence", transport))
    for job, system, hint in batch:
        try:
            with builds.transaction():
                build, _ = build_evidence(builds, job, source["evaluation"])
                pin = resolve(hint, system, build, source, members)
            cache.resolve(pin["store_path"])
            observe = "signed_closure"
        except FailedBuild:
            observe = "finished_build_failure"
        except (KeyError, TypeError, ValueError, Missing) as error:
            observe = str(error)
        results[job] = observe
        print(json.dumps(dict(job=job, result=observe), sort_keys=True))
    return results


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
