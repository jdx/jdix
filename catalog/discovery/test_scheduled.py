import hashlib
from io import BytesIO
import json
import os
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch
from zipfile import ZipFile

from catalog.discovery import scheduled


class Checkpoints(unittest.TestCase):
    def setUp(self):
        work = TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.root = Path(work.name) / "snapshot"
        self.current = dict(path=scheduled.WORKFLOW, workflow_id=7, run_number=2)
        repo = dict(full_name=scheduled.REPO)
        self.run = dict(self.current, id=11, repository=repo, head_repository=repo, head_branch="main",
                        event="schedule", run_number=1, run_attempt=1, conclusion="success", head_sha="abc")
        self.item = dict(id=4, name="discovery-11", expired=False, size_in_bytes=1, workflow_run=self.run)

    def responses(self):
        return [self.current, dict(total_count=1, workflow_runs=[self.run]), dict(total_count=1, artifacts=[self.item])]

    def test_a_repaired_job_counts_as_collected(self):
        workspace, report = self.root / "workspace", self.root / "report"
        workspace.mkdir(parents=True)
        result = dict(source=dict(release=scheduled.BASE + "nixpkgs-27.05pre1.0123456789ab"), complete=True,
                      attempted={"a": "http_404", "b": "http_404"}, repaired=["a"], retry_jobs=[])
        outcomes = {}
        with patch.object(scheduled.daily_scan, "run", return_value=result):
            _, signed = scheduled.collect_pages(workspace, report, "cli", None, outcomes=outcomes)
        self.assertEqual(signed, {"a"})
        self.assertEqual(outcomes, {"a": "signed_closure", "b": "http_404"})

    def test_identity(self):
        with patch.object(scheduled, "api", side_effect=self.responses()):
            self.assertEqual(scheduled.previous(22, 2), self.item)
        for target, field, value in [
            (self.run, "head_repository", dict(full_name="fork/mise-pkg")),
            (self.run, "head_branch", "other"), (self.run, "event", "pull_request"),
            (self.run, "workflow_id", 8), (self.run, "run_number", 3),
            (self.item, "expired", True), (self.item, "workflow_run", dict(id=12)),
        ]:
            with self.subTest(field=field), patch.dict(target, {field: value}):
                with patch.object(scheduled, "api", side_effect=self.responses()), self.assertRaises(ValueError):
                    scheduled.previous(22, 2)
        with patch.object(scheduled, "api", side_effect=[self.current, dict(total_count=0, workflow_runs=[])]):
            with self.assertRaisesRegex(ValueError, "restart"):
                scheduled.previous(22, 2)

    def test_all_modes_refuse_to_commit_behind_a_newer_success(self):
        newer = dict(self.run, id=33, run_number=3)
        runs = dict(total_count=2, workflow_runs=[newer, self.run])
        for mode in ({}, dict(restart=True), dict(recover=11)):
            produced = dict(total_count=1, artifacts=[self.item])
            with patch.object(scheduled, "api", side_effect=[self.current, runs, produced]):
                with self.assertRaisesRegex(ValueError, "newer"):
                    scheduled.previous(22, 2, **mode)
            skipped = dict(total_count=1, jobs=[dict(name="scan", conclusion="skipped")])
            replies = [self.current, runs, dict(total_count=0, artifacts=[]), skipped, produced]
            with patch.object(scheduled, "api", side_effect=replies):
                self.assertEqual(scheduled.previous(22, 2, **mode), None if mode.get("restart") else self.item)
        newer["conclusion"] = None
        with patch.object(scheduled, "api", side_effect=[self.current, runs]):
            self.assertIsNone(scheduled.previous(22, 2, restart=True))

    def test_paginate_past_a_full_page_without_checkpoints(self):
        failed = [dict(self.run, id=i+100, run_number=i, conclusion="failure") for i in range(101, 1, -1)]
        for mode in ({}, dict(recover=11)):
            replies = [dict(self.current, run_number=102), dict(total_count=101, workflow_runs=failed),
                       dict(total_count=101, workflow_runs=[self.run]), self.responses()[-1]]
            with patch.object(scheduled, "api", side_effect=replies) as api:
                self.assertEqual(scheduled.previous(300, 102, **mode), self.item)
                self.assertIn("&page=2", api.call_args_list[2].args[0])

    def test_same_second_reordered_across_pages_with_a_failed_rerun(self):
        newer = dict(self.run, id=33, run_number=103, created_at="2026-12-17T01:23:45Z")
        old = dict(self.run, run_number=101, created_at=newer["created_at"])
        failed = [dict(self.run, id=i + 100, run_number=i, conclusion="failure") for i in range(1, 100)]
        first = dict(total_count=101, workflow_runs=[old, *failed])
        last = dict(total_count=101, workflow_runs=[dict(newer, run_attempt=2, conclusion="failure")])
        current = dict(self.current, run_number=102)
        for mode in ({}, dict(restart=True), dict(recover=11)):
            replies = [current, first, last, newer, self.responses()[-1]]
            with patch.object(scheduled, "api", side_effect=replies):
                with self.assertRaisesRegex(ValueError, "newer"):
                    scheduled.previous(22, 102, **mode)
        # An overlapping insertion or deletion can repeat a page boundary.
        last["workflow_runs"] = [old]
        with patch.object(scheduled, "api", side_effect=[current, first, last]):
            with self.assertRaisesRegex(ValueError, "incomplete discovery history"):
                scheduled.previous(22, 102, restart=True)

    def test_reruns_cannot_hide_a_successful_restart_or_a_skipped_tick(self):
        current = dict(self.current, id=22, run_number=5)
        skipped = dict(self.run, id=12, run_number=2)
        runs = dict(total_count=5, workflow_runs=[
            current, dict(self.run, id=14, conclusion="failure"),
            dict(skipped, run_attempt=2), dict(self.run, run_attempt=2, conclusion="failure"),
            dict(self.run, id=10),
        ])
        replies = [current, runs, skipped, dict(total_count=0, artifacts=[]),
                   dict(total_count=1, jobs=[dict(name="scan", conclusion="skipped")]),
                   self.run, self.responses()[-1]]
        with patch.object(scheduled, "api", side_effect=replies) as api:
            self.assertEqual(scheduled.previous(22, 5), self.item)
            paths = [call.args[0] for call in api.call_args_list]
            self.assertNotIn("status=success", paths[1])
            self.assertEqual(paths[2:], ["runs/12/attempts/1", "runs/12/artifacts", "runs/12/attempts/1/jobs",
                                        "runs/11/attempts/1", "runs/11/artifacts"])

    def test_only_a_confirmed_skipped_scan_can_lack_an_artifact(self):
        current = dict(self.current, run_number=3)
        runs = dict(total_count=2, workflow_runs=[dict(self.run, id=12, run_number=2), self.run])
        for conclusion in ("skipped", "success"):
            jobs = dict(total_count=1, jobs=[dict(name="scan", conclusion=conclusion)])
            replies = [current, runs, dict(total_count=0, artifacts=[]), jobs, self.responses()[-1]]
            with patch.object(scheduled, "api", side_effect=replies):
                if conclusion == "skipped":
                    self.assertEqual(scheduled.previous(22, 3), self.item)
                else:
                    with self.assertRaisesRegex(ValueError, "recover_run"):
                        scheduled.previous(22, 3)

    @patch.dict(os.environ, GITHUB_RUN_ATTEMPT="1", GITHUB_RUN_ID="22", GITHUB_RUN_NUMBER="2",
                RECOVER_RUN="11", RESTART="false")
    def test_explicit_recovery_requires_dispatch_and_trusted_original(self):
        with patch.dict(os.environ, GITHUB_EVENT_NAME="schedule"), self.assertRaisesRegex(ValueError, "manual"):
            scheduled.restore(self.root.parent / "scheduled")
        with (
            patch.dict(os.environ, GITHUB_EVENT_NAME="workflow_dispatch", RESTART="true"),
            self.assertRaisesRegex(ValueError, "either"),
        ):
            scheduled.restore(self.root.parent / "ambiguous")
        with patch.object(scheduled, "api", side_effect=self.responses()):
            self.assertEqual(scheduled.previous(22, 2, recover=11), self.item)
        for overrides in [dict(head_branch="other"), dict(workflow_id=8), dict(conclusion="failure"), dict(id=9)]:
            runs = dict(total_count=1, workflow_runs=[dict(self.run, **overrides)])
            with patch.object(scheduled, "api", side_effect=[self.current, runs]):
                with self.assertRaises(ValueError):
                    scheduled.previous(22, 2, recover=11)

    def archive(self, path, *, data=b"seed"):
        buf = BytesIO()
        with ZipFile(buf, "w") as bundle:
            bundle.writestr("checkpoint.json", json.dumps({"files": {path: hashlib.sha256(b"seed").hexdigest()}}))
            bundle.writestr(path, data)
            bundle.writestr("report/result.json", b"obsolete")
        return buf.getvalue()

    @patch.dict(os.environ, GITHUB_RUN_ATTEMPT="1", GITHUB_RUN_ID="22", GITHUB_RUN_NUMBER="2", RESTART="false", RECOVER_RUN="")
    def test_restore(self):
        data = self.archive("workspace/capture/.generation")
        self.item.update(size_in_bytes=len(data), digest="sha256:" + hashlib.sha256(data).hexdigest())

        def download(command, *, stdout, check):
            self.assertEqual(command[-1], "repos/jdx/mise-pkg/actions/artifacts/4/zip")
            stdout.write(data)

        with patch.object(scheduled, "api", side_effect=self.responses() * 2):
            with patch.object(scheduled.subprocess, "run", side_effect=download):
                with patch.dict(self.item, digest="sha256:" + "0" * 64), self.assertRaisesRegex(ValueError, "digest"):
                    scheduled.restore(self.root.parent / "bad")
                scheduled.restore(self.root)
        marker = self.root / "workspace/capture/.generation"
        self.assertEqual(marker.read_bytes(), b"seed")
        self.assertEqual(marker.parent.stat().st_mode & 0o077, 0)
        self.assertFalse((self.root / "report").exists())

    def test_reject_incomplete_or_escaping_entries(self):
        for index, path in enumerate(("workspace/../../outside", "/outside", "workspace/missing")):
            with self.subTest(path=path), self.assertRaises(ValueError):
                scheduled.unpack(BytesIO(self.archive(path, data=b"changed")), self.root / str(index))
        self.assertFalse((self.root.parent / "outside").exists())

    def test_finished_retry_still_obeys_transport_and_time_limits(self):
        workspace = self.root / "workspace"
        workspace.mkdir(parents=True)
        report = self.root / "report"
        for other in ("http_429", "transport_failure_hydra.nixos.org", "http_503", "unsuccessful_build",
                      "request_budget_cache.nixos.org", "deadline"):
            pending = ["failed"]
            if other in ("unsuccessful_build", "request_budget_cache.nixos.org"):
                pending.append("other")
            page = dict(source=dict(release=scheduled.BASE + "nixpkgs-27.05pre1.0123456789ab"),
                        complete=False, attempted={"failed": "finished_build_failure",
                                                   "other": "signed_closure" if other == "deadline" else other},
                        pending_jobs=pending, retry_jobs=pending if other == "unsuccessful_build" else ["failed"])
            with (
                self.subTest(other=other),
                patch.object(scheduled.daily_scan, "run", return_value=page) as scan,
                patch.object(scheduled, "time") as clock,
            ):
                clock.time.side_effect = [900, 1200 if other == "deadline" else 901]
                latest, signed = scheduled.collect_pages(workspace, report, None, started=0)
                self.assertEqual(latest, page)
                self.assertEqual(signed, {"other"} if other == "deadline" else set())
                self.assertEqual(scan.call_count, 1)

    def test_stop_at_throttle_completion_or_page_limit(self):
        def page(release, workspace, report, cli, **options):
            self.assertTrue(options["defer_new"])
            self.assertTrue(options["follow_pin"])
            self.assertEqual((options["jobs"], options["narinfos"]), (20, 128))
            workspace.mkdir(exist_ok=True)
            (workspace / "progress").write_text("saved")
            report.mkdir()
            return dict(source=dict(release=scheduled.BASE + "nixpkgs-27.05pre1.0123456789ab"),
                        complete=complete, attempted={f"job{scan.call_count}": outcome},
                        repaired=["repaired"] if scan.call_count == 1 else [], retry_jobs=[])

        for complete, outcome, calls in [(False, "http_429", 1), (True, "signed_closure", 1),
                                         (False, "signed_closure", scheduled.PAGES)]:
            root = self.root / str(calls) / outcome
            root.mkdir(parents=True)
            job_summary = self.root / f"summary-{calls}-{outcome}.md"
            with patch.object(scheduled.daily_scan, "run", side_effect=page) as scan:
                scheduled.scan(root, None, step_summary=job_summary)
                self.assertEqual(scan.call_count, calls)
                # The job page explains every page's outcomes, outside the checkpoint.
                text = job_summary.read_text()
                # The first page's repaired job also counts as collected.
                collected = calls + (outcome == "signed_closure")
                self.assertIn(f"| `{outcome.replace('_', chr(92) + '_')}` | {collected} |", text)
                self.assertNotIn("- repaired:", text)
                self.assertNotIn("summary", "".join(p.name for p in root.rglob("*")))
                checkpoint = json.loads((root / "checkpoint.json").read_bytes())
                expected = [f"job{i + 1}" for i in range(calls)] if outcome == "signed_closure" else []
                self.assertEqual(checkpoint["signed_jobs"], sorted(expected + ["repaired"]))

        root = self.root / "slow"
        root.mkdir()
        with (
            patch.object(scheduled.daily_scan, "run", side_effect=page) as scan,
            patch.object(scheduled, "time") as clock,
        ):
            complete, outcome = False, "signed_closure"
            clock.time.side_effect = [900, 1200]
            scheduled.scan(root, None, started=0)
            self.assertEqual(scan.call_count, 1)
            self.assertTrue((root / "report").is_dir())
            self.assertTrue((root / "checkpoint.json").exists())
