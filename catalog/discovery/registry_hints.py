"""Fetch a single immutable mise registry as data for scheduled ordering."""

import gzip
from hashlib import sha256
import http.client
import io
import re
import sys
import tarfile
import time
import tomllib
import zlib

from catalog.discovery.discover import require
from catalog.discovery.release import TOKEN


REVISION = "d07f70b5b218e49766424c3f353db1818a07ec5a"
REGISTRY_SHA256 = "e94de532aa9635c42c79c5f2df40f3e07ef11d33b1900a88ba3ed5705c12bc15"
ARCHIVE_LIMIT = 56 << 20
TAR_LIMIT = 112 << 20
REGISTRY_LIMIT = 1 << 20


def optional_registry():
    # Only this one public input is optional. Release and checkpoint
    # validation must stay outside this exception boundary.
    try:
        return fetch()
    except (OSError, http.client.HTTPException, EOFError, zlib.error, tarfile.TarError,
            ValueError, OverflowError, RecursionError) as error:
        print(f"warning: registry hints unavailable ({type(error).__name__}), using ordinary order for this sweep",
              file=sys.stderr)
        return {}


def fetch():
    # Fixed public origin, no auth, redirects, git checkout or extraction.
    deadline = time.monotonic() + 90
    conn = http.client.HTTPSConnection("codeload.github.com", timeout=20)
    try:
        conn.request("GET", f"/jdx/mise/tar.gz/{REVISION}")
        response = conn.getresponse()
        require(response.status == 200, f"registry archive HTTP {response.status}")
        data = io.BytesIO()
        while chunk := response.read1(64 << 10):
            require(time.monotonic() < deadline, "registry download timed out")
            require(data.tell() + len(chunk) <= ARCHIVE_LIMIT, "oversized registry download")
            data.write(chunk)
        data.seek(0)
        return registry(data)
    finally:
        conn.close()


def registry(data):
    with gzip.GzipFile(fileobj=data) as compressed:
        raw = compressed.read(TAR_LIMIT + 1)
    require(len(raw) <= TAR_LIMIT, "oversized registry archive")
    root = f"mise-{REVISION}"
    files = {}
    total = 0
    with tarfile.open(fileobj=io.BytesIO(raw), mode="r:") as archive:
        for index, entry in enumerate(archive):
            parts = entry.name.split("/")
            require(index < 12000 and len(entry.name) <= 1024 and parts[0] == root
                    and not {"", ".", ".."}.intersection(parts) and "\\" not in entry.name,
                    "unexpected registry archive path")
            if parts[1:2] != ["registry"]:
                continue
            if len(parts) == 2 and entry.isdir():
                continue
            name = parts[-1]
            total += entry.size
            require(len(parts) == 3 and name.endswith(".toml") and TOKEN.fullmatch(name[:-5])
                    and len(files) < 2048 and name not in files
                    and entry.type in (tarfile.REGTYPE, tarfile.AREGTYPE)
                    and entry.sparse is None and 0 < entry.size <= 16384 and total <= REGISTRY_LIMIT,
                    "invalid registry file")
            with archive.extractfile(entry) as stream:
                files[name] = stream.read()
    # Pin the sorted registry bytes independently of GitHub's tar encoding.
    material = b"".join(name.encode() + b"\0" + sha256(body).digest() for name, body in sorted(files.items()))
    require(sha256(material).hexdigest() == REGISTRY_SHA256, "wrong mise registry digest")
    return {name[:-5]: tomllib.loads(data.decode()) for name, data in files.items()}


def matches(registry, hints):
    result = set()
    for attr, item in registry.items():
        hint = hints.get(attr)
        if hint is None or hint["program"] != attr:
            continue
        if attr not in item.get("bins", [attr]):
            continue
        projects = set()
        for field in ("homepage", "changelog"):
            match = re.match(r"https://github\.com/([A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+)(?:/|$)", hint.get(field) or "")
            if match:
                projects.add(match[1].lower())
        if len(projects) != 1:
            continue
        for backend in item.get("backends", []):
            value = backend.get("full") if isinstance(backend, dict) else backend
            match = re.fullmatch(r"(?:aqua|github|packslip):([A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+)(?:\[.*\])?", value or "")
            if match and match[1].lower() in projects:
                result.add(attr)
                break
    return result
