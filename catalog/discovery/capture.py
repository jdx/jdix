"""Read immutable observations from a private capture directory."""

import hashlib
import json
import os
import stat

from catalog.discovery.discover import require, unique

LEDGER_LIMIT = 32 << 20


def digest(data):
    return hashlib.sha256(data).hexdigest()


def decode(data):
    return json.loads(data, object_pairs_hook=unique)


def read(path, limit):
    flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
    fd = os.open(path, flags)
    try:
        info = os.fstat(fd)
        require(stat.S_ISREG(info.st_mode) and info.st_size <= limit, f"invalid capture file: {path}")
        with os.fdopen(fd, "rb", closefd=False) as stream:
            data = stream.read(limit + 1)
    finally:
        os.close(fd)
    require(len(data) <= limit, f"oversized capture file: {path}")
    return data


class Missing(Exception):
    pass


class Capture:
    def __init__(self, root, *, required=False):
        self.root = root
        self.records = {}
        self.ledger = None
        try:
            ledger = read(root / "sources.jsonl", LEDGER_LIMIT)
        except FileNotFoundError:
            if required:
                raise
            return
        self.ledger = digest(ledger)
        for line in ledger.splitlines():
            item = decode(line)
            name = item["file"]
            require(name not in self.records, f"duplicate observation: {name}")
            self.records[name] = item

    def get(self, name, url, limit, *, parse=None):
        item = self.records.get(name)
        if item is None:
            raise Missing("uncaptured")
        if url != item["url"]:
            raise RuntimeError(f"observation origin mismatch: {name}")
        if item.get("status") == 404:
            raise Missing("http_404")
        path = self.root / name
        try:
            data = read(path, limit)
        except (OSError, ValueError) as error:
            raise RuntimeError(f"unreadable observation: {path}") from error
        if len(data) != item["size"] or digest(data) != item["sha256"]:
            raise RuntimeError(f"changed observation: {path}")
        return data if parse is None else parse(data)
