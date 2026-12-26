"""Which pull requests may merge without a person, and which job merges them."""

import base64
from datetime import datetime, timezone
import json
from pathlib import Path
import re
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

from catalog import merge, rows
from catalog.discovery import listed, test_candidates
from catalog.discovery.test_candidates import encode, pin

ROOT = Path(__file__).resolve().parents[2]
NOW = datetime(2027, 1, 12, 12, tzinfo=timezone.utc)


class Recheck(unittest.TestCase):
    """The rows are worked out again from a synthetic release, Hydra and cache."""

    observe, mark_job, narinfo = test_candidates.Replay.observe, test_candidates.Replay.mark_job, test_candidates.Replay.narinfo

    def setUp(self):
        test_candidates.Replay.setUp(self)
        self.old = self.root / "old"
        # Both systems of the tool "new" are built and signed.
        self.mac = "/nix/store/" + "4" * 32 + "-new-1.2"
        self.narinfo(self.new, [])

    def rederive(self, when=NOW, committed="2027-01-02T00:00:00Z", results=None, wanted=("new",)):
        pins = [pin("new", system, self.revision, self.new) for system in sorted(listed.SYSTEMS)]

        def initialize(root, name):
            self.assertEqual(name, self.release)
            (root / "inputs").mkdir()
            (root / "inputs" / "commit.json").write_bytes(encode(dict(committer=dict(date=committed))))

        hint = dict(program="new")
        with (patch.object(merge.collect, "initialize", side_effect=initialize),
              patch.object(merge.collect, "collect", side_effect=lambda root, jobs, budget: results or dict.fromkeys(jobs, "signed_closure")),
              patch.object(merge, "release_inputs", return_value=(dict(evaluation=8), {91}, {"packages.json.br": b"", "store-paths.xz": b""}, "")),
              patch.object(merge, "packages", return_value={"new": {}}), patch.object(merge, "store_paths", return_value={}),
              patch.object(merge.collect, "Capture"), patch.object(merge, "package_hint", return_value=hint),
              patch.object(merge.candidates, "build_evidence", return_value=({}, {})),
              patch.object(merge.candidates, "resolve", side_effect=pins)):
            return merge.rederive(self.root / f"fresh-{len(list(self.root.iterdir()))}", self.release, list(wanted), when)

    def test_only_a_current_release_counts(self):
        self.assertEqual([row["system"] for row in self.rederive()], sorted(listed.SYSTEMS))
        with self.assertRaisesRegex(ValueError, "less than 3 days old"):
            self.rederive(when=datetime(2027, 1, 4, tzinfo=timezone.utc))
        self.rederive(when=datetime(2027, 2, 1, tzinfo=timezone.utc))
        with self.assertRaisesRegex(ValueError, "is 30 days old, and new tools need one of at most 30 days; .* channel is stuck"):
            self.rederive(when=datetime(2027, 2, 1, 0, 1, tzinfo=timezone.utc))
        with self.assertRaisesRegex(ValueError, "not signed on both"):
            self.rederive(results={"new.x86_64-linux": "signed_closure", "new.aarch64-darwin": "unsuccessful_build"})
        with self.assertRaisesRegex(ValueError, "invalid nixpkgs release"):
            merge.rederive(self.root / "x", "../other", ["new"], NOW)

    def test_a_row_that_the_release_does_not_have_is_refused(self):
        good = [pin("new", system, self.revision, self.new) for system in ("x86_64-linux", "aarch64-darwin")]
        old = pin("demo", self.system, self.revision, self.demo)

        def check(new, additions=True):
            with (patch.object(rows, "approved", return_value=json.dumps([old, *new]).encode()),
                  patch.object(rows, "additions", return_value=additions), patch.object(merge, "limited"),
                  patch.object(merge, "rederive", return_value=good[::-1])):
                merge.check(Path("cli"), self.root, self.release, ["new"], NOW)

        check(good)
        for change in (dict(store_path="/nix/store/" + "5" * 32 + "-new-1.0"), dict(version="1.0"),
                       dict(flake=dict(good[0]["flake"], rev="b" * 40))):
            with self.subTest(change), self.assertRaisesRegex(ValueError, "differs from the nixpkgs release"):
                check([good[0] | change, good[1]])
        with self.assertRaisesRegex(ValueError, "differs"):
            check(good[:1])
        with self.assertRaisesRegex(ValueError, "more than the listed"):
            check(good, additions=False)


