"""Carry one unapproved discovery sweep across trusted main workflow runs."""

import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
from tempfile import TemporaryFile
import time
from zipfile import ZipFile

from catalog import rows
from catalog.r2 import approval_digest
from catalog.discovery import daily_scan, native_pages, summary
from catalog.discovery.capture import decode, read
from catalog.discovery.discover import require
from catalog.discovery.release import BASE, RELEASE

REPO = "jdx/jdix"
WORKFLOW = ".github/workflows/nix-discovery.yml"
LIST_WORKFLOW = ".github/workflows/nix-propose.yml"
MAX_ARCHIVE = 2 << 30
MAX_STATE = 1 << 30
PAGES = 12


def api(path):
    return decode(subprocess.check_output(["gh", "api", f"repos/{REPO}/actions/{path}"]))


def history(workflow_id):
    # Keep this query unfiltered to avoid the API's search-result cap.
    # Dispatches in the same second can tie across page boundaries. Order the
    # entire history by workflow run number before allowing any early return.
    runs = {}
    page = 1
    while True:
        response = api(f"workflows/{workflow_id}/runs?per_page=100&page={page}")
        for run in response["workflow_runs"]:
            runs[run["id"]] = run
        if len(response["workflow_runs"]) < 100:
            require(len(runs) == response["total_count"], "incomplete discovery history; dispatch a new run")
            return sorted(runs.values(), key=lambda run: run["run_number"], reverse=True)
        page += 1


def previous(run_id, run_number, *, recover=None, restart=False):
    current = api(f"runs/{run_id}")
    require(current["path"] == WORKFLOW and current["run_number"] == run_number, "wrong discovery workflow")
    for run in history(current["workflow_id"]):
        if run["id"] == run_id or run["head_branch"] != "main":
            continue
        # Queue admission can differ from dispatch order. Even an explicit
        # restart or recovery must never supersede a newer successful run.
        if run["run_number"] < run_number:
            if restart:
                return None
            if recover is not None and run["id"] != recover:
                continue
        # A rerun changes the run-level conclusion. Only attempt one can upload.
        if run["run_attempt"] > 1:
            original = api(f"runs/{run['id']}/attempts/1")
            require(original["id"] == run["id"] and original["run_number"] == run["run_number"]
                    and original["run_attempt"] == 1, "unexpected original workflow attempt")
            run = original
        if run["conclusion"] != "success":
            continue
        require(
            run["workflow_id"] == current["workflow_id"] and run["path"] == WORKFLOW
            and run["repository"]["full_name"] == run["head_repository"]["full_name"] == REPO
            and run["head_branch"] == "main" and run["event"] in {"schedule", "workflow_dispatch"}
            and run["run_attempt"] == 1,
            "untrusted discovery run",
        )
        items = api(f"runs/{run['id']}/artifacts")
        if run["event"] == "schedule" and items["total_count"] == 0 and not items["artifacts"]:
            jobs = api(f"runs/{run['id']}/attempts/1/jobs")
            if jobs["total_count"] == len(jobs["jobs"]) == 1:
                job = jobs["jobs"][0]
                if job["name"] == "scan" and job["conclusion"] == "skipped":
                    continue
        require(run["run_number"] < run_number, "newer discovery checkpoint exists; dispatch a fresh run")
        break
    else:
        if restart:
            return None
        raise ValueError("no successful checkpoint; dispatch with recover_run or restart to initialize")
    return checkpoint(run, items)


def own_run():
    """This run, if it is the first attempt of a dispatch of a list of tools on main."""
    run_id = int(os.environ["GITHUB_RUN_ID"])
    require(os.environ["GITHUB_RUN_ATTEMPT"] == "1", "dispatch the list again instead of rerunning it")
    run = api(f"runs/{run_id}")
    require(
        run["id"] == run_id and run["path"] == LIST_WORKFLOW
        and run["repository"]["full_name"] == run["head_repository"]["full_name"] == REPO
        and run["head_branch"] == "main" and run["event"] == "workflow_dispatch"
        and run["run_attempt"] == 1 and run["head_sha"] == os.environ["GITHUB_SHA"],
        "expected the first attempt of a list dispatched on main",
    )
    return run


def is_own(run_id):
    return str(run_id) == os.environ.get("GITHUB_RUN_ID")


def checkpoint(run, items):
    recovery = f"checkpoint for run {run['id']} is unavailable; dispatch with an older retained recover_run or restart"
    require(items["total_count"] == len(items["artifacts"]) == 1, recovery)
    item = items["artifacts"][0]
    require(
        item["name"] == f"discovery-{run['id']}" and item["expired"] is False
        and item["workflow_run"]["id"] == run["id"]
        and item["workflow_run"]["head_sha"] == run["head_sha"]
        and 0 < item["size_in_bytes"] <= MAX_ARCHIVE,
        recovery,
    )
    return item


