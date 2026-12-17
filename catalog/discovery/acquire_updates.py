"""Collect the public evidence requested by an offline catalog comparison."""

import argparse
import json
from pathlib import Path
import subprocess
from urllib.parse import unquote, urlsplit

from catalog.discovery.capture import Missing, decode, digest, read
from catalog.discovery.collect import (
    GITHUB_COMPARE, GITHUB_RELEASE, MAX_JOBS, MAX_NARINFO, Recorder, Transport, collect,
    private_capture, update_observation,
)
from catalog.discovery.discover import GITHUB, release_time, require
from catalog.discovery.release import release_inputs
from catalog.discovery.updates import FLAKE_REV


MAX_RELEASE_REQUESTS = 12


def validate_response(raw, request):
    document = decode(raw)
    compare = GITHUB_COMPARE.fullmatch(request.path)
    if compare:
        status = document["status"]
        merge_base = document["merge_base_commit"]["sha"]
        require(
            status in {"ahead", "behind", "diverged", "identical"}
            and document["base_commit"]["sha"] == compare[1]
            and FLAKE_REV.fullmatch(merge_base)
            and (status != "ahead" or merge_base == compare[1]),
            "incomplete or inconsistent nixpkgs ancestry",
        )
    else:
        release = GITHUB_RELEASE.fullmatch(request.path)
        require(release, "expected an upstream release endpoint")
        release_time(document)
        tag = document["tag_name"]
        require(isinstance(tag, str) and 0 < len(tag) <= 512, "invalid upstream release tag")
        endpoint = release[2]
        if endpoint.startswith("tags/"):
            require(tag == unquote(endpoint[5:]), "upstream release tag mismatch")


def acquire(report_path, expected, capture, evidence, *, jobs_limit, job_offset=0, narinfos, github_requests):
    require(0 <= jobs_limit <= MAX_JOBS, f"job budget must be at most {MAX_JOBS}")
    require(job_offset >= 0, "job offset must be nonnegative")
    require(0 <= narinfos <= MAX_NARINFO, f"narinfo budget must be at most {MAX_NARINFO}")
    require(0 <= github_requests <= MAX_RELEASE_REQUESTS, f"GitHub budget must be at most {MAX_RELEASE_REQUESTS}")
    raw = read(report_path, 16 << 20)
    require(digest(raw) == expected, "update report digest mismatch")
    report = decode(raw)
    require(report["approved"] is False, "expected an unapproved catalog comparison")
    jobs = report["jobs_needed"]
    require(
        isinstance(jobs, list) and all(isinstance(job, str) for job in jobs) and len(jobs) == len(set(jobs)),
        "invalid release job requests",
    )
    source = report["candidate_release"]
    pending = report["evidence_needed"]
    require(isinstance(pending, dict), "invalid upstream evidence requests")
    requests = []
    for name, url in pending.items():
        require(isinstance(url, str), "invalid upstream evidence URL")
        target = urlsplit(url)
        require(
            target.geturl() == url and target.scheme == "https"
            and target.netloc == GITHUB and not target.fragment
            and name == update_observation(target.path, target.query),
            "invalid upstream evidence request",
        )
        ancestry = GITHUB_COMPARE.fullmatch(target.path)
        if ancestry:
            require(
                ancestry[1] in report["previous_manifests"] and ancestry[2] == source["revision"],
                "ancestry request does not match release comparison",
            )
        requests.append((name, url, target))

    batch = jobs[job_offset:job_offset + jobs_limit]
    summary = dict(
        jobs_submitted=len(batch), next_job_offset=job_offset + len(batch),
        jobs_total=len(jobs), incomplete_jobs=[], evidence_requests=len(requests),
    )
    if not (batch or requests):
        print(json.dumps(summary, sort_keys=True))
        return

    require(capture.is_dir(), "expected an initialized release capture")
    with private_capture(capture):
        if batch:
            results = collect(capture, batch, narinfos, expected_source=source)
            incomplete = [job for job in batch if results[job] != "signed_closure"]
            summary["incomplete_jobs"] = incomplete
            if incomplete:
                summary["next_job_offset"] = job_offset + batch.index(incomplete[0])
        else:
            observed, _, _, _ = release_inputs(capture / "inputs")
            require(observed == source, "update report does not match release capture")

    evidence_sha256 = None
    if requests:
        with private_capture(evidence):
            recorder = Recorder(evidence, Transport({GITHUB: github_requests}))
            for name, url, target in requests:
                try:
                    recorder.get(name, url, 512 << 10, parse=lambda raw: validate_response(raw, target))
                    result = "recorded"
                except (KeyError, Missing, TypeError, ValueError) as error:
                    result = str(error)
                print(json.dumps(dict(observation=name, result=result), sort_keys=True))
            if recorder.ledger or recorder.capture.ledger:
                evidence_sha256 = digest(recorder.ledger)
    print(json.dumps(dict(summary, evidence_sha256=evidence_sha256), sort_keys=True))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("report", type=Path)
    parser.add_argument("sha256")
    parser.add_argument("capture", type=Path)
    parser.add_argument("evidence", type=Path)
    parser.add_argument("--jobs", type=int, default=MAX_JOBS)
    parser.add_argument("--job-offset", type=int, default=0)
    parser.add_argument("--narinfos", type=int, default=64)
    parser.add_argument("--github-requests", type=int, default=MAX_RELEASE_REQUESTS)
    args = parser.parse_args()
    try:
        acquire(args.report, args.sha256, args.capture, args.evidence,
                jobs_limit=args.jobs, job_offset=args.job_offset,
                narinfos=args.narinfos, github_requests=args.github_requests)
    except (KeyError, Missing, OSError, RuntimeError, TypeError, ValueError, subprocess.SubprocessError) as error:
        parser.exit(1, f"{parser.prog}: {error}\n")


if __name__ == "__main__":
    main()
