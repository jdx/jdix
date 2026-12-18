"""Paired native passes become an unsigned proposal, never a partial one."""

import json
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

from catalog.discovery import propose_new as propose
from tools import native_batches as native

NOW = 1_000_000


def pin(tool, system, version="1.0"):
    return dict(tool=tool, attr=tool, version=version, system=system, output="out",
                flake=dict(type="github", owner="NixOS", repo="nixpkgs", rev="a" * 40),
                store_path=f"/nix/store/{'0' * 32}-{tool}-{system}")


def worker(root, system, results, *, origin=7):
    policy = dict(system=system, timeout=60)
    policy_sha = native.sha(json.dumps(policy, sort_keys=True).encode())
    records = [dict(resolution=pin(tool, system, version), program=tool, closure={}) for tool, version, _ in results]
    plan = native.plan(records, policy_sha, native.sha(b"checker"), set(), 10)
    jobs = [job for batch in plan["batches"] for job in batch]
    outcome = {tool: ok for tool, _, ok in results}
    receipts = [dict(test_sha256=job["test_sha256"], passed=outcome[job["resolution"]["tool"]],
                     status=0 if outcome[job["resolution"]["tool"]] else 1, expires_at=NOW + 10) for job in jobs]
    directory = root / f"native-{system}-0-1"
    directory.mkdir()
    summary = dict(system=system, origin=dict(run=origin), manifest="m" * 64)
    for name, value in dict(summary=summary, plan=plan, policy=policy, receipts=receipts).items():
        (directory / f"{name}.json").write_text(json.dumps(value))
    return directory


class Propose(unittest.TestCase):
    def setUp(self):
        temp = TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)

    def test_only_new_tools_passing_everywhere_are_added(self):
        worker(self.root, "x86_64-linux", [("both", "1.0", True), ("linux", "1.0", True), ("old", "1.0", True),
                                           ("skew", "1.0", True), ("broken", "1.0", False)])
        worker(self.root, "aarch64-darwin", [("both", "1.0", True), ("old", "1.0", True),
                                             ("skew", "2.0", True), ("broken", "1.0", True)])
        found, origin = propose.passes(self.root, NOW)
        self.assertEqual(origin, (7, "m" * 64))
        added, skipped = propose.select(found, [{"preferred": pin("old", "x86_64-linux")}])
        self.assertEqual([[job["resolution"]["system"] for job in jobs] for jobs in added],
                         [["aarch64-darwin", "x86_64-linux"]])
        self.assertEqual(added[0][0]["resolution"]["tool"], "both")
        self.assertEqual(skipped, {"broken": "passed on one platform only", "linux": "passed on one platform only",
                                   "old": "already approved",
                                   "skew": "platforms differ in version, attribute or source"})

    def test_expired_or_rebound_receipts_never_count(self):
        directory = worker(self.root, "x86_64-linux", [("tool", "1.0", True)])
        worker(self.root, "aarch64-darwin", [("tool", "1.0", True)])
        self.assertEqual(propose.passes(self.root, NOW + 10)[0], {})
        plan = json.loads((directory / "plan.json").read_text())
        plan["batches"][0][0]["resolution"]["store_path"] = "/nix/store/" + "1" * 32 + "-other"
        (directory / "plan.json").write_text(json.dumps(plan))
        with self.assertRaisesRegex(ValueError, "does not bind"):
            propose.passes(self.root, NOW)

    def test_workers_from_different_checkpoints_are_refused(self):
        worker(self.root, "x86_64-linux", [("tool", "1.0", True)])
        worker(self.root, "aarch64-darwin", [("tool", "1.0", True)], origin=8)
        with self.assertRaisesRegex(ValueError, "different discovery"):
            propose.passes(self.root, NOW)

    def test_changed_policy_is_refused(self):
        directory = worker(self.root, "x86_64-linux", [("tool", "1.0", True)])
        (directory / "policy.json").write_text(json.dumps(dict(system="x86_64-linux", timeout=1)))
        with self.assertRaisesRegex(ValueError, "policy"):
            propose.passes(self.root, NOW)

    def test_proposal_keeps_every_approved_row_and_reports_identity(self):
        worker(self.root, "x86_64-linux", [("new", "1.0", True)])
        worker(self.root, "aarch64-darwin", [("new", "1.0", True)])
        (self.root / "run.json").write_text(json.dumps(dict(run=42)))
        discovery = self.root / "discovery"
        discovery.mkdir()
        (discovery / "origin.json").write_text(json.dumps(dict(run=7)))
        approved = [pin("old", "x86_64-linux"), {"preferred": pin("old", "aarch64-darwin")}]
        (self.root / "approved.json").write_text(json.dumps(approved))
        package = dict(attr="new", homepage="https://example.org/new", position="pkgs/by-name/ne/new/package.nix:3")
        source = dict(evaluation=5, revision="b" * 40)
        with patch.object(propose, "inventory", return_value=({"new": package}, source)):
            report = propose.propose(self.root, discovery, self.root / "approved.json", self.root / "out", NOW)
        proposed = json.loads((self.root / "out" / "proposed.json").read_text())
        self.assertEqual(proposed[:2], approved)
        self.assertEqual(sorted(row["system"] for row in proposed[2:]), ["aarch64-darwin", "x86_64-linux"])
        self.assertEqual((report["approved_rows"], report["proposed_rows"]), (2, 4))
        text = propose.body(report, "c" * 64, "d" * 64)
        self.assertIn("[new](https://github.com/NixOS/nixpkgs/blob/" + "b" * 40 + "/pkgs/by-name/ne/new/package.nix#L3)", text)
        self.assertIn("[https://example.org/new](https://example.org/new)", text)
        self.assertIn("Adds **1 tools**", text)
        (discovery / "origin.json").write_text(json.dumps(dict(run=8)))
        with self.assertRaisesRegex(ValueError, "discovery run mismatch"):
            propose.propose(self.root, discovery, self.root / "approved.json", self.root / "out2", NOW)

    def test_untrusted_links_are_not_rendered(self):
        report = dict(source={}, approved_rows=0, proposed_rows=1, verification_run=1, discovery_run=2, skipped={},
                      added=[dict(tool="x|y", version="1", attr="x", homepage="javascript:alert(1)", position="../x")])
        text = propose.body(report, "c" * 64, "d" * 64)
        self.assertIn("| x\\|y | 1 | x | javascript:alert(1) |", text)
        self.assertNotIn("](javascript", text)


    def test_only_trusted_first_attempts_on_main_are_used(self):
        def run(number, **changes):
            value = dict(id=number, path=propose.WORKFLOW, head_branch="main", event="workflow_run",
                         run_attempt=1, conclusion="success",
                         repository=dict(full_name="jdx/mise-pkg"), head_repository=dict(full_name="jdx/mise-pkg"))
            value.update(changes)
            return value

        runs = [run(9, run_attempt=2), run(8, head_branch="feature"), run(7, event="pull_request"),
                run(6, head_repository=dict(full_name="fork/mise-pkg")), run(5), run(4)]
        with patch.object(propose.scheduled, "api", return_value=dict(workflow_runs=runs)):
            self.assertEqual(propose.latest_run(), 5)
        with patch.object(propose.scheduled, "api", return_value=dict(workflow_runs=runs[:4])):
            self.assertIsNone(propose.latest_run())
        with patch.object(propose.scheduled, "api", return_value=runs[0]), self.assertRaises(ValueError):
            propose.verified_run(9)


if __name__ == "__main__":
    unittest.main()