def inventory(root):
    return {str(path.relative_to(root)): daily_scan.file_checksum(path)
            for path in (root / "workspace").rglob("*") if not path.is_dir()}


def unpack(archive, root):
    with ZipFile(archive) as bundle:
        require(sum(entry.file_size for entry in bundle.infolist()) <= MAX_STATE, "oversized discovery snapshot")
        for entry in bundle.infolist():
            path = Path(entry.filename)
            if path.parts[:1] == ("report",) and ".." not in path.parts:
                continue  # Always rebuild reports from the capture.
            require(
                not path.is_absolute() and ".." not in path.parts
                and (path.parts[:1] == ("workspace",) or path == Path("checkpoint.json")),
                "unexpected discovery archive path",
            )
            if not entry.is_dir():
                target = root / path
                target.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
                with bundle.open(entry) as source, target.open("xb") as output:
                    shutil.copyfileobj(source, output)
    expected = decode((root / "checkpoint.json").read_bytes())["files"]
    require(expected and inventory(root) == expected, "incomplete discovery checkpoint")


def restore(root):
    require(os.environ["GITHUB_RUN_ATTEMPT"] == "1", "dispatch a new run instead of rerunning an old checkpoint")
    root.mkdir(mode=0o700)
    recover = os.environ.get("RECOVER_RUN", "").strip()
    restart = os.environ["RESTART"] == "true"
    if restart or recover:
        require(os.environ["GITHUB_EVENT_NAME"] == "workflow_dispatch", "recovery requires manual dispatch")
        require(not (restart and recover), "choose either recover_run or restart")
        if recover:
            require(recover.isascii() and recover.isdecimal() and int(recover) > 0, "expected a positive run ID")
    item = previous(int(os.environ["GITHUB_RUN_ID"]), int(os.environ["GITHUB_RUN_NUMBER"]),
                    recover=int(recover) if recover else None, restart=restart)
    if restart:
        return
    download(item, root)


def download(item, root):
    with TemporaryFile() as archive:
        subprocess.run(["gh", "api", f"repos/{REPO}/actions/artifacts/{item['id']}/zip"], stdout=archive, check=True)
        require(archive.tell() == item["size_in_bytes"], "wrong checkpoint length")
        archive.seek(0)
        checksum = hashlib.sha256()
        for block in iter(lambda: archive.read(1 << 20), b""):
            checksum.update(block)
        require("sha256:" + checksum.hexdigest() == item["digest"], "wrong checkpoint digest")
        unpack(archive, root)


def collect_pages(workspace, report, cli, started, *, prioritize=False, outcomes=None):
    # A final page can spend ten minutes collecting. Leave fifteen more
    # minutes of the 45-minute job for replay, checkpointing and upload.
    if started is None:
        started = time.time()
    signed = set()
    for page in range(PAGES):
        if time.time() >= started + 20 * 60:
            require(page > 0, "insufficient time to start a discovery page")
            break
        if page:
            shutil.rmtree(report)
        result = daily_scan.run("current", workspace, report, cli, shard=None, jobs=20, narinfos=128,
                                checks=[], receipts={}, defer_new=True, follow_pin=True, prioritize=prioritize)
        signed.update(result.get("repaired", []))
        signed.update(job for job, outcome in result.get("attempted", {}).items() if outcome == "signed_closure")
        if outcomes is not None:
            outcomes.update(result.get("attempted", {}))
            # A later job's dependency fetch can repair an earlier failure.
            outcomes.update(dict.fromkeys(result.get("repaired", []), "signed_closure"))
        print(json.dumps(result, sort_keys=True), flush=True)
        if result.get("prepared") or result["complete"]:
            break
        # Only retry a completed failure on the next budgeted page. Any
        # unfinished build, older ambiguous result or pending gap must wait.
        retries = result["retry_jobs"]
        if retries and (
            retries != result["pending_jobs"]
            or any(result["attempted"].get(job) != "finished_build_failure" for job in retries)
        ):
            break
        if any(outcome.startswith(("transport_failure_", "http_")) and outcome != "http_404"
               for outcome in result["attempted"].values()):
            break
    active = result["source"]["release"].removeprefix(BASE)
    require(RELEASE.fullmatch(active), "unexpected scheduled release")
    # Only prune on collection. Replay may have a new approval and must
    # leave the prior scan pin untouched until its next collection page.
    for path in workspace.iterdir():
        if RELEASE.fullmatch(path.name) and path.name != active:
            shutil.rmtree(path)
        elif path.name.startswith("current-") and path.name != f"current-{result['approval_sha256']}-all.json":
            path.unlink()
    return result, signed


