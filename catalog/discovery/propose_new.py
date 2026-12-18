"""Propose new catalog tools that passed native checks on both platforms.

Input is one successful first-attempt run of the main verification
workflow. Its receipts are unauthenticated observations: they only choose
which candidates enter a proposal. The proposal adds unsigned rows for
review. Buildkite installs every proposed row natively on both platforms
before the PR can merge, and the publisher signs only reviewed rows on main.
"""

import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
from tempfile import TemporaryDirectory, TemporaryFile
import time
from zipfile import ZipFile

from catalog.discovery import candidates, native_plan, scheduled
from catalog.discovery.capture import decode, digest, read
from catalog.discovery.discover import SYSTEMS, require
from catalog.discovery.release import BASE, RELEASE
from catalog.rows import resolution
from tools import native_batches as native

WORKFLOW = ".github/workflows/nix-native.yml"
WORKER = re.compile(r"native-(x86_64-linux|aarch64-darwin)-([0-9]+)-1")
MAX_ARTIFACT = 64 << 20
DOCUMENTS = ("summary", "plan", "policy", "receipts")


def usable(run):
    return (
        run["path"] == WORKFLOW
        and run["repository"]["full_name"] == run["head_repository"]["full_name"] == scheduled.REPO
        and run["head_branch"] == "main" and run["event"] in {"workflow_run", "workflow_dispatch"}
        and run["run_attempt"] == 1 and run["conclusion"] == "success"
    )


def verified_run(run_id):
    run = scheduled.api(f"runs/{run_id}")
    require(run["id"] == run_id and usable(run), "expected a successful first-attempt main verification run")
    return run


def latest_run():
    """The newest usable verification run, or None."""
    runs = scheduled.api("workflows/nix-native.yml/runs?branch=main&status=success&per_page=20")
    return next((run["id"] for run in runs["workflow_runs"] if usable(run)), None)


def fetch(run_id, destination):
    """Download each worker's evidence after checking the API digest."""
    run = verified_run(run_id)
    items = scheduled.api(f"runs/{run_id}/artifacts?per_page=100")
    require(items["total_count"] == len(items["artifacts"]), "too many verification artifacts")
    destination.mkdir(mode=0o700)
    workers = 0
    for item in items["artifacts"]:
        if not WORKER.fullmatch(item["name"]):
            continue
        require(item["expired"] is False and item["workflow_run"]["id"] == run_id
                and item["workflow_run"]["head_sha"] == run["head_sha"]
                and 0 < item["size_in_bytes"] <= MAX_ARTIFACT, f"unusable artifact {item['name']}")
        target = destination / item["name"]
        target.mkdir(mode=0o700)
        with TemporaryFile() as archive:
            subprocess.run(["gh", "api", f"repos/{scheduled.REPO}/actions/artifacts/{item['id']}/zip"],
                           stdout=archive, check=True)
            require(archive.tell() == item["size_in_bytes"], "wrong artifact length")
            archive.seek(0)
            checksum = hashlib.sha256()
            for block in iter(lambda: archive.read(1 << 20), b""):
                checksum.update(block)
            require("sha256:" + checksum.hexdigest() == item["digest"], "wrong artifact digest")
            archive.seek(0)
            with ZipFile(archive) as bundle:
                require(sorted(bundle.namelist()) == sorted(f"{name}.json" for name in DOCUMENTS),
                        "unexpected worker evidence")
                for name in DOCUMENTS:
                    (target / f"{name}.json").write_bytes(bundle.read(f"{name}.json"))
        workers += 1
    require(workers > 0, "verification run has no worker evidence")
    scheduled.daily_scan.document(destination / "run.json", dict(run=run_id, commit=run["head_sha"]))


