"""Advance one bounded discovery batch and prepare isolated native work orders."""

import argparse
import errno
import http.client
from collections import defaultdict
from contextlib import redirect_stdout
from hashlib import sha256
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
from tempfile import TemporaryDirectory
import time

from catalog import rows
from catalog.discovery import candidates, plan_jobs, release_locations, schedule
from catalog.discovery.capture import decode, digest, read
from catalog.discovery.collect import (
    MAX_JOBS, MAX_NARINFO, collect, initialize, private_capture, replace_bytes, sync_directory,
)
from catalog.discovery.discover import SYSTEMS, require
from catalog.discovery.release import BASE, RELEASE, release_inputs
from catalog.r2 import review_digest
from tools import native_batches


FORMAT = "mise-pkg-daily-progress-v1"
STATE_LIMIT = 16 << 20
RETRYABLE = ("transport_failure_", "http_5")
# Failures a page retries once before holding the job.
RETRY_ONCE = frozenset({"http_403", "http_429", "unsuccessful_build", "finished_build_failure"})


def document(path, value):
    data = (json.dumps(value, sort_keys=True, separators=(",", ":")) + "\n").encode()
    replace_bytes(path, data)
    sync_directory(path.parent)


def reviewed_baseline(cli, workspace):
    expected = review_digest(rows.REVIEW)
    parent = workspace / "baselines"
    with private_capture(parent):
        path = parent / f"{expected}.json"
        if not path.exists():
            approved = rows.approved(cli)
            require(sha256(approved).hexdigest() == expected, "approval changed during discovery")
            replace_bytes(path, approved)
            sync_directory(parent)
        require(digest(read(path, STATE_LIMIT)) == expected, "cached approval digest mismatch")
        verified = rows.verify(cli, rows.REVIEW, path)
        require(digest(verified) == expected, "approval digest changed during discovery")
    return path, expected


def capture_generation(capture):
    marker = capture / ".generation"
    if not marker.exists():
        replace_bytes(marker, os.urandom(16).hex().encode())
        sync_directory(capture)
    value = read(marker, 32).decode("ascii")
    require(re.fullmatch(r"[a-f0-9]{32}", value), "invalid capture generation")
    return value


def snapshot(capture, output, approval, sha256):
    with redirect_stdout(sys.stderr):
        candidates.run(capture, output, approval, sha256)
    return digest(read(output / "manifest.json", STATE_LIMIT))


def sync_directories(tree, files):
    directories = {tree}
    for name in files:
        directories.update(parent for parent in (tree / name).parents if parent.is_relative_to(tree))
    for directory in sorted(directories, key=lambda path: len(path.parts), reverse=True):
        sync_directory(directory)


def sync_snapshot(tree, files):
    paths = (*files, "manifest.json")
    for name in paths:
        with (tree / name).open("r+b") as stream:
            os.fsync(stream.fileno())
    sync_directories(tree, paths)


def file_checksum(path):
    checksum = sha256()
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, "rb") as stream:
        require(stat.S_ISREG(os.fstat(fd).st_mode), f"expected a regular report file: {path}")
        for chunk in iter(lambda: stream.read(1 << 20), b""):
            checksum.update(chunk)
    return checksum.hexdigest()


def try_link(source, destination):
    try:
        os.link(source, destination, follow_symlinks=False)
        return True
    except OSError as error:
        if error.errno not in {errno.EPERM, errno.EACCES, errno.ENOTSUP, errno.EMLINK, errno.EXDEV, errno.ENOSYS}:
            raise
        return False


def retain_report(output, progress, files, summary):
    paths = {f"candidates/{name}": checksum for name, checksum in files.items()}
    paths["candidates/manifest.json"] = summary["candidate_manifest_sha256"]
    for path in output.glob("native-*.json"):
        paths[path.name] = file_checksum(path)
    identity = digest(json.dumps([paths, summary], sort_keys=True).encode())
    retained = progress.resolve(strict=True) / f"output-{identity}"
    summary["retained_output"] = str(retained)
    if not retained.exists():
        objects = progress / "report-objects"
        objects.mkdir(mode=0o700, exist_ok=True)
        with TemporaryDirectory(dir=progress) as temporary:
            copy = Path(temporary) / "report"
            copy.mkdir(mode=0o700)
            for name, checksum in paths.items():
                obj = objects / checksum
                path = copy / name
                path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
                cached = obj.exists()
                if cached:
                    require(file_checksum(obj) == checksum, f"retained report file digest mismatch: {name}")
                    if try_link(obj, path):
                        continue
                shutil.copyfile(output / name, path, follow_symlinks=False)
                require(file_checksum(path) == checksum, f"retained report file digest mismatch: {name}")
                with path.open("r+b") as stream:
                    os.fchmod(stream.fileno(), 0o400)
                    os.fsync(stream.fileno())
                if not cached:
                    try_link(path, obj)
            sync_directory(objects)
            sync_directories(copy, paths)
            document(copy / "result.json", summary)
            copy.rename(retained)
    sync_directory(progress)
    document(output / "result.json", summary)


