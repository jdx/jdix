"""Freeze sparse insertion points so approval changes never reorder a sweep."""

from collections import Counter
from itertools import groupby
import json
import re

from catalog.discovery import registry_hints
from catalog.discovery.capture import decode, digest, read
from catalog.discovery.discover import SYSTEMS, require
from catalog.discovery.release import TOKEN


FORMAT = "registry-order-v1"
LIMIT = 128 << 10


def bucket_for(attr):
    return digest(attr.encode())[:2]


def groups(queue):
    for attr, items in groupby(queue, key=lambda k: k[1]):
        yield attr, list(items)


def freeze(source, queue, preferred):
    # Protect the first 15–16 ordinary slots. Only promote intact multi-platform
    # groups, and only forward: a group already ahead of its slot keeps its place.
    urgent = []
    ordinary = []
    for attr, jobs in groups(queue):
        if attr in preferred and 2 <= len(jobs) <= len(SYSTEMS):
            urgent.append((attr, len(ordinary), len(jobs)))
        else:
            ordinary.append((attr, jobs))
    anchors = {}
    start = 0
    used = 4
    for name, before, size in urgent:
        if used + size > 4:
            count = 0
            while start < len(ordinary) and count + len(ordinary[start][1]) <= 16:
                count += len(ordinary[start][1])
                start += 1
            if count == 0 or (count < 15 and start == len(ordinary)):
                break
            used = 0
            boundary = ordinary[start - 1][0]
        if before > start:
            anchors[name] = boundary
            used += size
        elif before == start:
            # Already at the insertion point. Later groups follow it.
            boundary = name
    encoded = dict(order=FORMAT, source=source, registry=registry_hints.REVISION, anchors=anchors)
    raw = json.dumps(encoded, sort_keys=True, separators=(",", ":")).encode()
    require(len(raw) <= LIMIT, "oversized discovery order")
    return raw


def restore(raw, expected, source):
    require(len(raw) <= LIMIT and digest(raw) == expected, "ordering digest mismatch")
    obj = decode(raw)
    # A registry pin update must not invalidate an earlier sweep.
    require(isinstance(obj, dict) and set(obj) == {"source", "registry", "anchors", "order"}
            and obj["source"] == source and obj["order"] == FORMAT
            and isinstance(obj["registry"], str) and re.fullmatch("[0-9a-f]{40}", obj["registry"]),
            "different release or order version")
    anchors = obj["anchors"]
    require(isinstance(anchors, dict) and len(anchors) <= 2048
            and all(isinstance(name, str) and TOKEN.fullmatch(name) and "." not in name
                    for pair in anchors.items() for name in pair)
            and anchors.keys().isdisjoint(anchors.values())
            and all(count <= 2 for count in Counter(anchors.values()).values()),
            "invalid scheduling anchors")
    return anchors


def load(root, saved, source):
    paths = list(root.glob("order-*.json"))
    require(len(paths) <= 1, "ambiguous discovery order")
    if not paths:
        require(saved is None or "order_sha256" not in saved, "missing discovery order")
        return None
    path, = paths
    raw = read(path, LIMIT)
    expected = digest(raw)
    require(path.name == f"order-{expected}.json" and (saved is None or saved.get("order_sha256") == expected),
            "pinned discovery order changed")
    restore(raw, expected, source)
    return raw, expected


def rank(anchors, key):
    bucket, attr, system = key
    anchor = anchors.get(attr) if anchors else None
    if anchor is not None:
        return bucket_for(anchor), anchor, 1, attr, system
    return bucket, attr, 0, attr, system


def ordered(queue, anchors, after=None):
    # queue comes from the existing verified pending(..., after=None, shard=None).
    # Recompute eligibility on every snapshot. Only ordering stays constant.
    pos = rank(anchors, after) if after else None
    return sorted((k for k in queue if pos is None or rank(anchors, k) > pos), key=lambda k: rank(anchors, k))


def pages(queue, anchors, limit=20):
    require(2 <= limit <= 20, "scheduled page size")
    page = []
    preferred = 0
    for attr, jobs in groups(queue):
        extra = len(jobs) if attr in anchors else 0
        if len(page) + len(jobs) > limit or preferred + extra > 4:
            yield page
            page = []
            preferred = 0
        preferred += extra
        page.extend(jobs)
    if page:
        yield page