def passes(evidence, now):
    """Return {(tool, system): job} for current passes, checking each binding."""
    found = {}
    origins = set()
    workers = sorted(p for p in evidence.iterdir() if p.is_dir() and WORKER.fullmatch(p.name))
    require(workers, "no worker evidence")
    for directory in workers:
        summary, plan, policy, receipts = (decode(read(directory / f"{n}.json", MAX_ARTIFACT)) for n in DOCUMENTS)
        origins.add((summary["origin"]["run"], summary["manifest"]))
        policy_sha = native.sha(json.dumps(policy, sort_keys=True).encode())
        require(plan["policy_sha256"] == policy_sha and summary["system"] == policy["system"], "worker policy mismatch")
        context = native.test_context(plan["policy_sha256"], plan["installer_sha256"])
        jobs = [job for batch in plan["batches"] for job in batch]
        require(len(jobs) == len(receipts), "receipts do not match the plan")
        for job, receipt in zip(jobs, receipts):
            record = {key: value for key, value in job.items() if key != "test_sha256"}
            require(receipt["test_sha256"] == job["test_sha256"] == native.test_key(context, record),
                    "receipt does not bind its job")
            pin = job["resolution"]
            require(pin["system"] == summary["system"], "job for another system")
            if receipt["passed"] is True and receipt["status"] == 0 and receipt["expires_at"] > now:
                require((pin["tool"], pin["system"]) not in found, "duplicate pass")
                found[(pin["tool"], pin["system"])] = job
    # Never combine passes from different discovery checkpoints.
    require(len(origins) == 1, "workers verified different discovery checkpoints")
    return found, origins.pop()


def select(found, approved):
    """New tools with passes on every catalog system for one exact version and source."""
    existing = {resolution(row)["tool"] for row in approved}
    tools = sorted({tool for tool, _ in found})
    added, skipped = [], {}
    for tool in tools:
        jobs = [found.get((tool, system)) for system in sorted(SYSTEMS)]
        if tool in existing:
            skipped[tool] = "already approved"
        elif None in jobs:
            skipped[tool] = "passed on one platform only"
        elif len({(j["resolution"]["version"], j["resolution"]["attr"], json.dumps(j["resolution"]["flake"], sort_keys=True))
                  for j in jobs}) != 1:
            skipped[tool] = "platforms differ in version, attribute or source"
        else:
            added.append(jobs)
    return added, skipped


def inventory(discovery):
    """Replay the discovery checkpoint and return its package inventory by attribute."""
    checkpoint = decode((discovery / "checkpoint.json").read_bytes())
    result = checkpoint["result"]
    release = result["source"]["release"].removeprefix(BASE)
    require(RELEASE.fullmatch(release), "invalid discovery release")
    workspace = discovery / "workspace"
    approval = result["approval_sha256"]
    with TemporaryDirectory() as temp:
        tree = Path(temp) / "candidates"
        candidates.run(workspace / release / "capture", tree, workspace / "baselines" / f"{approval}.json", approval)
        raw = read(tree / "manifest.json", 16 << 20)
        require(digest(raw) == result["candidate_manifest_sha256"], "discovery replay differs from checkpoint")
        packages = decode(read(tree / "inventory.json", 64 << 20))
    return {package["attr"]: package for package in packages}, result["source"]


def propose(evidence, discovery, approved_path, output, now):
    approved = json.loads(approved_path.read_bytes())
    found, (origin, manifest) = passes(evidence, now)
    require(origin == decode((discovery / "origin.json").read_bytes())["run"], "discovery run mismatch")
    added, skipped = select(found, approved)
    packages, source = inventory(discovery) if added else ({}, {})
    proposed = approved + [job["resolution"] for jobs in added for job in jobs]
    output.mkdir(mode=0o700)
    (output / "proposed.json").write_text(json.dumps(proposed, indent=2, sort_keys=True) + "\n")
    report = dict(
        verification_run=decode((evidence / "run.json").read_bytes())["run"], discovery_run=origin,
        manifest=manifest, source=source, approved_rows=len(approved), proposed_rows=len(proposed),
        added=[dict(tool=jobs[0]["resolution"]["tool"], version=jobs[0]["resolution"]["version"],
                    attr=jobs[0]["resolution"]["attr"], program=jobs[0]["program"],
                    homepage=packages.get(jobs[0]["resolution"]["attr"], {}).get("homepage"),
                    position=packages.get(jobs[0]["resolution"]["attr"], {}).get("position"),
                    store_paths={job["resolution"]["system"]: job["resolution"]["store_path"] for job in jobs})
               for jobs in added],
        skipped=skipped,
    )
    scheduled.daily_scan.document(output / "report.json", report)
    return report


