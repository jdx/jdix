"""Check again, from public sources only, that a listed proposal may merge itself.

The jobs that installed the listed packages could be compromised by one of
them, so nothing they wrote counts here. This job installs nothing. It reads
the proposed rows by digest, and works out from the live nixpkgs release,
Hydra and the binary cache that every new row is what they say today. Any "no"
fails the job, and then nothing merges: the pull request waits for a person.
"""

import base64
from datetime import datetime, timedelta, timezone
import json
import os
from pathlib import Path
import re
import subprocess
import sys
from tempfile import TemporaryDirectory
import time

from catalog import rows
from catalog.discovery import candidates, collect, listed
from catalog.discovery.discover import SYSTEMS, require
from catalog.discovery.release import RELEASE, package_hint, packages, release_inputs, store_paths
from catalog.journal import github
from catalog.refresh import BUILDKITE, FREE, ROOT, cli_crates
from tools.native_batches import CHECKER_PROGRAMS

# An older release can hold versions with holes that are fixed by now.
MAX_AGE = timedelta(days=30)
# How long to wait for Buildkite.
WAIT = 20 * 60


def history(now, main):
    """The review descriptors that main had in the last day, oldest first,
    starting with the one from before that."""
    since = (now - timedelta(days=1)).strftime("%Y-%m-%dT%H:%M:%SZ")
    path = f"commits?sha={main}&path=catalog/review.json"
    old, recent = github(f"{path}&until={since}&per_page=1"), github(f"{path}&since={since}&per_page=100")
    commits = [commit["sha"] for commit in recent + old]
    require(len(old) == 1 and len(recent) < 100 and all(re.fullmatch("[0-9a-f]{40}", sha) for sha in commits),
            "cannot read the catalog's history of the last day")
    reviews = [base64.b64decode(github(f"contents/catalog/review.json?ref={sha}")["content"]) for sha in commits]
    require(reviews[0] == rows.REVIEW.read_bytes(), "the catalog's history is incomplete")
    return reviews[::-1]


def limited(wanted, now, main, store):
    """Require that the daily maximum has room. Every tool counts that came in
    during the last day, also by hand, and also if it left again."""
    came, before = set(wanted), None
    review = store / "review.json"
    for content in history(now, main):
        review.write_bytes(content)
        after = rows.tools(review, store)
        came |= after - (after if before is None else before)
        before = after
    require(len(came) <= listed.MAX_TOOLS,
            f"{len(came)} new tools in 24 hours exceed the maximum of {listed.MAX_TOOLS}")


def only_rows(head, review):
    """Require that the commit that gets merged changes nothing but these rows.

    So its Buildkite result comes from the steps and the code that main has.
    """
    require(re.fullmatch("[0-9a-f]{40}", head), "invalid proposal commit")
    files = [(file["filename"], file["status"]) for file in github(f"compare/main...{head}")["files"]]
    require(files == [("catalog/review.json", "modified")], "it changes other files than the approved rows")
    content = base64.b64decode(github(f"contents/catalog/review.json?ref={head}")["content"])
    require(json.loads(content) == json.loads(review), "its rows are not the ones that were checked")


def passed(head, wait=WAIT):
    """Wait for Buildkite's final check on exactly this commit."""
    deadline = time.monotonic() + wait
    while True:
        runs = github(f"commits/{head}/check-runs?check_name=final&filter=latest")["check_runs"]
        conclusions = [run["conclusion"] for run in runs
                       if run["head_sha"] == head and run["app"]["id"] == BUILDKITE and run["name"] == "final"]
        require(conclusions in (["success"], [], [None]), "Buildkite did not pass")
        remaining = deadline - time.monotonic()
        require(remaining > 0, "Buildkite did not finish in time")
        if conclusions == ["success"]:
            return
        time.sleep(min(30, remaining))


def rederive(root, release, wanted, now):
    """The pins that a fresh look at the release gives for these tools."""
    require(RELEASE.fullmatch(release), "invalid nixpkgs release")
    with collect.private_capture(root):
        collect.initialize(root, release)
        inputs = root / "inputs"
        listed.aged(inputs, now.timestamp(), oldest=MAX_AGE.total_seconds())
        pins = []
        for tool in wanted:
            jobs = [f"{tool}.{system}" for system in sorted(SYSTEMS)]
            results = collect.collect(root, jobs, collect.MAX_NARINFO)
            require(set(results.values()) == {"signed_closure"}, f"{tool} is not signed on both platforms: {results}")
        source, members, blobs, _ = release_inputs(inputs)
        names, paths = packages(blobs["packages.json.br"]), store_paths(blobs["store-paths.xz"])
        builds = collect.Capture(root / "hydra")
        for tool in wanted:
            hint = package_hint(tool, names[tool], paths)
            require(hint["program"] == CHECKER_PROGRAMS.get(tool, tool), f"{tool} has a program with another name")
            for system in sorted(SYSTEMS):
                build, _ = candidates.build_evidence(builds, f"{tool}.{system}", source["evaluation"])
                pins.append(candidates.resolve(hint, system, build, source, members))
    return pins


def check(cli, bundle, release, wanted, now, main):
    # Rust verifies the whole proposed tree. Its objects then stay in `bundle`.
    proposed = json.loads(rows.approved(cli, bundle / "review.json", bundle))
    with TemporaryDirectory() as temp:
        store = Path(temp)
        require(rows.additions(rows.REVIEW, bundle, store, wanted), "it changes more than the listed new tools")
        limited(wanted, now, main, store)
        fresh = rederive(store / "capture", release, wanted, now)
    new = [rows.resolution(row) for row in proposed if rows.resolution(row)["tool"] in wanted]

    def order(row):
        return row["tool"], row["system"]

    require(sorted(new, key=order) == sorted(fresh, key=order), "a proposed row differs from the nixpkgs release")


def main(cli):
    wanted = listed.names(os.environ["TOOLS"])
    only_rows(os.environ["HEAD"], os.environ["REVIEW"])
    main = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
    with TemporaryDirectory() as temp:
        bundle = Path(temp)
        (bundle / "review.json").write_text(os.environ["REVIEW"])
        check(cli, bundle, os.environ["RELEASE"], wanted, datetime.now(timezone.utc), main)
    passed(os.environ["HEAD"])
    with open(os.environ["GITHUB_OUTPUT"], "a") as stream:
        # The merge job has no checkout. It compares main with this commit again.
        print(f"checked={main}", file=stream)
        print("unrelated=" + json.dumps(dict(free=FREE, fixed=sorted(cli_crates()))), file=stream)
    print("These rows may merge once both fresh installations pass:", " ".join(wanted))


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit("usage: python3 -m catalog.merge CLI")
    os.umask(0o077)
    try:
        main(Path(sys.argv[1]).resolve())
    except ValueError as error:
        message = f"This pull request waits for a person: {error}"
        if summary := os.environ.get("GITHUB_STEP_SUMMARY"):
            with open(summary, "a") as stream:
                print(message, file=stream)
        sys.exit(message)