def write_report(output, progress, files, summary):
    sync_snapshot(output / "candidates", files)
    document(output / "result.json", summary)
    try:
        for directory in output.resolve(strict=True).parents:
            sync_directory(directory)
    except PermissionError:
        # A traverse-only ancestor can permit writing the output without permitting fsync.
        retain_report(output, progress, files, summary)


def native_orders(tree, sha256, approval, approval_sha256, checks, receipts, output):
    approved, occupied = candidates.approved_rows(approval, approval_sha256)
    known = {attr for attr, _ in approved}
    for system, policy_sha, checker_sha in checks:
        require(system in SYSTEMS, "unsupported native check system")
        records = [
            row for row in native_batches.candidates(tree, sha256, system)
            if candidates.comparison(row["resolution"], approved, known, occupied) in {"new_tool", "new_platform"}
        ]
        context = native_batches.test_context(policy_sha, checker_sha)
        keys = {native_batches.test_key(context, row) for row in records}
        now, passed, held = int(time.time()), set(), set()
        for path, expected in receipts.get(system, ()):
            trusted = native_batches.checked(path, expected, limit=STATE_LIMIT)
            passed.update(native_batches.passes(trusted, now))
            held.update(item["test_sha256"] for item in trusted if not item["passed"] and item["expires_at"] > now)
        plan = native_batches.plan(records, policy_sha, checker_sha, passed | held, 10)
        plan["remaining_jobs"] = sum(map(len, plan["batches"][1:]))
        plan["held_receipts"] = len(held & keys)
        plan["reused_passing_receipts"] = len((passed - held) & keys)
        plan["batches"] = plan["batches"][:1]
        closure = {path: record for batch in plan["batches"] for job in batch for path, record in job["closure"].items()}
        plan["closure"] = dict(
            objects=len(closure), archive_bytes=sum(record["file_bytes"] for record in closure.values()),
            nar_bytes=sum(record["nar_bytes"] for record in closure.values()),
        )
        document(output / f"native-{system}.json", plan)


def scheduling_boundary(previous, identity, anchors=None):
    # The prior approval cannot supply observations, retries or completion.
    # Only carry over how far the scheduler got in the pinned release.
    path, approval = previous
    if not path.exists():  # A preparation run has no journal yet.
        return None
    state = decode(read(path, STATE_LIMIT))
    expected = dict(identity, approval_sha256=approval)
    require(all(state[key] == value for key, value in expected.items()) and not state["complete"],
            "previous discovery checkpoint binding changed")
    boundary = state.get("start_after")
    if state["after"] is not None:
        source = identity["source"]
        context = f"{source['revision']}/{source['evaluation']}/{approval}"
        position = plan_jobs.cursor(state["after"], context, identity["shard"])
        boundary = "/".join(position)
    if state["pending"] and state["pending"].get("visited"):
        visited = state["pending"]["visited"]
        key = plan_jobs.order_key(visited, identity["shard"])
        require(not boundary or schedule.rank(anchors, key) > schedule.rank(
                    anchors, plan_jobs.order_key(boundary, identity["shard"])),
                "pending job precedes scheduling boundary")
        return visited
    return boundary


