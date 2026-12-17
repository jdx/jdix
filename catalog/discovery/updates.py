"""Propose reviewed Nix version updates from independently pinned captures."""

import argparse
from collections import defaultdict
import json
from pathlib import Path
import re
from urllib.parse import unquote

from catalog.discovery.capture import Capture, Missing, decode, digest, read
from catalog.discovery.discover import (
    GITHUB, NIXPKGS, SYSTEMS, release_tag_observation, release_tag_segment, release_time, require, validate_shape,
)
from catalog.discovery.release import BASE, RELEASE
from catalog.rows import resolution
from tools.native_batches import CHECKER_PROGRAMS, candidates, checked


FLAKE_REV = re.compile(r"[0-9a-f]{40}")
GITHUB_REPO = re.compile(r"https://github\.com/([a-zA-Z0-9-]+/[a-zA-Z0-9_.-]+)/?")
GITHUB_CHANGELOG = re.compile(r"https://github\.com/([a-zA-Z0-9-]+/[a-zA-Z0-9_.-]+)/releases/tag/([^/?#]+)")


class Snapshot:
    def __init__(self, tree, sha256):
        self.digest = sha256
        manifest = checked(tree / "manifest.json", sha256)
        require(
            manifest["approved"] is False and manifest["format"] == "mise-pkg-candidates-v1",
            "expected an unapproved candidate snapshot",
        )
        self.source = manifest["source"]
        self.revision = self.source["revision"]
        release = self.source["release"]
        name = release.removeprefix(BASE)
        require(
            release == BASE + name and RELEASE.fullmatch(name) and name.endswith("." + self.revision[:12])
            and FLAKE_REV.fullmatch(self.revision) and FLAKE_REV.fullmatch(self.source["tree"])
            and type(self.source["evaluation"]) is int and self.source["evaluation"] > 0,
            "invalid candidate release identity",
        )
        files = manifest["files"]
        inventory = checked(tree / "inventory.json", files["inventory.json"])
        self.hints = {row["attr"]: row for row in inventory}
        require(len(self.hints) == len(inventory), "duplicate inventory attribute")
        self.rows = {}
        for system in sorted(SYSTEMS):
            for record in candidates(tree, sha256, system):
                pin = record["resolution"]
                require(pin["flake"] == dict(NIXPKGS, rev=self.revision), "candidate outside snapshot revision")
                self.rows[pin["attr"], system] = record


class Evidence:
    def __init__(self, root, expected):
        self.capture = Capture(root, required=True)
        require(self.capture.ledger == expected, "update evidence ledger digest mismatch")
        self.pending = {}
        self.decoded = {}

    def github(self, name, path):
        url = f"https://{GITHUB}{path}"
        if name not in self.decoded:
            try:
                self.decoded[name] = decode(self.capture.get(name, url, 512 << 10))
            except Missing as error:
                if str(error) in {"uncaptured", "http_404"}:
                    self.pending[name] = url
                raise
        return self.decoded[name]


def approved_groups(rows):
    require(isinstance(rows, list) and rows, "expected a nonempty approved array")
    groups, keys = defaultdict(list), set()
    for index, item in enumerate(rows):
        row = resolution(item)
        validate_shape(row)
        group = row["tool"], row["system"]
        key = (*group, row["attr"], row["version"], row["output"])
        require(key not in keys, "duplicate approved resolution")
        keys.add(key)
        groups[group].append((index, row))
    for pins in groups.values():
        preferred = [item for item in pins if "preferred" in rows[item[0]]]
        require(len(preferred) == 1 or len(pins) == 1, "expected one preferred approved row per tool and system")
        yield (preferred or pins)[0], {row["version"] for _, row in pins}


def github_project(hint):
    homepage = hint.get("homepage")
    match = GITHUB_REPO.fullmatch(homepage) if isinstance(homepage, str) else None
    if match is None:
        changelog = hint.get("changelog")
        match = GITHUB_CHANGELOG.fullmatch(changelog) if isinstance(changelog, str) else None
        if match is None:
            return None
        version = hint["version"]
        tags = (version, f"v{version}", f"{hint['attr']}-{version}")
        try:
            tag = unquote(match[2], errors="strict")
        except UnicodeDecodeError:
            return None
        if tag not in tags:
            return None
    repo = match[1].lower().removesuffix(".git")
    return repo if repo.split("/")[1] not in {"", ".", ".."} else None


def previous_pin(snapshots, row):
    require(snapshots, "approved revision has no pinned previous snapshot")
    attr, system, tool = row["attr"], row["system"], row["tool"]
    authorities = set()
    for snapshot in snapshots:
        record = snapshot.rows.get((attr, system))
        if record is not None and dict(record["resolution"], tool=tool) == row:
            authorities.add((snapshot.source["evaluation"], github_project(snapshot.hints[attr]), record["program"]))
    require(authorities, "previous snapshot does not reproduce the approved pin")
    require(len(authorities) == 1, "conflicting identities for the approved pin")
    return next(iter(authorities))


