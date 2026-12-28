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
            ("Linux", "aarch64"): "aarch64-linux",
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


def left_out(rows, failed):
    """The failed rows that a publisher leaves out, each with its reason.

    `failed` lists {"row": ..., "reason": ...}. A tool goes with all of its
    rows on that system. Otherwise an older version could take the place of
    the one that readers should get. More than 1% of the rows stops
    publishing: then something other than a single tool is wrong.
    """
    if not failed:
        return []
    known = {_key(row) for row in rows}
    reasons, tools = {}, {}
    for entry in failed:
        row, reason = entry["row"], entry["reason"]
        if _key(row) not in known or not isinstance(reason, str):
            raise ValueError("a failed row is not an approved row")
        reasons.setdefault(_key(row), reason)
        tools.setdefault((row["tool"], row["system"]), f"{row['version']} is left out")
    out = [
        {"row": row, "reason": reasons.get(_key(row), tools[row["tool"], row["system"]])}
        for row in rows if (row["tool"], row["system"]) in tools
    ]
    if len(out) * 100 > len(rows):
        names = ", ".join(sorted({f"{tool} on {system}" for tool, system in tools})[:20])
        raise ValueError(f"{len(out)} of {len(rows)} rows are unusable, more than 1%: {names}")
    return out


def excusable(head, base, index, count):
    """What a build may excuse in part `index` of `count`: see `outside`.

    Rows that `base` has already passed their checks before. Rows new since
    then must install. The parts share a limit of 1% of all approved rows.
    """
    old = {_key(row) for row in base}
    known = [row for row in shard(head, index, count) if _key(row) in old]
    return {"rows": known, "limit": len(head) // (100 * count)}


def outside(failed, allowed):
    """The failures that a build may excuse, or an error if there are others.

    Only the cache can cause them: it does not deliver a package that an
    earlier build installed. That must not stop unrelated work. Anything
    else can come from jdix itself and has to fail the build.
    """
    known = {_key(row) for row in allowed["rows"]}
    for entry in failed:
        row = entry["row"]
        name = f"{row['tool']} {row['version']} on {row['system']}"
        if entry["outside"] is not True:
            raise ValueError(f"{name} was delivered but does not install")
        if _key(row) not in known:
            raise ValueError(f"{name} is new here and has to install")
    if len(failed) > allowed["limit"]:
        raise ValueError(f"the cache does not deliver {len(failed)} rows, more than {allowed['limit']}")
    return failed


def main(argv):
    if len(argv) == 3 and argv[0] == "outside":
        from catalog import rows

        with open(argv[1]) as failed, open(argv[2]) as allowed:
            entries = outside(json.load(failed), json.load(allowed))
        table, _ = rows.failures("The cache does not deliver some approved packages", entries)
        print(table + "\nThe build passes anyway, because the cause is outside this repository.")
        return
    if len(argv) == 3 and argv[0] == "left-out":
        with open(argv[1]) as rows, open(argv[2]) as failed:
            # One line of ASCII, so that it can be a job's output.
            print(json.dumps(left_out(json.load(rows), json.load(failed))))
        return
    if len(argv) != 2 or argv[0] != "host-rows":
        sys.exit("usage: python3 -m catalog.select host-rows ROWS | left-out ROWS FAILED | outside FAILED EXCUSABLE")
    host = host_system()
    # Never report an empty part on a host the check does not support,
    # such as Python running under Rosetta on an Apple Silicon Mac.
    if host is None:
        sys.exit(f"unsupported catalog check host: {platform.system()} {platform.machine()}")
    from catalog import rows

    with open(argv[1]) as file:
        print(sum(rows.resolution(row)["system"] == host for row in json.load(file)))


if __name__ == "__main__":
    main(sys.argv[1:])