def link(text, url):
    safe = re.sub(r"([\\`*_\[\]<>|])", r"\\\1", str(text))
    return f"[{safe}]({url})" if url and re.fullmatch(r"https://[^\s()<>]+", url) else safe


def body(report, before, after):
    source = report["source"]
    revision = source.get("revision", "")
    repo = "https://github.com/" + scheduled.REPO
    lines = [
        f"Adds **{len(report['added'])} tools** on Linux x64 and Apple Silicon. "
        f"The [current rows](https://nix.jdx.dev/rows/{before}.json) ({report['approved_rows']}) stay unchanged in the "
        f"[proposed rows](https://nix.jdx.dev/rows/{after}.json) ({report['proposed_rows']}).",
        "",
        f"Selected from [verification run]({repo}/actions/runs/{report['verification_run']}) of "
        f"[discovery run]({repo}/actions/runs/{report['discovery_run']}), Hydra evaluation "
        f"{source.get('evaluation', '')}, nixpkgs `{revision[:12]}`. Each tool passed the hosted install "
        "check on both platforms. Those receipts are unauthenticated and only chose the candidates.",
        "",
        "| Tool | Version | Recipe | Homepage |",
        "|---|---|---|---|",
    ]
    for item in report["added"]:
        position = item.get("position") or ""
        path, _, line = position.partition(":")
        recipe = (f"https://github.com/NixOS/nixpkgs/blob/{revision}/{path}" + (f"#L{line}" if line.isdecimal() else "")
                  if re.fullmatch(r"[0-9a-f]{40}", revision) and re.fullmatch(r"[A-Za-z0-9._/+-]+", path) else None)
        lines.append(f"| {link(item['tool'], None)} | {link(item['version'], None)} | "
                     f"{link(item['attr'], recipe)} | {link(item.get('homepage') or '', item.get('homepage'))} |")
    if report["skipped"]:
        lines += ["", "<details><summary>Passed but not proposed</summary>", ""]
        lines += [f"- {link(tool, None)}: {why}" for tool, why in sorted(report["skipped"].items())]
        lines += ["", "</details>"]
    lines += [
        "",
        "## Before approving",
        "",
        "- Check each tool's upstream project and that the recipe builds the intended program. "
        "A matching name or homepage alone doesn't establish identity.",
        "- Both Buildkite platform jobs must install every proposed row. They never run the packages.",
        "- Merging approves these rows. The next scheduled publish signs them.",
        "",
        "*Opened automatically by the Nix proposal workflow.*",
    ]
    return "\n".join(lines) + "\n"


if __name__ == "__main__":
    os.umask(0o077)
    command, *args = sys.argv[1:]
    if command == "fetch" and len(args) == 2:
        # An empty run means the newest; with none, leave DEST absent.
        if run_id := int(args[0]) if args[0] else latest_run():
            fetch(run_id, Path(args[1]))
    elif command == "discovery" and len(args) == 2:
        evidence = Path(args[0])
        first = next(p for p in sorted(evidence.iterdir()) if p.is_dir() and WORKER.fullmatch(p.name))
        run = decode(read(first / "summary.json", MAX_ARTIFACT))
        native_plan.fetch(int(run["origin"]["run"]), Path(args[1]))
    elif command == "propose" and len(args) == 4:
        report = propose(Path(args[0]), Path(args[1]), Path(args[2]), Path(args[3]), int(time.time()))
        print(json.dumps(dict(added=[a["tool"] for a in report["added"]], skipped=report["skipped"]), sort_keys=True))
        if github := os.environ.get("GITHUB_OUTPUT"):
            with open(github, "a") as stream:
                print(f"added={len(report['added'])}", file=stream)
    elif command == "body" and len(args) == 3:
        sys.stdout.write(body(decode(Path(args[0]).read_bytes()), args[1], args[2]))
    else:
        sys.exit("usage: propose_new fetch [RUN] DEST | discovery EVIDENCE DEST | "
                 "propose EVIDENCE DISCOVERY APPROVED OUTPUT | body REPORT BEFORE AFTER")