def replay_queue(workspace, report, cli, queued):
    source = queued["source"]
    release = source["release"].removeprefix(BASE)
    require(RELEASE.fullmatch(release), "unexpected deferred release")
    report.mkdir(mode=0o700)
    tree = report / "candidates"
    with daily_scan.private_capture(workspace):
        approval, sha = daily_scan.reviewed_baseline(cli, workspace)
        manifest = daily_scan.snapshot(workspace / release / "capture", tree, approval, sha)
    require(decode(read(tree / "manifest.json", daily_scan.STATE_LIMIT))["source"] == source,
            "deferred native source changed")
    result = dict(source=source, approved=False, approval_sha256=sha, candidate_manifest_sha256=manifest,
                  verification_only=True, attempted={}, repaired=[])
    daily_scan.document(report / "result.json", result)
    return result, set(queued["jobs"])


def recover_offers(root, queue):
    # An explicit recovery can target a checkpoint whose planner refused
    # the old approval. Its signed_jobs include both offered and deferred
    # jobs. Retain only names and source, never old eligibility or passes.
    checkpoint = decode(read(root / "checkpoint.json", daily_scan.STATE_LIMIT))
    result = checkpoint["result"]
    jobs = checkpoint.get("signed_jobs")
    if jobs and result["approval_sha256"] != approval_digest(rows.REVIEW):
        require(result["approved"] is False, "expected an unapproved discovery checkpoint")
        daily_scan.document(queue, dict(source=result["source"], jobs=jobs))


def scan(root, cli, *, started=None, native=False, recovering=False, prioritize=False, step_summary=None):
    workspace = root / "workspace"
    report = root / "report"
    queue = workspace / "native-queue.json"
    if native and recovering:
        recover_offers(root, queue)
    draining = native and queue.exists()
    outcomes = {}
    if draining:
        result, signed = replay_queue(workspace, report, cli, decode(read(queue, daily_scan.STATE_LIMIT)))
    else:
        result, signed = collect_pages(workspace, report, cli, started, prioritize=prioritize, outcomes=outcomes)
    offered = deferred = set()
    if native and signed:
        plans = native_pages.eligible_pages(report / "candidates", result["candidate_manifest_sha256"], signed)
        offered, deferred = native_pages.coverage(plans)
        if draining:
            # Preserve manual access to all remaining pages, but never
            # report newly ineligible or oversized hints as current work.
            signed = offered | deferred
        print("native jobs offered", len(offered), "deferred", len(deferred))
    if deferred:
        daily_scan.document(queue, dict(source=result["source"], jobs=sorted(deferred)))
    else:
        queue.unlink(missing_ok=True)
    daily_scan.document(root / "checkpoint.json", dict(result=result, files=inventory(root), signed_jobs=sorted(signed)))
    require(sum(path.stat().st_size for path in root.rglob("*") if path.is_file()) <= MAX_STATE,
            "discovery checkpoint exceeds the upload budget")
    # The job page shows what this run collected and held, and why. It
    # lives outside the checkpoint, so resuming never depends on it. Only
    # the CLI passes the page, so unit tests in the same step never write it.
    # A reporting failure must not keep a valid checkpoint from being uploaded.
    if step_summary:
        try:
            with open(step_summary, "a", encoding="utf-8") as stream:
                stream.write(summary.discovery(result, signed, outcomes, offered, deferred))
        except (OSError, ValueError, KeyError, TypeError) as error:
            print(f"job summary skipped: {type(error).__name__}: {error}", file=sys.stderr)


if __name__ == "__main__":
    os.umask(0o077)
    if len(sys.argv) == 3 and sys.argv[1] == "restore":
        restore(Path(sys.argv[2]))
    elif len(sys.argv) == 4 and sys.argv[1] == "scan":
        scan(Path(sys.argv[2]), Path(sys.argv[3]), started=float(os.environ.get("DISCOVERY_STARTED", time.time())),
             prioritize=os.environ.get("NIX_REGISTRY_ORDER") == "true",
             native=os.environ.get("NIX_NATIVE_VERIFY_ENABLED") == "true",
             recovering=bool(os.environ.get("RECOVER_RUN", "").strip()),
             step_summary=os.environ.get("GITHUB_STEP_SUMMARY"))
    else:
        sys.exit("usage: scheduled restore ROOT | scheduled scan ROOT CLI")