class Limit(unittest.TestCase):
    def limited(self, wanted, today, yesterday):
        def tools(review, store):
            return set(yesterday if review.name == "yesterday.json" else today)

        with TemporaryDirectory() as temp, patch.object(rows, "tools", side_effect=tools), \
                patch.object(merge, "before", return_value=b"{}"):
            merge.limited(wanted, NOW, Path(temp))

    def test_the_daily_maximum_counts_every_new_tool(self):
        old = {"jq"}
        wanted = [f"new{i}" for i in range(20)]
        self.limited(wanted, old, old)
        self.limited(wanted, old | {f"hand{i}" for i in range(5)}, old)
        with self.assertRaisesRegex(ValueError, "26 new tools in 24 hours exceed the maximum of 25"):
            self.limited(wanted, old | {f"hand{i}" for i in range(6)}, old)
        # Tools that left the index meanwhile make no room.
        with self.assertRaises(ValueError):
            self.limited(wanted, {f"hand{i}" for i in range(6)}, {f"gone{i}" for i in range(9)})

    def test_the_merged_commit_has_only_the_checked_rows(self):
        head, review = "a" * 40, '{"root": 1}'
        content = dict(content=base64.b64encode(b'{\n  "root": 1\n}\n').decode())
        rows_only = dict(filename="catalog/review.json", status="modified")

        def check(files, content=content, head=head):
            with patch.object(merge, "github", side_effect=[dict(files=files), content]) as api:
                merge.only_rows(head, review)
            return [call.args[0] for call in api.call_args_list]

        self.assertEqual(check([rows_only]), [f"compare/main...{head}", f"contents/catalog/review.json?ref={head}"])
        for files in ([], [rows_only, dict(filename=".buildkite/pipeline.yml", status="modified")],
                      [dict(rows_only, status="renamed")]):
            with self.subTest(files), self.assertRaisesRegex(ValueError, "other files"):
                check(files)
        with self.assertRaisesRegex(ValueError, "not the ones"):
            check([rows_only], dict(content=base64.b64encode(b'{"root": 2}').decode()))
        with self.assertRaisesRegex(ValueError, "invalid proposal commit"):
            check([rows_only], head="main")

    def test_yesterday_comes_from_main(self):
        content = dict(content=base64.b64encode(b"review").decode())
        with patch.object(merge, "github", side_effect=[[dict(sha="a" * 40)], content]) as api:
            self.assertEqual(merge.before(NOW), b"review")
        self.assertEqual([call.args[0] for call in api.call_args_list], [
            "commits?sha=main&path=catalog/review.json&until=2027-01-11T12:00:00Z&per_page=1",
            "contents/catalog/review.json?ref=" + "a" * 40])
        for commits in ([], [dict(sha="main")]):
            with patch.object(merge, "github", return_value=commits), self.assertRaises(ValueError):
                merge.before(NOW)


class Jobs(unittest.TestCase):
    """Only two jobs merge, and neither can take the other's pull request."""

    def job(self, workflow, name):
        text = (ROOT / ".github/workflows" / workflow).read_text().split("\njobs:\n")[1]
        return re.search(rf"^  {name}:\n((?:(?:    .*|)(?:\n|\Z))+)", text, re.M)[1]

    def test_each_job_merges_only_the_proposal_of_its_own_run(self):
        merging = {}
        for path in (ROOT / ".github/workflows").glob("nix-*.yml"):
            merging[path.name] = path.read_text().count("gh pr merge")
        self.assertEqual({name for name, count in merging.items() if count}, {"nix-index.yml", "nix-propose.yml"})
        self.assertEqual((merging["nix-index.yml"], merging["nix-propose.yml"]), (1, 1))
        bump = self.job("nix-index.yml", "merge-bump")
        self.assertIn("NUMBER: ${{ needs.discover.outputs.bump }}", bump)
        discover = self.job("nix-index.yml", "discover")
        self.assertIn("bump: ${{ steps.changes.outputs.routine == 'true' && steps.propose.outputs.number || '' }}", discover)
        self.assertIn('--match-head-commit "$HEAD"', bump)

    def test_the_merge_job_needs_fresh_results_and_the_switch(self):
        job = self.job("nix-propose.yml", "merge")
        condition = " ".join(job.split("runs-on")[0].split())
        for part in ("needs: [propose, reinstall, recheck]", "github.ref == 'refs/heads/main'", "inputs.tools != ''",
                     "vars.NIX_NEW_TOOLS_MERGE == 'true'", "needs.propose.result == 'success'",
                     "needs.reinstall.result == 'success'", "needs.recheck.result == 'success'"):
            self.assertIn(part, condition)
        self.assertNotIn("||", condition)
        self.assertIn("permissions:\n      contents: write\n      pull-requests: write\n    steps:", job)
        for word in ("secrets.", "environment:", "uses:", "outputs.release", "verify"):
            self.assertNotIn(word, job)
        self.assertIn('--auto --squash --match-head-commit "$HEAD"', job)

    def test_nothing_from_an_installing_job_reaches_the_decision(self):
        for name in ("reinstall", "recheck"):
            job = self.job("nix-propose.yml", name)
            condition = " ".join(job.split("runs-on")[0].split())
            for part in ("needs: propose", "inputs.tools != ''", "vars.NIX_NEW_TOOLS_MERGE == 'true'"):
                self.assertIn(part, condition)
            self.assertIn("permissions:\n      contents: read\n    steps:", job)
            for word in ("secrets.", "environment:", "artifact:", "actions/upload", "actions/download", "gh api",
                         "needs.verify", "needs.collect", "continue-on-error", "outputs:"):
                self.assertNotIn(word, job)
            self.assertIn("ref: main\n", job)
        self.assertIn("runner: [ubuntu-latest, xcode-27]", self.job("nix-propose.yml", "reinstall"))
        # The values they get come from the job that installs nothing.
        outputs = self.job("nix-propose.yml", "propose").split("outputs:\n")[1].split("    permissions:")[0]
        self.assertEqual(re.findall(r"steps\.(\w+)\.outputs\.(\w+)", outputs),
                         [("open", "number"), ("open", "head"), ("bundle", "review"), ("select", "release")])


if __name__ == "__main__":
    unittest.main()
