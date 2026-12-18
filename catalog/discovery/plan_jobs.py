"""Plan bounded public job collection for unapproved Nix tools and platforms."""

import argparse
from collections import defaultdict
from itertools import islice
import json
from pathlib import Path
import re

from catalog.discovery import registry_hints, schedule
from catalog.discovery.candidates import approved_rows
from catalog.discovery.collect import MAX_JOBS
from catalog.discovery.discover import SYSTEMS, require
from catalog.discovery.release import BASE, RELEASE, TOKEN
from catalog.discovery.schedule import bucket_for
from tools.native_batches import CHECKER_PROGRAMS, checked


REVISION = re.compile(r"[a-f0-9]{40}")
BUCKET = re.compile(r"[a-f0-9]{2}")
SHARD = re.compile(r"shards/([^/]+)/([a-f0-9]{2})\.json")
PENDING = {"uncaptured", "http_404"}


def cursor(value, context, shard):
    source, scope, position = value.split(":")
    require(source == context, "job cursor belongs to a different release or approval baseline")
    require(scope == (shard or "all"), "job cursor belongs to a different shard scope")
    return order_key(position, shard)


def order_key(position, shard):
    bucket, attr, system = position.split("/")
    require(
        TOKEN.fullmatch(attr) and "." not in attr and bucket == bucket_for(attr)
        and (shard is None or bucket == shard) and system in SYSTEMS,
        "invalid job cursor",
    )
    return bucket, attr, system


def pending(tree, files, approved, occupied, after, shard):
    groups = defaultdict(list)
    for name in files:
        if name.startswith("shards/"):
            match = SHARD.fullmatch(name)
            require(match and match[1] in SYSTEMS, "invalid candidate shard path")
            groups[match[2]].append((match[1], name))

    known = {attr for attr, _ in approved}
    for bucket, files_in_bucket in sorted(groups.items()):
        if (shard is not None and bucket != shard) or (after is not None and bucket < after[0]):
            continue
        queued = []
        for system, name in files_in_bucket:
            rows = checked(tree / name, files[name], limit=4 << 20)
            require(isinstance(rows, list), "expected a candidate shard array")
            previous = ""
            for row in rows:
                attr = row["attr"]
                require(
                    TOKEN.fullmatch(attr) and "." not in attr and attr > previous
                    and row["system"] == system and bucket_for(attr) == bucket,
                    "inconsistent candidate shard row",
                )
                previous = attr
                key = bucket, attr, system
                if (
                    (after is None or key > after)
                    and row["stage"] in {"job", "cache", "closure"} and row["reason"] in PENDING
                    and (attr, system) not in approved and (attr not in occupied or attr in known)
                    and row["program"] == CHECKER_PROGRAMS.get(attr, attr)
                ):
                    queued.append(key)
        yield from sorted(queued)


def seed(tree, manifest_sha256, approvals, approved_sha256, source):
    manifest = checked(tree / "manifest.json", manifest_sha256, limit=16 << 20)
    require(manifest["source"] == source and manifest["inputs"]["approved_sha256"] == approved_sha256
            and manifest["approved"] is False, "unexpected discovery seed")
    files = manifest["files"]
    inventory = checked(tree / "inventory.json", files["inventory.json"], limit=32 << 20)
    preferred = registry_hints.matches(registry_hints.optional_registry(), {row["attr"]: row for row in inventory})
    approved, occupied = approved_rows(approvals, approved_sha256)
    return schedule.freeze(source, pending(tree, files, approved, occupied, None, None), preferred)


def plan(tree, manifest_sha256, approvals, approved_sha256, *, shard=None, after=None, limit=MAX_JOBS,
         start_after=None, anchors=None):
    require(0 < limit <= MAX_JOBS, f"job limit must be between 1 and {MAX_JOBS}")
    require(shard is None or BUCKET.fullmatch(shard), "expected a two-digit hexadecimal shard")
    manifest = checked(tree / "manifest.json", manifest_sha256, limit=16 << 20)
    require(
        manifest["format"] == "mise-pkg-candidates-v1" and manifest["approved"] is False
        and manifest["inputs"]["approved_sha256"] == approved_sha256,
        "expected an unapproved candidate tree for these approved rows",
    )
    source = manifest["source"]
    revision = source["revision"]
    release = source["release"]
    name = release.removeprefix(BASE)
    require(
        REVISION.fullmatch(revision) and release == BASE + name and RELEASE.fullmatch(name)
        and name.endswith("." + revision[:12]) and type(source["evaluation"]) is int
        and source["evaluation"] > 0 and REVISION.fullmatch(source["tree"]),
        "invalid candidate release identity",
    )
    context = f"{revision}/{source['evaluation']}/{approved_sha256}"
    position = cursor(after, context, shard) if after is not None else None
    if start_after is not None:
        require(position is None, "cannot combine a scheduling boundary with a job cursor")
        position = order_key(start_after, shard)
    approved, occupied = approved_rows(approvals, approved_sha256)
    if anchors is None:
        page = list(islice(pending(tree, manifest["files"], approved, occupied, position, shard), limit + 1))
        batch = page[:limit]
        more = len(page) > limit
    else:
        require(shard is None and limit == 20, "only scheduled whole-queue pages support preferred order")
        stream = pending(tree, manifest["files"], approved, occupied, None, None)
        ordered = schedule.ordered(stream, anchors, position)
        batch = next(schedule.pages(ordered, anchors, limit), [])
        more = len(ordered) > len(batch)
    next_cursor = f"{context}:{shard or 'all'}:{'/'.join(batch[-1])}" if more else None
    return dict(
        approved=False, source=source, candidate_manifest_sha256=manifest_sha256,
        baseline_sha256=approved_sha256, jobs=[f"{attr}.{system}" for _, attr, system in batch],
        next_cursor=next_cursor,
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tree", type=Path)
    parser.add_argument("manifest_sha256")
    parser.add_argument("--approved", nargs=2, metavar=("ROWS", "SHA256"), required=True)
    parser.add_argument("--shard")
    parser.add_argument("--after")
    parser.add_argument("--limit", type=int, default=MAX_JOBS)
    args = parser.parse_args()
    try:
        approvals, sha256 = args.approved
        result = plan(args.tree, args.manifest_sha256, Path(approvals), sha256,
                      shard=args.shard, after=args.after, limit=args.limit)
    except (KeyError, OSError, TypeError, ValueError) as error:
        parser.exit(1, f"{parser.prog}: {error}\n")
    print(json.dumps(result, sort_keys=True))


if __name__ == "__main__":
    main()