def verify_update(evidence, repo, before, after, snapshot):
    earlier, later = before["flake"]["rev"], snapshot.revision
    comparison = evidence.github(
        f"ancestry/{earlier}...{later}.json",
        f"/repos/NixOS/nixpkgs/compare/{earlier}...{later}?page=2&per_page=1",
    )
    require(
        comparison["status"] == "ahead" and comparison["base_commit"]["sha"] == earlier
        and comparison["merge_base_commit"]["sha"] == earlier,
        "nixpkgs release does not descend from approved revision",
    )
    base = f"/repos/{repo}/releases"
    latest = evidence.github(f"releases/{repo}/latest.json", base + "/latest")
    tag = latest["tag_name"]
    prefixes = ("", "v", before["attr"] + "-")
    prefix = next((value for value in prefixes if tag == value + after["version"]), None)
    require(prefix is not None, "channel version is not the latest stable upstream tag")
    old_tag = prefix + before["version"]
    encoded = release_tag_segment(old_tag)
    earlier_release = evidence.github(release_tag_observation(repo, old_tag), f"{base}/tags/{encoded}")
    require(earlier_release["tag_name"] == old_tag, "approved upstream tag mismatch")
    require(release_time(latest) > release_time(earlier_release), "upstream release is not newer")
    return dict(repository=repo, from_tag=old_tag, to_tag=tag, published_at=latest["published_at"])


def propose(rows, previous, current, evidence):
    changes, withheld, jobs = [], [], set()
    proposed = rows.copy()
    for (index, row), versions in approved_groups(rows):
        tool, attr, system, output = (row[field] for field in ("tool", "attr", "system", "output"))
        identity = dict(tool=tool, attr=attr, system=system)
        try:
            revision = row["flake"].get("rev")
            require(row["flake"] == dict(NIXPKGS, rev=revision), "approved pin is outside nixpkgs")
            evaluation, repo, previous_program = previous_pin(previous.get(revision), row)
            require(current.source["evaluation"] > evaluation, "candidate evaluation did not advance")
            hint = current.hints.get(attr)
            require(hint is not None and system in hint["systems"], "attribute and platform outside candidate inventory")
            if hint["version"] == row["version"]:
                continue
            require(hint["version"] not in versions, "candidate version already approved")
            program = CHECKER_PROGRAMS.get(tool, tool)
            require(hint["output"] == output, "package output changed")
            require(hint["program"] == previous_program == program, "package executable changed")
            require(repo and repo == github_project(hint), "missing or changed upstream repository")
            later = current.rows.get((attr, system))
            if later is None:
                jobs.add(f"{attr}.{system}")
                raise Missing("candidate build or signed closure missing")
            pin = dict(later["resolution"], tool=tool)
            require(
                pin["version"] == hint["version"] and pin["output"] == output
                and later["program"] == program and pin["store_path"] in hint["paths"],
                "candidate does not match the release package",
            )
            proof = verify_update(evidence, repo, row, pin, current)
        except (Missing, KeyError, TypeError, ValueError) as error:
            withheld.append(dict(identity, reason=str(error)))
            continue
        proposed[index] = row
        proposed.append(dict(preferred=pin))
        changes.append(dict(identity, previous=row, preferred=pin, upstream=proof))
    return proposed, dict(updated=changes, withheld=withheld, jobs_needed=sorted(jobs), evidence_needed=evidence.pending)


def run(dest, approved, approved_sha, previous, current, evidence):
    raw = read(Path(approved), 16 << 20)
    require(digest(raw) == approved_sha, "approved rows digest mismatch")
    before = [Snapshot(Path(tree), sha256) for tree, sha256 in previous]
    by_revision = defaultdict(list)
    for snapshot in before:
        by_revision[snapshot.revision].append(snapshot)
    for same_revision in by_revision.values():
        require(all(snapshot.source == same_revision[0].source for snapshot in same_revision),
                "conflicting release identities for one previous revision")
    after = Snapshot(Path(current[0]), current[1])
    proof = Evidence(Path(evidence[0]), evidence[1])
    rows, report = propose(decode(raw), by_revision, after, proof)
    report.update(
        approved=False, baseline_sha256=approved_sha, candidate_release=after.source,
        candidate_manifest_sha256=after.digest, evidence_sha256=proof.capture.ledger,
        previous_manifests={revision: sorted({entry.digest for entry in entries}) for revision, entries in by_revision.items()},
    )
    dest.mkdir(mode=0o700)
    (dest / "proposed.json").write_text(json.dumps(rows, indent=2) + "\n")
    (dest / "report.json").write_text(json.dumps(report, indent=2, sort_keys=True) + "\n")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("destination", type=Path)
    parser.add_argument("--approved", nargs=2, metavar=("ROWS", "SHA256"), required=True)
    parser.add_argument("--previous", nargs=2, metavar=("TREE", "SHA256"), action="append", required=True)
    parser.add_argument("--current", nargs=2, metavar=("TREE", "SHA256"), required=True)
    parser.add_argument("--evidence", nargs=2, metavar=("CAPTURE", "SHA256"), required=True)
    args = parser.parse_args()
    try:
        run(args.destination, *args.approved, args.previous, args.current, args.evidence)
    except (KeyError, OSError, RuntimeError, TypeError, ValueError) as error:
        parser.exit(1, f"{parser.prog}: {error}\n")


if __name__ == "__main__":
    main()
