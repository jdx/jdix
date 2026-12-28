"""Paired native passes become an unsigned proposal, never a partial one."""

import json
from pathlib import Path
from tempfile import TemporaryDirectory
import time
import unittest
from unittest.mock import patch

from catalog.discovery import propose_new as propose
from tools import native_batches as native

NOW = 1_000_000


def pin(tool, system, version="1.0"):
    return dict(tool=tool, attr=tool, version=version, system=system, output="out",
                flake=dict(type="github", owner="NixOS", repo="nixpkgs", rev="a" * 40),
                store_path=f"/nix/store/{'0' * 32}-{tool}-{system}")


def worker(root, system, results, *, origin=7, expires=NOW + 10):
    policy = dict(system=system, timeout=60)
    policy_sha = native.sha(json.dumps(policy, sort_keys=True).encode())
    records = [dict(resolution=pin(tool, system, version), program=tool, closure={}) for tool, version, _ in results]
    plan = native.plan(records, policy_sha, native.sha(b"checker"), set(), 10)
    jobs = [job for batch in plan["batches"] for job in batch]
    outcome = {tool: ok for tool, _, ok in results}
    receipts = [dict(test_sha256=job["test_sha256"], passed=outcome[job["resolution"]["tool"]],
                     status=0 if outcome[job["resolution"]["tool"]] else 1, expires_at=expires) for job in jobs]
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
        worker(self.root, "aarch64-linux", [("both", "1.0", True), ("old", "1.0", True),
                                            ("skew", "1.0", True), ("broken", "1.0", True)])
        worker(self.root, "aarch64-darwin", [("both", "1.0", True), ("old", "1.0", True),
                                             ("skew", "2.0", True), ("broken", "1.0", True)])
        found, origin = propose.passes(self.root, NOW)
        self.assertEqual(origin, (7, "m" * 64))
        added, skipped = propose.select(found, [{"preferred": pin("old", "x86_64-linux")}])
        self.assertEqual([[job["resolution"]["system"] for job in jobs] for jobs in added],
                         [["aarch64-darwin", "aarch64-linux", "x86_64-linux"]])
        self.assertEqual(added[0][0]["resolution"]["tool"], "both")
        self.assertEqual(skipped, {"broken": "did not pass on all platforms", "linux": "did not pass on all platforms",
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

    def verification(self, number, *workers):
        directory = self.root / "evidence" / str(number)
        directory.mkdir(parents=True)
        (directory / "run.json").write_text(json.dumps(dict(run=number)))
        for system, results, origin in workers:
            worker(directory, system, results, origin=origin)
        return directory

    def test_proposal_keeps_every_approved_row_and_reports_identity(self):
        self.verification(42, ("x86_64-linux", [("new", "1.0", True)], 7),
                          ("aarch64-linux", [("new", "1.0", True)], 7),
                          ("aarch64-darwin", [("new", "1.0", True)], 7))
        discovery = self.root / "discovery"
        (discovery / "7").mkdir(parents=True)
        (discovery / "7" / "origin.json").write_text(json.dumps(dict(run=7)))
        approved = [pin("old", "x86_64-linux"), {"preferred": pin("old", "aarch64-darwin")}]
        (self.root / "approved.json").write_text(json.dumps(approved))
        package = dict(attr="new", homepage="https://example.org/new", position="pkgs/by-name/ne/new/package.nix:3")
        source = dict(evaluation=5, revision="b" * 40)
        fetched = []
        with patch.object(propose, "inventory", return_value=({"new": package}, source)):
            report = propose.propose(self.root / "evidence", discovery, self.root / "approved.json",
                                     self.root / "out", NOW, fetch_discovery=lambda *a: fetched.append(a))
        self.assertEqual(fetched, [])
        proposed = json.loads((self.root / "out" / "proposed.json").read_text())
        self.assertEqual(proposed[:2], approved)
        self.assertEqual(sorted(row["system"] for row in proposed[2:]), ["aarch64-darwin", "aarch64-linux", "x86_64-linux"])
        self.assertEqual((report["approved_rows"], report["proposed_rows"]), (2, 5))
        self.assertEqual((report["verification_runs"], report["added"][0]["discovery_run"]), ([42], 7))
        text = propose.body(report, "c" * 64, "d" * 64)
        self.assertIn("[`new`](https://github.com/NixOS/nixpkgs/blob/" + "b" * 40 + "/pkgs/by-name/ne/new/package.nix#L3)", text)
        self.assertIn("[`https://example.org/new`](https://example.org/new)", text)
        self.assertIn("Hydra evaluation `5`, nixpkgs `bbbbbbbbbbbb`", text)
        self.assertIn("Adds **1 tools**", text)
        (discovery / "7" / "origin.json").write_text(json.dumps(dict(run=8)))
        with self.assertRaisesRegex(ValueError, "discovery run mismatch"):
            propose.propose(self.root / "evidence", discovery, self.root / "approved.json", self.root / "out2", NOW)

    def test_the_latest_check_wins_whatever_the_run_numbers(self):
        # Run 41 finished last and checked b 2.0 on both platforms after run
        # 43 checked b 1.0 on Linux.
        directory = self.root / "evidence" / "41"
        directory.mkdir(parents=True)
        (directory / "run.json").write_text(json.dumps(dict(run=41)))
        for system in ("x86_64-linux", "aarch64-linux", "aarch64-darwin"):
            worker(directory, system, [("b", "2.0", True)], expires=NOW + 50)
        directory = self.root / "evidence" / "43"
        directory.mkdir()
        (directory / "run.json").write_text(json.dumps(dict(run=43)))
        worker(directory, "x86_64-linux", [("b", "1.0", True)], origin=8, expires=NOW + 20)
        found, origins = propose.gather(self.root / "evidence", NOW)
        self.assertEqual({key: job["resolution"]["version"] for key, job in found.items()},
                         {("b", "x86_64-linux"): "2.0", ("b", "aarch64-linux"): "2.0", ("b", "aarch64-darwin"): "2.0"})
        self.assertNotIn("checked_until", found[("b", "x86_64-linux")])
        self.assertEqual([jobs[0]["resolution"]["tool"] for jobs in propose.select(found, [])[0]], ["b"])

    def test_the_checkpoint_of_every_current_pass_is_fetched(self):
        # Run 40's checkpoint 6 only has a tool that is already approved.
        self.verification(40, ("x86_64-linux", [("old", "1.0", True)], 6),
                          ("aarch64-linux", [("old", "1.0", True)], 6),
                          ("aarch64-darwin", [("old", "1.0", True)], 6))
        self.verification(42, ("x86_64-linux", [("new", "1.0", True)], 7),
                          ("aarch64-linux", [("new", "1.0", True)], 7),
                          ("aarch64-darwin", [("new", "1.0", True)], 7))
        (self.root / "approved.json").write_text(json.dumps([pin("old", "x86_64-linux")]))
        fetched = []

        def fetch(origin, checkout):
            fetched.append(origin)
            checkout.mkdir()
            (checkout / "origin.json").write_text(json.dumps(dict(run=origin)))

        (self.root / "discovery").mkdir()
        with patch.object(propose, "inventory", return_value=({}, {})):
            report = propose.propose(self.root / "evidence", self.root / "discovery", self.root / "approved.json",
                                     self.root / "out", NOW, fetch_discovery=fetch)
        self.assertEqual(fetched, [7, 6])
        self.assertEqual([item["tool"] for item in report["added"]], ["new"])

    def test_a_tool_whose_checkpoint_expired_is_skipped_alone(self):
        self.verification(40, ("x86_64-linux", [("gone", "1.0", True)], 6),
                          ("aarch64-linux", [("gone", "1.0", True)], 6),
                          ("aarch64-darwin", [("gone", "1.0", True)], 6))
        self.verification(42, ("x86_64-linux", [("new", "1.0", True)], 7),
                          ("aarch64-linux", [("new", "1.0", True)], 7),
                          ("aarch64-darwin", [("new", "1.0", True)], 7))
        (self.root / "approved.json").write_text(json.dumps([]))

        def fetch(origin, checkout):
            if origin == 6:
                return False
            checkout.mkdir()
            (checkout / "origin.json").write_text(json.dumps(dict(run=origin)))
            return True

        (self.root / "discovery").mkdir()
        with patch.object(propose, "inventory", return_value=({}, {})):
            report = propose.propose(self.root / "evidence", self.root / "discovery", self.root / "approved.json",
                                     self.root / "out", NOW, fetch_discovery=fetch)
        self.assertEqual([item["tool"] for item in report["added"]], ["new"])
        self.assertEqual(report["skipped"], {"gone": "discovery checkpoint expired"})
        proposed = json.loads((self.root / "out" / "proposed.json").read_text())
        self.assertEqual({row["tool"] for row in proposed}, {"new"})

    def test_another_platforms_checkpoint_describes_a_tool(self):
        # Linux passed from checkpoint 8, which expired; Apple from 6, which
        # is retained. Either describes the same pin, so 6 is used.
        self.verification(40, ("aarch64-darwin", [("new", "1.0", True)], 6),
                          ("aarch64-linux", [("new", "1.0", True)], 6))
        self.verification(42, ("x86_64-linux", [("new", "1.0", True)], 8))
        (self.root / "approved.json").write_text(json.dumps([]))
        fetched = []

        def fetch(origin, checkout):
            fetched.append(origin)
            if origin == 8:
                return False
            checkout.mkdir()
            (checkout / "origin.json").write_text(json.dumps(dict(run=origin)))
            return True

        (self.root / "discovery").mkdir()
        with patch.object(propose, "inventory", return_value=({}, {})):
            report = propose.propose(self.root / "evidence", self.root / "discovery", self.root / "approved.json",
                                     self.root / "out", NOW, fetch_discovery=fetch)
        self.assertEqual(fetched, [8, 6])
        self.assertEqual([(item["tool"], item["discovery_run"]) for item in report["added"]], [("new", 6)])
        self.assertEqual(report["skipped"], {})

    def test_a_checkpoint_that_replays_differently_never_counts(self):
        # Checkpoint 6 comes from before a rule change and has no tool to add,
        # but its newer pass of "mixed" on Linux would hide the one from 7.
        both = ("x86_64-linux", "aarch64-linux", "aarch64-darwin")
        self.verification(41, *((system, [("new", "1.0", True), ("mixed", "1.0", True)], 7) for system in both))
        directory = self.root / "evidence" / "42"
        directory.mkdir()
        (directory / "run.json").write_text(json.dumps(dict(run=42)))
        worker(directory, "x86_64-linux", [("stale", "1.0", True), ("mixed", "2.0", True)], origin=6, expires=NOW + 50)
        (self.root / "approved.json").write_text(json.dumps([]))
        for origin in (6, 7):
            (self.root / "discovery" / str(origin)).mkdir(parents=True)
            (self.root / "discovery" / str(origin) / "origin.json").write_text(json.dumps(dict(run=origin)))

        def inventory(checkout):
            if checkout.name == "6":
                raise propose.ReplayChanged("discovery replay differs from checkpoint")
            return {}, {}

        with patch.object(propose, "inventory", side_effect=inventory):
            report = propose.propose(self.root / "evidence", self.root / "discovery", self.root / "approved.json",
                                     self.root / "out", NOW)
        self.assertEqual({item["tool"]: item["discovery_run"] for item in report["added"]}, {"new": 7, "mixed": 7})
        self.assertEqual({item["version"] for item in report["added"]}, {"1.0"})
        self.assertEqual(report["changed_origins"], [6])
        self.assertIn("replay their metadata differently: discovery [6]", propose.body(report, "c" * 64, "d" * 64))
        # Any other problem with a checkpoint still stops the proposal.
        with patch.object(propose, "inventory", side_effect=ValueError("digest")), self.assertRaisesRegex(ValueError, "digest"):
            propose.propose(self.root / "evidence", self.root / "discovery", self.root / "approved.json",
                            self.root / "again", NOW)

    def test_only_an_expired_or_missing_checkpoint_is_skipped(self):
        def listed(**item):
            return dict(artifacts=[dict(name="discovery-6", expired=False) | item])

        for artifacts in (listed(expired=True), listed(name="other"), dict(artifacts=[])):
            with (patch.object(propose.scheduled, "api", return_value=artifacts),
                  patch.object(propose.native_plan, "fetch") as fetch):
                self.assertIs(propose.fetch_checkpoint(6, self.root / "6"), False)
            fetch.assert_not_called()
        with (patch.object(propose.scheduled, "api", return_value=listed()),
              patch.object(propose.native_plan, "fetch", side_effect=ValueError("digest")) as fetch,
              self.assertRaisesRegex(ValueError, "digest")):
            propose.fetch_checkpoint(6, self.root / "6")

    def test_newer_runs_win_and_older_runs_still_contribute(self):
        # The older run verified a full page from checkpoint 7; a newer retry
        # from checkpoint 8 rechecked only one tool on Linux.
        self.verification(41, ("x86_64-linux", [("a", "1.0", True), ("b", "1.0", True)], 7),
                 ("aarch64-linux", [("a", "1.0", True), ("b", "1.0", True)], 7),
                 ("aarch64-darwin", [("a", "1.0", True), ("b", "1.0", True)], 7))
        self.verification(43, ("x86_64-linux", [("b", "2.0", True)], 8))
        found, origins = propose.gather(self.root / "evidence", NOW)
        self.assertEqual({key: job["resolution"]["version"] for key, job in found.items()},
                         {("a", "x86_64-linux"): "1.0", ("a", "aarch64-linux"): "1.0", ("a", "aarch64-darwin"): "1.0",
                          ("b", "x86_64-linux"): "2.0", ("b", "aarch64-linux"): "1.0", ("b", "aarch64-darwin"): "1.0"})
        self.assertEqual(origins[("b", "x86_64-linux")], 8)
        added, skipped = propose.select(found, [])
        self.assertEqual([jobs[0]["resolution"]["tool"] for jobs in added], ["a"])
        self.assertEqual(skipped, {"b": "platforms differ in version, attribute or source"})

    def test_untrusted_links_are_not_rendered(self):
        report = dict(approved_rows=0, proposed_rows=1, verification_runs=[1], skipped={},
                      added=[dict(tool="x|y", version="1", attr="x", homepage="javascript:alert(1)", position="../x",
                                  discovery_run=2, evaluation=None, revision="")])
        text = propose.body(report, "c" * 64, "d" * 64)
        self.assertIn("| `x¦y` | `1` | `x` | `javascript:alert(1)` |", text)
        self.assertNotIn("](javascript", text)

    def test_only_recent_trusted_first_attempts_on_main_are_used(self):
        now = 1_800_000_000

        def listed(runs, total=None):
            return dict(workflow_runs=runs, total_count=len(runs) if total is None else total)

        def run(number, age=3600, **changes):
            created = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(now - age))
            value = dict(id=number, path=propose.WORKFLOW, head_branch="main", event="workflow_run",
                         run_attempt=1, conclusion="success", created_at="2000-01-01T00:00:00Z", updated_at=created,
                         repository=dict(full_name="jdx/jdix"), head_repository=dict(full_name="jdx/jdix"))
            value.update(changes)
            return value

        runs = [run(9, run_attempt=2), run(8, head_branch="feature"), run(7, event="pull_request"),
                run(6, head_repository=dict(full_name="fork/mise-pkg")), run(5), run(4, event="workflow_dispatch"),
                run(3, age=propose.RECEIPT_SECONDS + 1)]
        with patch.object(propose.scheduled, "api", return_value=listed(runs)):
            self.assertEqual(propose.recent_runs(now), [5, 4])
        # Full pages of runs without current passes, even ones created long
        # ago, lead to the next page: a run created before the window may
        # have finished inside it.
        busy = [run(1000 + i, run_attempt=2) for i in range(100)]
        stale = [run(2000 + i, age=propose.RECEIPT_SECONDS + 60) for i in range(100)]
        delayed = [run(2)]
        with patch.object(propose.scheduled, "api", side_effect=[listed(busy, 201), listed(stale, 201),
                                                                 listed(delayed, 201)]) as api:
            self.assertEqual(propose.recent_runs(now), [2])
        self.assertIn("page=3", api.call_args.args[0])
        since = time.gmtime(now - propose.RECEIPT_SECONDS - propose.RUN_LIFETIME_SECONDS)
        self.assertIn("created=%3E%3D" + time.strftime("%Y-%m-%dT%H:%M:%SZ", since), api.call_args.args[0])
        # A run that finished mid-listing repeats one run on the next page and
        # pushes another past it: the duplicate is dropped and the listing,
        # short of the API's count, is read again.
        shifted = [listed(busy, total=101), listed([busy[-1]], total=101),
                   listed(busy, total=101), listed([run(2)], total=101)]
        with patch.object(propose.scheduled, "api", side_effect=shifted) as api:
            self.assertEqual(propose.recent_runs(now), [2])
        self.assertEqual(api.call_count, 4)
        with (patch.object(propose.scheduled, "api", return_value=listed([run(2)], total=5)),
              self.assertRaisesRegex(ValueError, "kept changing")):
            propose.recent_runs(now)
        # A later page that comes back empty counting zero does not lower the
        # count page 1 reported, and more than the cap fails at once.
        emptied = [listed(busy, total=150), listed([], total=0)]
        with (patch.object(propose.scheduled, "api", side_effect=emptied * 3),
              self.assertRaisesRegex(ValueError, "kept changing")):
            propose.recent_runs(now)
        with (patch.object(propose.scheduled, "api", return_value=listed(busy, total=2500)) as api,
              self.assertRaisesRegex(ValueError, "too many verification runs")):
            propose.recent_runs(now)
        self.assertEqual(api.call_count, 1)
        with patch.object(propose.scheduled, "api", return_value=runs[0]), self.assertRaises(ValueError):
            propose.verified_run(9)

    def test_a_run_without_workers_is_skipped_unless_requested(self):
        verified = dict(id=5, head_sha="a" * 40)
        artifacts = dict(total_count=1, artifacts=[dict(name="native-inputs-1")])
        with (patch.object(propose, "verified_run", return_value=verified),
              patch.object(propose.scheduled, "api", return_value=artifacts)):
            self.assertFalse(propose.fetch(5, self.root / "5", required=False))
            self.assertFalse((self.root / "5").exists())
            with self.assertRaisesRegex(ValueError, "no worker evidence"):
                propose.fetch(5, self.root / "5")

    def test_budget_uses_the_publishers_capture_over_every_row(self):
        rows = [pin("old", "x86_64-linux"), {"preferred": pin("new", "aarch64-darwin")}]
        (self.root / "proposed.json").write_text(json.dumps(rows))
        seen = []

        def capture(resolutions, dest):
            seen.extend(r["tool"] for r in resolutions)
            dest.mkdir()
            raise ValueError(f"catalog capture exceeds {propose.refresh.MAX_OBJECTS} objects")

        with patch.object(propose.refresh, "capture", side_effect=capture), \
                self.assertRaisesRegex(ValueError, "exceeds"):
            propose.budget(self.root / "proposed.json")
        self.assertEqual(seen, ["old", "new"])


if __name__ == "__main__":
    unittest.main()
