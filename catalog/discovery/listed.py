"""Collect exactly the listed tools for one paired verification and proposal.

The sweep reaches a new tool in its own time. A maintainer can instead name
tools in a dispatch of nix-propose.yml. This module copies the newest
discovery checkpoint, collects the missing signed metadata of those tools and
writes a checkpoint of its own. The sweep never reads it. A list succeeds as a
whole: any name that is unknown, held, approved already or not a complete
candidate on both platforms stops the run and is reported.
"""

from datetime import datetime
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import time

from catalog.discovery import candidates, collect, daily_scan, native_pages, native_plan, scheduled
from catalog.discovery.capture import Missing, decode, read
from catalog.discovery.discover import SYSTEMS, require
from catalog.discovery.release import BASE, RELEASE

NAME = re.compile(r"[A-Za-z0-9][A-Za-z0-9_+-]{0,63}")
# The most new tools in one list, and in any 24 hours without a person. When
# this may go up is in catalog/README.md, "How many tools a day".
MAX_TOOLS = 25
# Leave nixpkgs time to notice and revert a bad change before we follow it.
MIN_AGE = 3 * 86400


def names(text):
    """The tools of a dispatch input, separated by spaces, commas or newlines."""
    require(len(text) <= MAX_TOOLS * 66, "the list of tools is too long")
    tools = [name for name in re.split(r"[ ,\r\n]+", text) if name]
    require(tools, "the list of tools is empty")
    for name in tools:
        require(NAME.fullmatch(name), f"not a plain nixpkgs attribute: {name!a}")
    require(len(tools) == len(set(tools)), "the list names a tool twice")
    require(len(tools) <= MAX_TOOLS, f"list at most {MAX_TOOLS} tools")
    return sorted(tools)


def aged(inputs, now, oldest=None):
    """Require that the pinned nixpkgs commit is old enough for new tools, and not older than `oldest` seconds."""
    commit = decode(read(inputs / "commit.json", 128 << 10))
    made = datetime.fromisoformat(commit["committer"]["date"].replace("Z", "+00:00")).timestamp()
    ready = time.strftime("%Y-%m-%d %H:%M UTC", time.gmtime(made + MIN_AGE))
    require(made + MIN_AGE <= now, f"the nixpkgs release is less than {MIN_AGE // 86400} days old; try again after {ready}")
    require(oldest is None or now <= made + oldest, f"the nixpkgs release is {int(now - made) // 86400} days old, and new "
            f"tools need one of at most {int(oldest or 0) // 86400} days; if there is no newer one, the channel is stuck")


def refuse(problems):
    lines = "".join(f"\n  {tool}: {why}" for tool, why in sorted(problems.items()))
    require(not problems, f"nothing was proposed, because these tools can't be:{lines}")


def newest():
    """The newest discovery run that still has its checkpoint."""
    runs = scheduled.api("workflows/nix-discovery.yml/runs?branch=main&status=success&per_page=30")["workflow_runs"]
    for run in sorted(runs, key=lambda run: run["run_number"], reverse=True):
        if run["run_attempt"] != 1:
            continue
        items = scheduled.api(f"runs/{run['id']}/artifacts")["artifacts"]
        if any(item["name"] == f"discovery-{run['id']}" and item["expired"] is False for item in items):
            return run["id"]
    raise ValueError("no discovery run with a checkpoint; dispatch the discovery workflow first")


def adopt(source, root):
    """Keep only the release capture and verified baselines of a checkpoint."""
    result = decode(read(source / "checkpoint.json", daily_scan.STATE_LIMIT))["result"]
    release = result["source"]["release"].removeprefix(BASE)
    require(RELEASE.fullmatch(release), "invalid discovery release")
    workspace = root / "workspace"
    (workspace / release).mkdir(mode=0o700, parents=True)
    os.replace(source / "workspace" / release / "capture", workspace / release / "capture")
    if (source / "workspace" / "baselines").exists():
        os.replace(source / "workspace" / "baselines", workspace / "baselines")
    return result["source"], workspace / release / "capture"


def gather(root, source, capture, cli, tools, now):
    """Collect both platforms of every tool and write this run's checkpoint."""
    workspace = root / "workspace"
    aged(capture / "inputs", now)
    problems = {}
    with daily_scan.private_capture(workspace):
        approval, sha256 = daily_scan.reviewed_baseline(cli, workspace)
        _, occupied = candidates.approved_rows(approval, sha256)
        for tool in tools:
            jobs = [f"{tool}.{system}" for system in sorted(SYSTEMS)]
            if tool in occupied:
                problems[tool] = "already in the index"
                continue
            try:
                # Three closures of at most 48 objects always fit this budget.
                results = collect.collect(capture, jobs, collect.MAX_NARINFO, expected_source=source)
            except (KeyError, TypeError, ValueError, Missing) as error:
                problems[tool] = str(error)
                continue
            failed = {job: result for job, result in results.items() if result != "signed_closure"}
            if failed:
                problems[tool] = ", ".join(f"{job} {result}" for job, result in sorted(failed.items()))
        refuse(problems)
        report = root / "report"
        report.mkdir(mode=0o700)
        manifest = daily_scan.snapshot(capture, report / "candidates", approval, sha256)
    jobs = {f"{tool}.{system}" for tool in tools for system in SYSTEMS}
    offered = set()
    for system, _, groups, _ in native_pages.eligible_pages(report / "candidates", manifest, jobs):
        offered.update(f"{row['resolution']['attr']}.{system}" for group in groups for row in group)
    refuse({job: "the install check can't take it: too large, or its program has another name"
            for job in jobs - offered})
    result = dict(source=source, approved=False, approval_sha256=sha256, candidate_manifest_sha256=manifest, listed=True)
    shutil.rmtree(report)
    daily_scan.document(root / "checkpoint.json",
                        dict(result=result, files=scheduled.inventory(root), signed_jobs=sorted(jobs)))


def licences(blob, attrs):
    """Licences and maintainers from the release's package list, for the review sheet."""
    script = (
        "const all=JSON.parse(require('node:zlib').brotliDecompressSync(require('node:fs').readFileSync(0),"
        "{maxOutputLength:536870912})).packages;const out={};"
        "for(const a of JSON.parse(process.argv[1])){const m=all[a].meta;"
        "out[a]={licences:[m.license??[]].flat().map(l=>typeof l==='string'?l:l.spdxId??l.fullName??'unknown'),"
        "maintainers:(m.maintainers??[]).length}}process.stdout.write(JSON.stringify(out))"
    )
    return json.loads(subprocess.check_output(
        ["node", "-e", script, json.dumps(sorted(attrs))], input=blob,
        env={"PATH": os.environ.get("PATH", os.defpath)}, timeout=90,
    ))


def main(root, cli):
    tools = names(os.environ["TOOLS"])
    scheduled.own_run()
    print("Listed tools:", " ".join(tools), flush=True)
    root.mkdir(mode=0o700)
    download = root.with_name(root.name + "-source")
    native_plan.fetch(newest(), download)
    source, capture = adopt(download, root)
    shutil.rmtree(download)
    gather(root, source, capture, cli, tools, time.time())


if __name__ == "__main__":
    os.umask(0o077)
    try:
        if sys.argv[1:] == ["check"]:
            names(os.environ["TOOLS"])
            scheduled.own_run()
        elif len(sys.argv) == 4 and sys.argv[1] == "collect":
            main(Path(sys.argv[2]), Path(sys.argv[3]).resolve())
        else:
            sys.exit("usage: listed check | listed collect ROOT CLI")
    except ValueError as error:
        sys.exit(f"error: {error}")