def advance(capture, progress, output, approval, approval_sha256, *, source, shard, jobs, narinfos, checks, receipts,
            previous=None, ordering=None):
    require(0 < jobs <= MAX_JOBS, f"expected between 1 and {MAX_JOBS} jobs")
    require(0 <= narinfos <= MAX_NARINFO, f"narinfo budget must be at most {MAX_NARINFO}")
    identity = dict(format=FORMAT, source=source, approval_sha256=approval_sha256, shard=shard)
    anchors = None
    if ordering is not None:
        raw, expected = ordering
        anchors = schedule.restore(raw, expected, source)
        identity["format"] += "/" + schedule.FORMAT + "/" + expected
    journal = progress / "state.json"
    if previous is not None:
        state = dict(identity, after=None, pending=None, held={}, complete=False,
                     start_after=scheduling_boundary(previous, identity, anchors))
    elif journal.exists():
        state = decode(read(journal, STATE_LIMIT))
        require(all(state[key] == value for key, value in identity.items()), "discovery checkpoint binding changed")
    else:
        state = dict(identity, after=None, pending=None, held={}, complete=False)

    output.mkdir(mode=0o700)
    tree = output / "candidates"
    already_complete = state["complete"]
    pending = state["pending"]
    attempted = {}
    if not state["complete"] and pending is None:
        with TemporaryDirectory(dir=progress) as temporary:
            initial = Path(temporary) / "tree"
            sha256 = snapshot(capture, initial, approval, approval_sha256)
            plan = plan_jobs.plan(initial, sha256, approval, approval_sha256, shard=shard,
                                 after=state["after"], limit=jobs,
                                 start_after=state.get("start_after") if state["after"] is None else None, anchors=anchors)
            pending = dict(jobs=plan["jobs"], next_cursor=plan["next_cursor"], retries=[])
            if pending["jobs"]:
                state["pending"] = pending
                document(journal, state)
            else:
                shutil.move(initial, tree)
                state["complete"] = True
                pending = None
    if pending is not None:
        if "attempted" not in pending:
            batch = pending["jobs"][:jobs]
            with redirect_stdout(sys.stderr):
                pending["attempted"] = collect(capture, batch, narinfos, expected_source=source)
            document(journal, state)
        attempted = pending["attempted"]
        remaining, retries = [], set(pending["retries"])
        for job in pending["jobs"]:
            result = attempted.get(job)
            if result is None or result.startswith("request_budget_"):
                remaining.append(job)
                continue
            transient = result.startswith(RETRYABLE) or result in RETRY_ONCE
            if job not in retries and transient:
                remaining.append(job)
                retries.add(job)
            elif result != "signed_closure":
                state["held"][job] = result
        if remaining:
            # Under repeated approval changes even a single retry can keep
            # the same page at the head forever. Only advance across jobs
            # actually attempted, never past a request budget gap.
            visited = pending.get("visited")
            for job in pending["jobs"]:
                if job not in attempted or attempted[job].startswith("request_budget_"):
                    break
                attr, system = job.rsplit(".", 1)
                key = plan_jobs.bucket_for(attr), attr, system
                if visited is None or schedule.rank(anchors, key) > schedule.rank(
                        anchors, plan_jobs.order_key(visited, shard)):
                    visited = "/".join(key)
            state["pending"] = dict(
                visited=visited, jobs=remaining, next_cursor=pending["next_cursor"],
                retries=[job for job in remaining if job in retries],
            )
        else:
            state["after"] = pending["next_cursor"]
            state["complete"] = state["after"] is None
            state["pending"] = None

    if not tree.exists():
        snapshot(capture, tree, approval, approval_sha256)
    manifest = read(tree / "manifest.json", STATE_LIMIT)
    sha256 = digest(manifest)
    files = decode(manifest)["files"]
    # Export only writes row files for complete signed closures.
    repaired = []
    for job in tuple(state["held"]):
        attr, system = job.rsplit(".", 1)
        if f"rows/{attr}-{system}.json" in files:
            repaired.append(job)
            del state["held"][job]
    native_orders(tree, sha256, approval, approval_sha256, checks, receipts, output)
    summary = dict(identity, approved=False, candidate_manifest_sha256=sha256,
                   attempted=attempted, repaired=sorted(repaired), held=len(state["held"]), complete=state["complete"],
                   pending_jobs=state["pending"]["jobs"] if state["pending"] else [],
                   retry_jobs=state["pending"]["retries"] if state["pending"] else [])
    if state.get("start_after"):
        summary["start_after"] = state["start_after"]
    if already_complete and not repaired:
        document(output / "result.json", summary)
        return summary
    write_report(output, progress, files, summary)
    # A suffix completes the scheduled pass, not the entire release.
    # Persist a fresh cursor now so every reader starts at the beginning
    # if the same release and approval are selected again.
    if state["complete"] and state.get("start_after"):
        state = dict(identity, after=None, pending=None, held={}, complete=False)
    document(journal, state)
    return summary


