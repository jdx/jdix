"""Which pull requests may merge without a person, and which job merges them."""

import base64
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import re
import subprocess
from tempfile import TemporaryDirectory
import time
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

        def initialize(root, name, token):
            self.assertEqual((name, token), (self.release, "test-token"))
            (root / "inputs").mkdir()
            (root / "inputs" / "commit.json").write_bytes(encode(dict(committer=dict(date=committed))))

        hint = dict(program="new")
        with (patch.dict(os.environ, GH_TOKEN="test-token"), patch.object(merge.collect, "initialize", side_effect=initialize),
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
                merge.check(Path("cli"), self.root, self.release, ["new"], NOW, "a" * 40)

        check(good)
        for change in (dict(store_path="/nix/store/" + "5" * 32 + "-new-1.0"), dict(version="1.0"),
                       dict(flake=dict(good[0]["flake"], rev="b" * 40))):
            with self.subTest(change), self.assertRaisesRegex(ValueError, "differs from the nixpkgs release"):
                check([good[0] | change, good[1]])
        with self.assertRaisesRegex(ValueError, "differs"):
            check(good[:1])
        with self.assertRaisesRegex(ValueError, "more than the listed"):
            check(good, additions=False)


class Outputs(unittest.TestCase):
    def test_the_recheck_passes_on_the_commit_that_it_checked(self):
        head = "a" * 40
        with TemporaryDirectory() as temp:
            output = Path(temp, "output")
            environment = dict(TOOLS="uv jq", HEAD=head, REVIEW="{}", RELEASE="nixpkgs-1", GITHUB_OUTPUT=str(output))
            with (patch.dict(os.environ, environment), patch.object(merge, "only_rows") as only_rows,
                  patch.object(merge, "check") as check, patch.object(merge, "passed") as passed):
                merge.main(Path("cli"))
            lines = dict(line.split("=", 1) for line in output.read_text().splitlines())
        main = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
        self.assertEqual(lines["checked"], main)
        self.assertEqual(check.call_args.args[-1], main)
        only_rows.assert_called_once_with(head, "{}")
        passed.assert_called_once_with(head)


class Limit(unittest.TestCase):
    def limited(self, wanted, *revisions):
        """`revisions` are the tools that main had, oldest first."""
        reviews = [json.dumps(sorted(tools)).encode() for tools in revisions]
        with TemporaryDirectory() as temp, patch.object(merge, "history", return_value=reviews), \
                patch.object(rows, "tools", side_effect=lambda review, _: set(json.loads(review.read_bytes()))):
            merge.limited(wanted, NOW, "a" * 40, Path(temp))

    def test_the_daily_maximum_counts_every_new_tool(self):
        old = {"jq"}
        wanted = [f"new{i}" for i in range(20)]
        hand = [f"hand{i}" for i in range(6)]
        self.limited(wanted, old)
        self.limited(wanted, old, old | set(hand[:5]))
        with self.assertRaisesRegex(ValueError, "26 new tools in 24 hours exceed the maximum of 25"):
            self.limited(wanted, old, old | set(hand))
        # Tools that left again still count, and other removals make no room.
        for revisions in ((old, old | set(hand), old), ({"gone"} | old, set(hand)),
                          (old, old | set(hand[:3]), old, old | set(hand[3:]))):
            with self.subTest(revisions), self.assertRaisesRegex(ValueError, "26 new tools"):
                self.limited(wanted, *revisions)
        # The same tool twice is one tool.
        self.limited(wanted, old, old | set(hand[:5]), old, old | set(hand[:5]))

    def test_buildkite_must_pass_on_this_commit_in_time(self):
        head = "a" * 40

        def run(conclusion, app=merge.BUILDKITE, sha=head):
            return dict(check_runs=[dict(name="final", head_sha=sha, app=dict(id=app), conclusion=conclusion)])

        with patch.object(merge.time, "sleep") as sleep:
            with patch.object(merge, "github", side_effect=[dict(check_runs=[]), run(None), run("success")]):
                merge.passed(head)
            self.assertEqual(sleep.call_count, 2)
            # A success that is seen only after the deadline comes too late.
            with patch.object(merge.time, "monotonic", side_effect=[0, 1195, 1201]), \
                    patch.object(merge, "github", side_effect=[run(None), run("success")]), \
                    self.assertRaisesRegex(ValueError, "in time"):
                merge.passed(head)
            self.assertEqual(sleep.call_args.args, (5,))
            for bad in ("failure", "cancelled", "skipped"):
                with patch.object(merge, "github", return_value=run(bad)), self.assertRaisesRegex(ValueError, "did not pass"):
                    merge.passed(head)
            for foreign in (run("success", app=1), run("success", sha="b" * 40), run(None)):
                with patch.object(merge, "github", return_value=foreign), self.assertRaisesRegex(ValueError, "in time"):
                    merge.passed(head, 0)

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

    def test_the_history_must_be_complete(self):
        main, shas = "f" * 40, [c * 40 for c in "abc"]
        current = rows.REVIEW.read_bytes()
        contents = dict(zip(shas, [current, b"middle", b"yesterday"]))

        def history(recent, old, contents=contents):
            def api(path):
                if path.startswith("contents/"):
                    return dict(content=base64.b64encode(contents[path.rpartition("=")[2]]).decode())
                self.assertTrue(path.startswith(f"commits?sha={main}&path=catalog/review.json&"), path)
                self.assertIn("=2027-01-11T12:00:00Z&", path)
                return [dict(sha=sha) for sha in (old if "&until=" in path else recent)]

            with patch.object(merge, "github", side_effect=api):
                return merge.history(NOW, main)

        self.assertEqual(history(shas[:2], shas[2:]), [b"yesterday", b"middle", current])
        self.assertEqual(history([], shas[:1]), [current])
        for recent, old in ((shas[:2], []), (["main"], shas[2:]), ([shas[0]] * 100, shas[2:])):
            with self.subTest(recent=len(recent)), self.assertRaisesRegex(ValueError, "cannot read"):
                history(recent, old)
        with self.assertRaisesRegex(ValueError, "incomplete"):
            history(shas[1:2], shas[2:])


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
        self.assertIn("permissions:\n      actions: read\n      checks: read\n      contents: write\n      pull-requests: write\n    steps:", job)
        for word in ("secrets.", "environment:", "uses:", "outputs.release", "verify", " --auto", "--admin"):
            self.assertNotIn(word, job.replace("Never --auto", ""))
        self.assertIn('--squash --match-head-commit "$HEAD"', job)
        # The lock of the publishing workflow, so no publish runs meanwhile.
        lock = "concurrency:\n{0}  group: nix-index\n{0}  cancel-in-progress: false\n"
        self.assertIn(lock.format("    "), job)
        self.assertIn("\n" + lock.format(""), (ROOT / ".github/workflows/nix-index.yml").read_text())

    def test_the_merge_step_decides_on_fresh_checks_and_the_same_main(self):
        job = self.job("nix-propose.yml", "merge")
        script = "\n".join(line[10:] for line in job.split("        run: |\n")[1].splitlines())
        head, checked, main = "a" * 40, "b" * 40, "c" * 40
        now = int(time.time())

        def at(age):
            return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(now - age))

        def step(ages=(60, 60, 60, 60, 60), enabled="true", conclusion="success", jobs=4, build=None, files=(), status="ahead",
                 events=("labeled",), rows=("d" * 40, "d" * 40), late=False, base="main"):
            names = ["reinstall (ubuntu-latest)", "reinstall (ubuntu-26.04-arm)", "reinstall (xcode-27)", "recheck"][:jobs]
            check = dict(name="final", app=dict(id=805657), head_sha=head, conclusion="success", completed_at=at(ages[4]))
            answers = {
                "actions/runs/42/jobs?filter=latest&per_page=100": dict(jobs=[
                    dict(name="propose", conclusion="success", completed_at=at(9000)),
                    *(dict(name=n, conclusion=conclusion, completed_at=at(a)) for n, a in zip(names, ages))]),
                f"commits/{head}/check-runs?check_name=final&filter=latest": dict(check_runs=[check | (build or {})]),
                "git/ref/heads/main": dict(object=dict(sha=main)),
                "pulls/7": dict(number=7, base=dict(ref=base)),
                "issues/7/events?per_page=100": [dict(event=event) for event in events],
                f"commits?sha={checked}&path=catalog/review.json&per_page=1": [dict(sha=rows[0])],
                f"commits?sha={main}&path=catalog/review.json&per_page=1": [dict(sha=rows[1])],
                f"compare/{checked}...{main}": dict(status=status, files=[
                    f if isinstance(f, dict) else dict(filename=f) for f in files]),
            }
            with TemporaryDirectory() as temp:
                Path(temp, "answers").write_text(json.dumps({f"repos/o/r/{k}": v for k, v in answers.items()}))
                gh = Path(temp, "gh")
                gh.write_text(f"""#!/usr/bin/python3 -I
import json, sys
if sys.argv[1] == "api":
    if {late} and "/commits?sha={main}" in sys.argv[2]:
        open("{temp}/late", "w")
    print(json.dumps(json.load(open("{temp}/answers"))[sys.argv[2]]))
else:
    open("{temp}/called", "w").write(" ".join(sys.argv[1:]))
""")
                gh.chmod(0o700)
                # An hour passes with the last answer from GitHub.
                date = Path(temp, "date")
                date.write_text(f"""#!/usr/bin/python3 -I
import os, time
print(int(time.time()) + 3600 * os.path.exists("{temp}/late"))
""")
                date.chmod(0o700)
                result = subprocess.run(["bash", "-eo", "pipefail", "-c", script], capture_output=True, text=True, env=dict(
                    PATH=f"{temp}:" + os.environ["PATH"], HOME=os.environ["HOME"], ENABLED=enabled, NUMBER="7", HEAD=head,
                    CHECKED=checked, GITHUB_REPOSITORY="o/r", GITHUB_RUN_ID="42"))
                called = Path(temp, "called")
                merged = called.read_text() if called.exists() else None
            self.assertEqual(result.returncode == 0, merged is not None, result.stderr)
            return merged or result.stderr.splitlines()[-1]

        done = f"pr merge 7 --repo o/r --squash --match-head-commit {head}"
        self.assertEqual(step(), done)
        self.assertEqual(step(status="identical"), done)
        self.assertEqual(step(files=["docs/a.md", dict(filename="docs/new.md", previous_filename="docs/old.md")]), done)
        self.assertIn("switched off", step(enabled=""))
        self.assertIn("switched off", step(enabled="false"))
        for old in range(5):
            with self.subTest(old=old):
                self.assertIn("over an hour old", step(ages=[3601 if i == old else 60 for i in range(5)]))
        for change in (dict(jobs=3), dict(conclusion="failure"), dict(build=dict(conclusion="failure")),
                       dict(build=dict(conclusion=None, completed_at=None)), dict(build=dict(app=dict(id=1))),
                       dict(build=dict(head_sha=main))):
            with self.subTest(change):
                self.assertIn("a check is missing", step(**change))
        for name in ("catalog/discovery/release.py", "mise.toml", "src/nix.rs", "crates/jdix-relocate/src/lib.rs",
                     "tests/a.rs", "README.md", "x/docs/a.md", "docs"):
            for files in (["docs/a.md", name], [dict(filename="docs/a.md", previous_filename=name)]):
                with self.subTest(files):
                    self.assertIn("more than docs/", step(files=files))
        self.assertIn("more than docs/", step(files=[f"docs/{i}.md" for i in range(300)]))
        # Rows that were added and removed again show only in the history.
        self.assertIn("changed the approved rows", step(rows=("d" * 40, "e" * 40)))
        for events in (["closed"], ["closed", "reopened", "labeled"], ["labeled"] * 100):
            with self.subTest(events=len(events)):
                self.assertIn("closed it before", step(events=events))
        for base in ("release", "main2", "", None):
            with self.subTest(base=base):
                self.assertIn("no longer targets main", step(base=base))
        # The hour can end while the step reads the other answers.
        self.assertIn("over an hour old", step(late=True))
        self.assertIn("main changed", step(status="diverged"))

    def test_nothing_from_an_installing_job_reaches_the_decision(self):
        for name in ("reinstall", "recheck"):
            job = self.job("nix-propose.yml", name)
            condition = " ".join(job.split("runs-on")[0].split())
            for part in ("needs: propose", "inputs.tools != ''", "vars.NIX_NEW_TOOLS_MERGE == 'true'"):
                self.assertIn(part, condition)
            self.assertRegex(job, r"permissions:\n(      checks: read\n)?      contents: read\n    steps:")
            for word in ("secrets.", "environment:", "artifact:", "actions/upload", "actions/download", "gh api",
                         "needs.verify", "needs.collect", "continue-on-error"):
                self.assertNotIn(word, job)
            # Both check the same commit of main, which `merge` compares again.
            self.assertIn("          ref: ${{ needs.propose.outputs.main }}\n", job)
        self.assertIn("runner: [ubuntu-latest, ubuntu-26.04-arm, xcode-27]", self.job("nix-propose.yml", "reinstall"))
        # The values they get come from the job that installs nothing.
        outputs = self.job("nix-propose.yml", "propose").split("outputs:\n")[1].split("    permissions:")[0]
        self.assertEqual(re.findall(r"steps\.(\w+)\.outputs\.(\w+)", outputs),
                         [("open", "number"), ("open", "head"), ("bundle", "review"), ("select", "release"), ("main", "main")])


if __name__ == "__main__":
    unittest.main()
