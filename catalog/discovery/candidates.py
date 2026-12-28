"""Replay public nixpkgs metadata into a private, unapproved candidate tree."""

import argparse
from collections import Counter, defaultdict, deque
import json
from pathlib import Path
import re
import subprocess

from catalog.discovery.capture import Capture, Missing, decode, digest, read
from catalog.discovery.discover import HYDRA, NIXPKGS, STORE, SYSTEMS, cache_record, require, validate_shape
from catalog.discovery.release import package_hint, packages, release_inputs, store_paths
from catalog.rows import resolution


def approved_rows(path, expected):
    raw = read(path, 16 << 20)
    require(digest(raw) == expected, "approved rows digest mismatch")
    rows = decode(raw)
    require(isinstance(rows, list), "approved rows must be an array")
    grouped, keys, tool_names = defaultdict(list), set(), set()
    for item in rows:
        row = resolution(item)
        validate_shape(row)
        pair = row["tool"], row["system"]
        key = (*pair, row["attr"], row["version"], row["output"])
        require(key not in keys, "duplicate approved resolution")
        keys.add(key)
        tool_names.add(row["tool"])
        flake = row["flake"]
        require(
            set(flake) == NIXPKGS.keys() | {"rev"} and all(isinstance(value, str) for value in flake.values()),
            "unexpected approved flake fields",
        )
        if all(flake[field].lower() == value.lower() for field, value in NIXPKGS.items()):
            grouped[row["attr"], row["system"]].append(row)
    return grouped, tool_names


def comparison(pin, approved, known_attrs, tool_names):
    existing = approved.get((pin["attr"], pin["system"]), ())
    same_version = [
        row for row in existing if row["version"] == pin["version"] and row["output"] == pin["output"]
    ]
    if any(
        row["store_path"] == pin["store_path"] and row["flake"]["rev"].lower() == pin["flake"]["rev"]
        for row in same_version
    ):
        return "approved_pin"
    if same_version:
        return "same_version_change"
    if existing:
        return "other_pin"
    if pin["tool"] in tool_names and pin["attr"] not in known_attrs:
        return "tool_name_conflict"
    return "new_platform" if pin["attr"] in known_attrs else "new_tool"


def build_evidence(capture, job, evaluation):
    url = f"https://{HYDRA}/eval/{evaluation}/job/{job}"
    target = capture.get(f"evaluation-jobs/{job}", url, 16384).decode("ascii")
    build_url = rf"https://{re.escape(HYDRA)}/build/([1-9][0-9]{{0,10}})"
    match = re.fullmatch(build_url, target)
    require(match, "invalid build redirect")
    raw = capture.get(f"builds/{match[1]}.json", target, 128 << 10)
    build = decode(raw)
    require(type(build["id"]) is int and build["id"] == int(match[1]), "build ID mismatch")
    return build, dict(job_url=url, build_url=target, build_sha256=digest(raw))


class FailedBuild(ValueError):
    """A terminal Hydra failure. Keep the same reason in offline reports."""


def resolve(hint, system, build, source, members):
    attr, output = hint["attr"], hint["output"]
    require(
        build["job"] == f"{attr}.{system}"
        and build["system"] == system
        and build["project"] == "nixpkgs"
        and build["jobset"] == "unstable",
        "wrong_job",
    )
    require(build["id"] in members and source["evaluation"] in build["jobsetevals"], "different_evaluation")
    require(
        type(build["finished"]) is int and build["finished"] == 1
        and type(build["buildstatus"]) is int and build["buildstatus"] >= 0,
        "unsuccessful_build",
    )
    # A finished build of another name is not this job's failure to retry.
    require(build["nixname"] == hint["name"], "wrong_build_name")
    if build["buildstatus"] != 0:
        raise FailedBuild("unsuccessful_build")
    outputs = build["buildoutputs"]
    require(output in outputs and (output == "bin" or "bin" not in outputs), "wrong_build_output")
    path = outputs[output]["path"]
    require(path in hint["paths"], "output_not_in_release")
    return dict(
        tool=attr, attr=attr, system=system, version=hint["version"], output=output,
        flake=dict(NIXPKGS, rev=source["revision"]), store_path=path,
    )


class Closures:
    def __init__(self, capture):
        self.capture = capture
        self.objects = {}

    def get(self, path):
        if path not in self.objects:
            name = STORE.fullmatch(path)[1] + ".narinfo"

            def checked_record(raw):
                return dict(cache_record(raw.decode("ascii"), path), sha256=digest(raw))

            self.objects[path] = self.capture.get(
                f"narinfo/{name}", "https://cache.nixos.org/" + name, 65536, parse=checked_record,
            )
        return self.objects[path]

    def resolve(self, path):
        queue, objects = deque([path]), {}
        while queue:
            item = queue.popleft()
            if item in objects:
                continue
            record = self.get(item)
            objects[item] = record
            queue.extend(record["references"])
            require(len(objects.keys() | set(queue)) <= 48, "closure_limit")
        return dict(
            paths=sorted(objects),
            nar_bytes=sum(item["nar_bytes"] for item in objects.values()),
            file_bytes=sum(item["file_bytes"] for item in objects.values()),
        )