def run(release, workspace, output, cli, *, shard, jobs, narinfos, checks, receipts, defer_new=False, follow_pin=False,
        prioritize=False):
    require(not prioritize or follow_pin, "registry ordering requires a scheduled sweep")
    require(release == "current" or RELEASE.fullmatch(release), "expected current or an immutable nixpkgs release name")
    require(shard is None or plan_jobs.BUCKET.fullmatch(shard), "expected a two-digit hexadecimal shard")
    require(0 < jobs <= MAX_JOBS and 0 <= narinfos <= MAX_NARINFO, "discovery budgets are outside limits")
    require(len({check[0] for check in checks}) == len(checks), "duplicate native check system")
    for system, policy_sha, installer_sha in checks:
        require(system in SYSTEMS, "unsupported native check system")
        native_batches.digest(policy_sha)
        native_batches.digest(installer_sha)
    with private_capture(workspace):
        approval, approval_sha256 = reviewed_baseline(cli, workspace)
        automatic = release == "current"
        pin = workspace / f"current-{approval_sha256}-{shard or 'all'}.json"
        saved = None
        prior = pin
        previous = None
        if follow_pin:
            require(automatic and defer_new and shard is None, "expected a scheduled channel sweep")
            pins = list(workspace.glob("current-*-all.json"))
            require(len(pins) <= 1, "ambiguous scheduled channel pins")
            if pins:
                prior = pins[0]
        if automatic:
            if prior.exists() or prior.is_symlink():
                saved = decode(read(prior, 4096))
                release = saved["release"]
                require(RELEASE.fullmatch(release), "invalid pinned release")
                revision = saved["source"]["revision"]
            else:
                release = release_locations.current_release()
                revision = release_locations.revision_at(release)
        release_root = workspace / release
        with private_capture(release_root):
            capture = release_root / "capture"
            with private_capture(capture):
                fresh = not (capture / "inputs" / "sources.jsonl").exists()
                if fresh:
                    require(saved is None, "missing pinned release capture")
                    with redirect_stdout(sys.stderr):
                        initialize(capture, release)
                source, _, _, ledger = release_inputs(capture / "inputs")
                require(source["release"] == BASE + release, "stored capture belongs to another release")
                generation = capture_generation(capture)
                if automatic:
                    require(source["revision"] == revision, "channel revision differs from captured release")
                ordering = None
                if follow_pin:
                    ordering = schedule.load(release_root, saved, source)
                    if fresh and prioritize:
                        require(ordering is None, "stale discovery order")
                        with TemporaryDirectory(dir=release_root) as temp:
                            tree = Path(temp) / "seed"
                            manifest = snapshot(capture, tree, approval, approval_sha256)
                            raw = plan_jobs.seed(tree, manifest, approval, approval_sha256, source)
                        checksum = digest(raw)
                        schedule.restore(raw, checksum, source)
                        replace_bytes(release_root / f"order-{checksum}.json", raw)
                        sync_directory(release_root)
                        ordering = raw, checksum
                if automatic:
                    selection = dict(release=release, source=source, generation=generation, inputs_sha256=ledger,
                                     approval_sha256=approval_sha256, shard=shard)
                    if ordering:
                        selection["order_sha256"] = ordering[1]
                    if saved is None:
                        # A sweep begins here. Earlier capture failures can retry channel resolution.
                        document(pin, selection)
                        # Ephemeral runners must persist a new pin before starting collection.
                        if defer_new:
                            return dict(source=source, approval_sha256=approval_sha256, complete=False,
                                        approved=False, prepared=True)
                    else:
                        old = saved["approval_sha256"]
                        require(re.fullmatch(r"[0-9a-f]{64}", old)
                                and prior.name == f"current-{old}-{shard or 'all'}.json"
                                and saved == dict(selection, approval_sha256=old), "pinned sweep identity changed")
                        if prior != pin:
                            previous = (release_root / f"scan-{old}-all-{generation}" / "state.json", old)
                progress = release_root / f"scan-{approval_sha256}-{shard or 'all'}-{generation}"
                with private_capture(progress):
                    result = advance(
                        capture, progress, output, approval, approval_sha256,
                        source=source, shard=shard, jobs=jobs, narinfos=narinfos, checks=checks, receipts=receipts,
                        previous=previous, ordering=ordering,
                    )
                if previous is not None and not result["complete"]:
                    document(pin, selection)
                if automatic and (previous is not None or result["complete"]):
                    prior.unlink()
                    sync_directory(workspace)
                return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("release", help="immutable nixpkgs release name or current to follow completed sweeps")
    parser.add_argument("workspace", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("cli", type=Path)
    parser.add_argument("--shard")
    parser.add_argument("--jobs", type=int, default=MAX_JOBS)
    parser.add_argument("--narinfos", type=int, default=64)
    parser.add_argument("--native", nargs=3, action="append", default=[], metavar=("SYSTEM", "POLICY_SHA", "INSTALLER_SHA"))
    parser.add_argument("--trusted", nargs=3, action="append", default=[], metavar=("SYSTEM", "RECEIPTS", "SHA256"))
    args = parser.parse_args()
    try:
        receipts = defaultdict(list)
        for system, path, sha in args.trusted:
            receipts[system].append((Path(path), sha))
        require(receipts.keys() <= {item[0] for item in args.native},
                "trusted receipts require one native check for each supplied system")
        result = run(args.release, args.workspace, args.output, args.cli.resolve(),
                     shard=args.shard, jobs=args.jobs, narinfos=args.narinfos, checks=args.native, receipts=receipts)
    except (http.client.HTTPException, KeyError, OSError, RuntimeError, TypeError, ValueError, subprocess.SubprocessError) as error:
        parser.exit(1, f"{parser.prog}: {error}\n")
    print(json.dumps(result, sort_keys=True))


if __name__ == "__main__":
    main()
