"""Verify a discovery checkpoint on Linux and select bounded offline install checks."""

import json
import os
from pathlib import Path
import re
import sys
from tempfile import TemporaryDirectory

from catalog import rows
from catalog.discovery import candidates, native_pages, scheduled
from catalog.discovery.capture import decode, digest, read
from catalog.discovery.discover import STORE, SYSTEMS, require
from catalog.discovery.release import BASE, RELEASE
from catalog.discovery.native_worker import BUDGET, costs
from catalog.r2 import approval_digest

RUNNER = {
    "x86_64-linux": "ubuntu-latest",
    "aarch64-linux": "ubuntu-26.04-arm",
    "aarch64-darwin": "xcode-27",
}


def fetch(run_id, destination):
    if scheduled.is_own(run_id):
        # Any job of a run can replace an artifact of that run, also one that
        # has installed packages. So a dispatched list takes only the artifact
        # that the collecting job named in its outputs before that.
        run = scheduled.own_run()
        number, sha256 = os.environ["LISTED_ARTIFACT"], os.environ["LISTED_DIGEST"]
        require(re.fullmatch("[1-9][0-9]{0,19}", number) and re.fullmatch("[0-9a-f]{64}", sha256),
                "the collecting job named no metadata")
        item = scheduled.api(f"artifacts/{number}")
        require(item["id"] == int(number), "wrong artifact")
        download(run, dict(total_count=1, artifacts=[dict(item, digest="sha256:" + sha256)]), destination)
        return
    run = scheduled.api(f"runs/{run_id}")
    require(
        run["id"] == run_id and run["path"] == scheduled.WORKFLOW
        and run["repository"]["full_name"] == run["head_repository"]["full_name"] == scheduled.REPO
        and run["head_branch"] == "main" and run["event"] in {"schedule", "workflow_dispatch"}
        and run["run_attempt"] == 1 and run["conclusion"] == "success",
        "expected a successful first-attempt main discovery run",
    )
    download(run, scheduled.api(f"runs/{run_id}/artifacts"), destination)


def download(run, items, destination):
    item = scheduled.checkpoint(run, items)
    destination.mkdir(mode=0o700)
    scheduled.download(item, destination)
    scheduled.daily_scan.document(destination / "origin.json", dict(
        run=run["id"], commit=run["head_sha"], artifact=item["id"], digest=item["digest"],
    ))