def candidates(hints, jobs, closures, source, members, approved, tool_names):
    known_attrs = {attr for attr, _ in approved}
    for hint in hints:
        for system in hint["systems"]:
            row = dict(
                attr=hint["attr"], system=system, program=hint["program"],
                priority=hint["priority"], native="untested", stage="job",
            )
            try:
                build, evidence = build_evidence(jobs, f"{hint['attr']}.{system}", source["evaluation"])
                row.update(stage="mapping", build_id=build["id"], evidence=evidence)
                pin = resolve(hint, system, build, source, members)
                row.update(stage="cache", resolution=pin, comparison=comparison(pin, approved, known_attrs, tool_names))
                root = closures.get(pin["store_path"])
                row.update(stage="closure", narinfo_sha256=root["sha256"])
                row.update(stage="signed_closure", closure=closures.resolve(pin["store_path"]))
            except (KeyError, TypeError, ValueError, Missing) as error:
                row["reason"] = str(error)
            yield row


def export(dest, source, inputs, hints, excluded, rows, objects):
    dest.mkdir(mode=0o700)
    files = {}

    def write(name, value):
        data = (json.dumps(value, sort_keys=True, separators=(",", ":")) + "\n").encode()
        path = dest / name
        path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        path.write_bytes(data)
        files[name] = digest(data)

    shards, compare, aliases = defaultdict(list), defaultdict(list), defaultdict(list)
    complete = Counter()
    for row in rows:
        attr, system = row["attr"], row["system"]
        if row["stage"] == "signed_closure":
            complete[attr] += 1
            name = f"rows/{attr}-{system}.json"
            write(name, row["resolution"])
            compare[row["comparison"]].append(name)
            aliases[system, row["resolution"]["store_path"]].append(attr)
        shard = digest(attr.encode())[:2]
        shards[f"shards/{system}/{shard}.json"].append(row)
    for name, records in sorted(shards.items()):
        write(name, sorted(records, key=lambda row: row["attr"]))

    summary = dict(
        attributes=len(hints) + len(excluded), eligible=len(hints),
        eligible_rows=len(rows), signed_rows=sum(complete.values()), signed_tools=len(complete),
        signed_both=sum(count == len(SYSTEMS) for count in complete.values()), signed_objects=len(objects),
        stages=Counter(row["stage"] for row in rows),
        stops=Counter(row["stage"] + "/" + row["reason"] for row in rows if "reason" in row),
        signed_comparison={name: len(paths) for name, paths in compare.items()},
        native_passes=0,
    )
    write("inventory.json", hints)
    write("excluded.json", excluded)
    write("objects.json", objects)
    write("comparison.json", {name: sorted(paths) for name, paths in compare.items()})
    write("aliases.json", [
        dict(system=system, store_path=path, attrs=sorted(attrs))
        for (system, path), attrs in sorted(aliases.items()) if len(attrs) > 1
    ])
    write("metrics.json", summary)
    write("manifest.json", dict(
        format="mise-pkg-candidates-v1", approved=False, source=source, inputs=inputs, files=files,
    ))
    print(json.dumps(summary, indent=2, sort_keys=True))
    print("manifest sha256", files["manifest.json"])


def run(root, dest, approved, expected):
    require(not dest.exists(), "destination exists")
    baseline, tool_names = approved_rows(approved, expected)
    source, members, blobs, ledger = release_inputs(root / "inputs")
    priorities = root / "inputs" / "priority.txt"
    priority_bytes = read(priorities, 1 << 20) if priorities.exists() else b""
    priority = set(priority_bytes.decode().splitlines())
    paths = store_paths(blobs["store-paths.xz"])
    hints, excluded = [], {}
    for attr, package in packages(blobs["packages.json.br"]).items():
        try:
            hints.append(dict(package_hint(attr, package, paths), priority=attr in priority))
        except (KeyError, TypeError, ValueError) as error:
            excluded[attr] = str(error)
    hints.sort(key=lambda hint: (not hint["priority"], -len(hint["systems"]), hint["attr"]))
    jobs = Capture(root / "hydra")
    cache = Capture(root / "evidence")
    closures = Closures(cache)
    rows = list(candidates(hints, jobs, closures, source, members, baseline, tool_names))
    inputs = {
        "approved_sha256": expected, "inputs/sources.jsonl": ledger,
        "inputs/priority.txt": digest(priority_bytes),
        "hydra/sources.jsonl": jobs.ledger, "evidence/sources.jsonl": cache.ledger,
    }
    export(dest, source, inputs, hints, excluded, rows, closures.objects)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("capture", type=Path)
    parser.add_argument("destination", type=Path)
    parser.add_argument("--approved", required=True, type=Path)
    parser.add_argument("--approved-sha256", required=True)
    args = parser.parse_args()
    try:
        run(args.capture, args.destination, args.approved, args.approved_sha256)
    except (KeyError, Missing, OSError, RuntimeError, TypeError, ValueError, subprocess.SubprocessError) as error:
        parser.exit(1, f"{parser.prog}: {error}\n")


if __name__ == "__main__":
    main()
