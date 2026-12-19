"""Choose which approved rows a pull request's native install check covers.

Main builds check every row. A pull request that leaves the install code
alone checks only the rows its review descriptor adds or changes, plus a
small fixed sample on each system, so a broken host still fails the check.
"""

from hashlib import sha256
import json
import platform
import sys

# Rows per system that every partial check installs.
SAMPLE = 3


def _key(row):
    return json.dumps(row, sort_keys=True, separators=(",", ":"))


def changed(head, base):
    """Rows in head that base does not have, in head order."""
    old = {_key(row) for row in base}
    return [row for row in head if _key(row) not in old]


def sample(rows, size=SAMPLE):
    """A deterministic sample of each system's rows.

    Ranking by a hash of the store path keeps a row's place when others are
    added or removed, so the sample changes only when the catalog does.
    """
    systems = {}
    for row in rows:
        systems.setdefault(row["system"], []).append(row)
    chosen = set()
    for group in systems.values():
        group.sort(key=lambda row: sha256(row["store_path"].encode()).hexdigest())
        chosen.update(_key(row) for row in group[:size])
    return [row for row in rows if _key(row) in chosen]


def partial(head, base):
    """The changed rows and the sample, without duplicates, in head order."""
    keep = {_key(row) for row in changed(head, base)}
    keep.update(_key(row) for row in sample(head))
    return [row for row in head if _key(row) in keep]


def owned(head, chosen, index, count):
    """The chosen rows that part `index` of `count` of head owns.

    Every job assigns ownership from the same full list, so the parts still
    cover every chosen row when jobs disagree about what to choose, as when
    one cannot read the base rows and falls back to all of them.
    """
    keep = {_key(row) for row in chosen}
    return [row for row in shard(head, index, count) if _key(row) in keep]


def host_system():
    """This machine's Nix system, or None where the check does not run."""
    return {("Linux", "x86_64"): "x86_64-linux",
            ("Darwin", "arm64"): "aarch64-darwin"}.get((platform.system(), platform.machine()))


def shard(rows, index, count):
    """Part `index` of `count` of each system's rows, as contiguous runs.

    Neighbouring rows are often versions of one tool that share a closure,
    so each part keeps them together. Every row lands in exactly one part.
    """
    systems = {}
    for position, row in enumerate(rows):
        systems.setdefault(row["system"], []).append(position)
    keep = set()
    for positions in systems.values():
        size = len(positions)
        keep.update(positions[size * index // count:size * (index + 1) // count])
    return [row for position, row in enumerate(rows) if position in keep]


def main(argv):
    if len(argv) != 2 or argv[0] != "host-rows":
        sys.exit("usage: python3 -m catalog.select host-rows ROWS")
    host = host_system()
    # Never report an empty part on a host the check does not support,
    # such as Python running under Rosetta on an Apple Silicon Mac.
    if host is None:
        sys.exit(f"unsupported catalog check host: {platform.system()} {platform.machine()}")
    with open(argv[1]) as file:
        print(sum(row["system"] == host for row in json.load(file)))


if __name__ == "__main__":
    main(sys.argv[1:])