def prepare(root, output, page, *, all_rows=False, retry_job="", listed=False):
    require(not listed or (page is None and not all_rows and not retry_job), "a list takes no other selection")
    require(not retry_job or page is not None, "retry requires a manual page")
    require(page is None or page >= 0, "expected a nonnegative verification page")
    paired = retry_job.endswith(".both")
    if paired:
        require(page == 0, "use page zero for paired retries")
    output.mkdir(mode=0o700)
    checkpoint = decode((root / "checkpoint.json").read_bytes())
    result = checkpoint["result"]
    require(result["approved"] is False, "expected an unapproved discovery checkpoint")
    require(result.get("listed", False) is listed, "a list and its checkpoint belong together")
    if result.get("prepared"):
        require(not retry_job, "no candidates on a seed run")
        return []
    require(all_rows or "signed_jobs" in checkpoint, "older checkpoint requires all_rows")
    selected = None if all_rows else set(checkpoint["signed_jobs"])
    if selected == set():
        require(not retry_job, "no candidates selected for retry")
        return []
    approval = approval_digest(rows.REVIEW)
    require(result["approval_sha256"] == approval, "discovery approval baseline has changed")
    workspace = root / "workspace"
    release = result["source"]["release"].removeprefix(BASE)
    require(RELEASE.fullmatch(release), "invalid discovery release")
    capture = workspace / release / "capture"
    manifest = result["candidate_manifest_sha256"]
    origin = decode((root / "origin.json").read_bytes())
    matrix, planned = [], set()
    with TemporaryDirectory() as temp:
        tree = Path(temp) / "candidates"
        candidates.run(capture, tree, workspace / "baselines" / f"{approval}.json", approval)
        raw = read(tree / "manifest.json", 16 << 20)
        require(digest(raw) == manifest and decode(raw)["source"] == result["source"],
                "independent discovery replay differs from checkpoint")
        plans = list(native_pages.eligible_pages(tree, manifest, selected))
        deferred = set()
        queue = workspace / "native-queue.json"
        if page is None and not all_rows and queue.exists():
            _, deferred = native_pages.coverage(plans)
            queued = decode(read(queue, scheduled.daily_scan.STATE_LIMIT))
            require(queued == dict(source=result["source"], jobs=sorted(deferred)), "native queue differs from replay")
        for system, eligible, groups, limits in plans:
            pages = range(min(native_pages.AUTO_PAGES, len(groups))) if page is None else [page]
            if listed:
                pages = range(len(groups))
            if paired:
                # The same attribute can be on different pages across hosts.
                # Preserve both original page numbers in the new attempt.
                pages = range(len(groups))
            print(system, eligible, "eligible", limits, "requested pages", list(pages))
            for index in pages:
                if index >= len(groups):
                    continue
                jobs = groups[index]
                if deferred:
                    # Filter after pagination to keep manual retry coordinates.
                    jobs = [j for j in jobs if f"{j['resolution']['attr']}.{system}" not in deferred]
                    if not jobs:
                        continue
                if retry_job:
                    # Preserve original page boundaries, then stage only the
                    # requested closure with its own full time budget.
                    suffix = "both" if paired else system
                    jobs = [j for j in jobs if f"{j['resolution']['attr']}.{suffix}" == retry_job]
                    if not jobs:
                        continue
                planned.update(f"{j['resolution']['attr']}.{system}" for j in jobs)
                metadata = {}
                for job in jobs:
                    for store, obj in job["closure"].items():
                        if store not in metadata:
                            key = STORE.fullmatch(store)[1] + ".narinfo"
                            data = read(capture / "evidence" / "narinfo" / key, 65536)
                            require(digest(data) == obj["sha256"], "cache metadata changed after replay")
                            metadata[store] = data.decode("ascii")
                work = dict(origin=origin, manifest=manifest, approved=False, system=system, page=index,
                            all_rows=all_rows, retry_job=retry_job, eligible=eligible, limits=limits, costs=costs(jobs),
                            budget=BUDGET, records=jobs, metadata=metadata)
                path = output / f"{system}-{index}.json"
                scheduled.daily_scan.document(path, work)
                matrix.append(dict(system=system, page=index, runner=RUNNER[system],
                                   digest=digest(path.read_bytes())))
    if listed:
        require(planned == selected, f"no installation check for {', '.join(sorted(selected - planned))}")
    if paired:
        require(len(matrix) == len(SYSTEMS) and len({job["system"] for job in matrix}) == len(SYSTEMS),
                "paired retry requires an eligible job on all platforms")
    else:
        require(not retry_job or len(matrix) == 1, "retry job not found on this verification page")
    return matrix


if __name__ == "__main__":
    os.umask(0o077)
    if sys.argv[1] == "fetch":
        fetch(int(os.environ["DISCOVERY_RUN"]), Path(sys.argv[2]))
    elif sys.argv[1] == "prepare":
        page = os.environ["PAGE"]
        jobs = prepare(Path(sys.argv[2]), Path(sys.argv[3]), None if page in {"auto", "list"} else int(page), listed=page == "list",
                       all_rows=os.environ["ALL_ROWS"] == "true", retry_job=os.environ.get("RETRY_JOB", ""))
        with open(os.environ["GITHUB_OUTPUT"], "a") as output:
            print("workers=" + json.dumps(jobs), file=output)
    else:
        sys.exit("expected fetch or prepare")
