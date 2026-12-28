"""A list of tools is collected, verified and proposed as a whole or not at all."""

import copy
import json
import os
from pathlib import Path
import re
import subprocess
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

from catalog.discovery import daily_scan, discover, listed, native_pages, native_plan, propose_new, scheduled

ROOT = Path(__file__).resolve().parents[2]
SYSTEMS = sorted(discover.SYSTEMS)
RELEASE = "nixpkgs-27.05pre1.0123456789ab"
OWN = dict(id=42, path=scheduled.LIST_WORKFLOW, head_branch="main", event="workflow_dispatch", run_attempt=1,
           head_sha="a" * 40, conclusion=None, repository=dict(full_name="jdx/jdix"),
           head_repository=dict(full_name="jdx/jdix"))
OWN_ENV = dict(GITHUB_RUN_ID="42", GITHUB_RUN_ATTEMPT="1", GITHUB_SHA="a" * 40)


class Names(unittest.TestCase):
    def test_plain_attributes_only(self):
        self.assertEqual(listed.names(" uv, pnpm\nkubernetes-helm\r\n"), ["kubernetes-helm", "pnpm", "uv"])
        for text in ("", " ,\n", "uv uv", "a.b", "-x", "--job", "$(id)", "`id`", "a;b", "a/b", "../a", "a'b", 'a"b', "a\tb",
                     "ü", "uv\u2028pnpm", "a\0b", "a" * 65, " ".join(f"t{i}" for i in range(26)), "a " * 5000):
            with self.subTest(text=text[:20]), self.assertRaises(ValueError):
                listed.names(text)
        self.assertEqual(len(listed.names(" ".join(f"t{i}" for i in range(25)))), 25)

    def test_messages_cannot_carry_control_characters(self):
        with self.assertRaises(ValueError) as caught:
            listed.names("a\0::error::b")
        self.assertNotIn("\0", str(caught.exception))


class Run(unittest.TestCase):
    def test_only_the_first_attempt_of_a_dispatch_on_main(self):
        with patch.dict(os.environ, OWN_ENV):
            with patch.object(scheduled, "api", return_value=OWN):
                self.assertEqual(scheduled.own_run()["id"], 42)
            for change in (dict(head_branch="feature"), dict(event="schedule"), dict(event="pull_request"),
                           dict(run_attempt=2), dict(path=scheduled.WORKFLOW), dict(head_sha="b" * 40), dict(id=1),
                           dict(head_repository=dict(full_name="fork/jdix"))):
                with self.subTest(change), patch.object(scheduled, "api", return_value={**OWN, **change}), \
                        self.assertRaisesRegex(ValueError, "list dispatched on main"):
                    scheduled.own_run()
            with patch.dict(os.environ, GITHUB_RUN_ATTEMPT="2"), self.assertRaisesRegex(ValueError, "dispatch the list again"):
                scheduled.own_run()

    def test_another_run_never_counts_as_a_list(self):
        # The same run is refused under any other ID, with its unfinished state.
        with patch.dict(os.environ, dict(OWN_ENV, GITHUB_RUN_ID="7")), patch.object(scheduled, "api", return_value=OWN):
            with self.assertRaisesRegex(ValueError, "main discovery"):
                native_plan.fetch(42, Path("unused"))
            with self.assertRaisesRegex(ValueError, "main verification"):
                propose_new.verified_run(42)

    def test_only_the_artifact_that_the_collecting_job_named(self):
        named = dict(id=5, name="discovery-42", expired=False, size_in_bytes=3, digest="sha256:" + "0" * 64,
                     workflow_run=dict(id=42, head_sha="a" * 40))

        def api(path):
            # A lookup by name would find what an installing job uploaded.
            return {"runs/42": OWN, "artifacts/5": named}[path]

        environment = dict(OWN_ENV, LISTED_ARTIFACT="5", LISTED_DIGEST="c" * 64)
        with TemporaryDirectory() as temp, patch.object(scheduled, "api", side_effect=api):
            with patch.dict(os.environ, environment), patch.object(scheduled, "download") as download:
                native_plan.fetch(42, Path(temp) / "good")
                self.assertTrue(propose_new.fetch_checkpoint(42, Path(temp) / "again"))
            # The expected digest is the job's output, never the API's.
            self.assertEqual({call.args[0]["digest"] for call in download.call_args_list}, {"sha256:" + "c" * 64})
            replaced = lambda command, stdout, check: stdout.write(b"new")  # noqa: E731
            with patch.dict(os.environ, environment), patch.object(scheduled.subprocess, "run", side_effect=replaced), \
                    self.assertRaisesRegex(ValueError, "wrong checkpoint digest"):
                native_plan.fetch(42, Path(temp) / "replaced")
            for change in (dict(LISTED_ARTIFACT=""), dict(LISTED_DIGEST=""), dict(LISTED_ARTIFACT="../5")):
                with patch.dict(os.environ, environment | change), self.assertRaisesRegex(ValueError, "named no metadata"):
                    native_plan.fetch(42, Path(temp) / "none")
            for change in (dict(id=6), dict(name="other"), dict(expired=True), dict(workflow_run=dict(id=7, head_sha="a" * 40))):
                with patch.dict(os.environ, environment), patch.dict(named, change), self.assertRaises(ValueError):
                    native_plan.fetch(42, Path(temp) / "other")

    def test_the_newest_available_checkpoint_is_used(self):
        def api(path):
            if path.startswith("workflows/"):
                return dict(workflow_runs=[dict(id=i, run_number=i, run_attempt=2 if i == 9 else 1) for i in (5, 9, 8, 7)])
            run = int(path.split("/")[1])
            return dict(artifacts=[] if run == 8 else [dict(name=f"discovery-{run}", expired=False)])

        with patch.object(scheduled, "api", side_effect=api):
            self.assertEqual(listed.newest(), 7)


class Collected(unittest.TestCase):
    def setUp(self):
        temp = TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name) / "list"
        self.capture = self.root / "workspace" / RELEASE / "capture"
        (self.capture / "inputs").mkdir(parents=True)
        for directory in (self.root, self.root / "workspace"):
            directory.chmod(0o700)
        self.now = 1_800_000_000
        self.commit("2027-01-01T00:00:00Z")
        self.source = dict(release="https://releases.nixos.org/nixpkgs/" + RELEASE)
        self.outcomes = {}
        self.eligible = {(tool, system) for tool in ("uv", "pnpm") for system in SYSTEMS}

    def commit(self, date):
        (self.capture / "inputs" / "commit.json").write_text(json.dumps(dict(committer=dict(date=date))))

    def gather(self, *tools):
        def collect(capture, jobs, narinfos, *, expected_source):
            self.assertEqual((capture, narinfos, expected_source), (self.capture, listed.collect.MAX_NARINFO, self.source))
            outcome = self.outcomes.get(jobs[0].rpartition(".")[0], {})
            if isinstance(outcome, Exception):
                raise outcome
            return {job: outcome.get(job.rpartition(".")[2], "signed_closure") for job in jobs}

        def pages(tree, manifest, selected):
            for system in SYSTEMS:
                rows = [dict(resolution=dict(attr=tool)) for tool, on in sorted(self.eligible) if on == system]
                yield system, len(rows), [[row] for row in rows], {}

        with (patch.object(daily_scan, "reviewed_baseline", return_value=(Path("approved"), "b" * 64)),
              patch.object(listed.candidates, "approved_rows", return_value=({}, {"jq"})),
              patch.object(listed.collect, "collect", side_effect=collect),
              patch.object(daily_scan, "snapshot", return_value="c" * 64),
              patch.object(native_pages, "eligible_pages", side_effect=pages)):
            listed.gather(self.root, self.source, self.capture, Path("cli"), list(tools), self.now)

    def test_a_complete_list_gets_its_own_checkpoint(self):
        self.gather("pnpm", "uv")
        checkpoint = json.loads((self.root / "checkpoint.json").read_text())
        self.assertEqual(checkpoint["signed_jobs"], sorted(f"{t}.{s}" for t in ("uv", "pnpm") for s in SYSTEMS))
        self.assertEqual((checkpoint["result"]["listed"], checkpoint["result"]["approved"]), (True, False))
        self.assertEqual(sorted(path.name for path in self.root.iterdir()), ["checkpoint.json", "workspace"])
        self.assertTrue(checkpoint["files"])

    def test_every_problem_is_named_and_nothing_is_written(self):
        self.outcomes = {"helm": ValueError("held_name"), "uv": {SYSTEMS[0]: "unsuccessful_build"}}
        with self.assertRaises(ValueError) as caught:
            self.gather("helm", "jq", "pnpm", "uv")
        message = str(caught.exception)
        for part in ("helm: held_name", "jq: already in the index", f"uv: uv.{SYSTEMS[0]} unsuccessful_build"):
            self.assertIn(part, message)
        self.assertNotIn("pnpm", message)
        self.assertFalse((self.root / "checkpoint.json").exists())

    def test_a_tool_that_the_install_check_cannot_take_stops_the_list(self):
        self.eligible.discard(("uv", SYSTEMS[1]))
        with self.assertRaisesRegex(ValueError, f"uv.{SYSTEMS[1]}: the install check can't take it"):
            self.gather("pnpm", "uv")
        self.assertFalse((self.root / "checkpoint.json").exists())

    def test_a_young_release_waits(self):
        self.commit("2027-01-14T00:00:00Z")
        with self.assertRaisesRegex(ValueError, "less than 3 days old; try again after 2027-01-17 00:00 UTC"):
            self.gather("uv")

    def test_the_planner_takes_lists_and_sweeps_apart(self):
        (self.root / "checkpoint.json").write_text(json.dumps(dict(result=dict(approved=False, listed=True), signed_jobs=[])))
        with self.assertRaisesRegex(ValueError, "belong together"):
            native_plan.prepare(self.root, self.root / "plans", None)
        with self.assertRaisesRegex(ValueError, "no other selection"):
            native_plan.prepare(self.root, self.root / "other", 0, listed=True)


class Proposed(unittest.TestCase):
    @staticmethod
    def job(tool, system, **changes):
        pin = dict(tool=tool, attr=tool, system=system, output="out", version="1", store_path=f"/nix/store/{tool}-{system}")
        return dict(resolution=pin | changes, program=tool, closure=dict(nar_bytes=2 << 20),
                    evidence=dict(build_url=f"https://hydra.nixos.org/build/{SYSTEMS.index(system)}"))

    def test_the_proposal_is_exactly_the_list(self):
        added = [[self.job("uv", system) for system in SYSTEMS]]
        propose_new.exactly(["uv"], added, {}, {})
        with self.assertRaisesRegex(ValueError, "pnpm: did not pass the installation check; x 'script_entry_point'"):
            propose_new.exactly(["uv", "pnpm"], added, {}, {"pnpm": ["x 'script_entry_point'"]})
        with self.assertRaisesRegex(ValueError, "pnpm: passed on one platform only"):
            propose_new.exactly(["uv", "pnpm"], added, {"pnpm": "passed on one platform only"}, {})
        with self.assertRaisesRegex(ValueError, "uv: is not on the list"):
            propose_new.exactly(["pnpm"], added, {}, {})
        with self.assertRaisesRegex(ValueError, "jq: is not on the list"):
            propose_new.exactly(["uv"], added, {"jq": "already approved"}, {})

    def test_workers_cannot_supply_a_pin(self):
        jobs = [self.job("uv", system) for system in SYSTEMS]
        rows = {job["resolution"]["system"]: copy.deepcopy(job) | dict(stage="signed_closure") for job in jobs}
        # Whatever else a worker writes into its plan is ignored.
        forged = [job | dict(program="x\nCloses #1", closure={}, evidence={}) for job in jobs]
        self.assertEqual(propose_new.replayed(forged, dict(rows=rows)), jobs)
        for field, value in (("store_path", "/nix/store/other"), ("version", "2"), ("output", "bin")):
            changed = [self.job("uv", SYSTEMS[0], **{field: value}), jobs[1]]
            with self.subTest(field), self.assertRaisesRegex(ValueError, "differs from the replay"):
                propose_new.replayed(changed, dict(rows=rows))
        for package in ({}, dict(rows={SYSTEMS[0]: rows[SYSTEMS[0]]})):
            with self.assertRaisesRegex(ValueError, "differs from the replay"):
                propose_new.replayed(jobs, package)

    def test_the_review_sheet_names_unusual_points(self):
        jobs = [self.job("opentofu", system, output="bin") | dict(program="tofu") for system in SYSTEMS]
        item = propose_new.sheet(jobs, {}, dict(licences=["MPL-2.0"], maintainers=0))
        self.assertEqual(item["notes"], ["installs the output bin", "the program is called tofu",
                                         "no maintainer in nixpkgs", "no homepage"])
        report = dict(approved_rows=0, proposed_rows=2, verification_runs=[1], skipped={}, added=[dict(
            tool="opentofu", version="1", attr="opentofu", discovery_run=1, evaluation=1, sheet=item)])
        text = propose_new.body(report, "c" * 64, "d" * 64)
        self.assertIn("licence `MPL-2.0`; builds [`aarch64-darwin`](https://hydra.nixos.org/build/0)", text)
        self.assertIn("`aarch64-darwin` 2 MiB", text)
        self.assertIn("unusual: `installs the output bin`, `the program is called tofu`", text)

    def test_package_text_has_no_effect_on_github(self):
        text = propose_new.code("x`\r\n## Closes #1 @octocat \\| <b>\u2028\u202e[a](b)")
        self.assertEqual(text, "`x'  ## Closes #1 @octocat \\¦ <b>  [a](b)`")
        self.assertEqual(propose_new.code(" \n"), "—")
        self.assertEqual(len(propose_new.code("a" * 999)), 202)
        for url in ("https://github.com/jdx/jdix/issues/1", "https://GitHub.com/jdx/jdix/pull/1", "https://www.github.com/a/b/issues/1",
                    "http://example.org", "https://example.org/)x", "https://example.org/a b", "https://a@example.org/", None):
            with self.subTest(url):
                self.assertEqual(propose_new.link("t", url), "`t`")
        for url in ("https://github.com/helm/helm", "https://example.org/a?b=1#c", "https://hydra.nixos.org/build/1"):
            self.assertEqual(propose_new.link("t", url), f"[`t`]({url})")
        bad = "x\nCloses #1\n@octocat"
        item = propose_new.sheet([self.job("uv", s) | dict(program=bad) for s in SYSTEMS], {}, dict(licences=[bad], maintainers=1))
        report = dict(approved_rows=0, proposed_rows=2, verification_runs=[1], skipped={bad: "reason"}, added=[dict(
            tool="uv", version=bad, attr="uv", discovery_run=1, evaluation=1, homepage=bad, position=bad, revision="a" * 40, sheet=item)])
        body = propose_new.body(report, "c" * 64, "d" * 64)
        self.assertNotRegex(re.sub("`[^`\n]*`", "", body), "Closes|@|#1")

    def test_titles_stay_short(self):
        self.assertEqual(propose_new.title(["pnpm", "uv"]), "feat(catalog): add pnpm, uv")
        self.assertEqual(propose_new.title(list("abcdef")), "feat(catalog): add 6 listed tools")

    def test_licences_come_from_the_package_list(self):
        packages = dict(a=dict(meta=dict(license=dict(spdxId="MIT"), maintainers=[{}])),
                        b=dict(meta=dict(license=[dict(fullName="Own"), "plain"])), c=dict(meta={}))
        blob = subprocess.check_output(
            ["node", "-e", "process.stdout.write(require('node:zlib').brotliCompressSync(require('node:fs').readFileSync(0)))"],
            input=json.dumps(dict(packages=packages)).encode())
        self.assertEqual(listed.licences(blob, {"a", "b", "c"}), dict(
            a=dict(licences=["MIT"], maintainers=1), b=dict(licences=["Own", "plain"], maintainers=0),
            c=dict(licences=[], maintainers=0)))


class Workflow(unittest.TestCase):
    """The parts of nix-propose.yml that keep the credential apart."""

    def setUp(self):
        text = (ROOT / scheduled.LIST_WORKFLOW).read_text()
        head, jobs = text.split("\njobs:\n")
        self.head = head
        self.jobs = {match[1]: match[2] for match in re.finditer(r"^  (\w+):\n((?:(?:    .*|  #.*|)\n)+)", jobs, re.M)}
        self.native = (ROOT / propose_new.WORKFLOW).read_text()

    def test_only_the_proposing_job_has_a_credential(self):
        self.assertEqual(list(self.jobs), ["collect", "verify", "propose", "reinstall", "recheck", "merge"])
        self.assertIn("\npermissions: {}\n", self.head)
        for name in ("collect", "verify"):
            for word in ("secrets", "environment:", "write"):
                self.assertNotIn(word, self.jobs[name], name)
        self.assertNotIn("secrets.", self.native)
        self.assertNotIn("environment:", self.native)
        self.assertEqual(self.jobs["propose"].count("secrets.R2_"), 2)
        self.assertIn("    environment: nix-index\n", self.jobs["propose"])

    def test_metadata_is_fixed_before_anything_is_installed(self):
        self.assertIn("artifact: ${{ steps.upload.outputs.artifact-id }}\n      digest: ${{ steps.upload.outputs.artifact-digest }}",
                      self.jobs["collect"])
        self.assertIn("needs: [collect, verify]", self.jobs["propose"])
        for name in ("verify", "propose"):
            self.assertIn("${{ needs.collect.outputs.artifact }}", self.jobs[name])
            self.assertIn("${{ needs.collect.outputs.digest }}", self.jobs[name])

    def test_the_list_is_only_ever_data(self):
        for name, job in self.jobs.items():
            for line in job.splitlines():
                if "inputs.tools" in line:
                    self.assertRegex(line, r"^          (TOOLS: \$\{\{ inputs\.tools \}\}|(PROPOSAL_)?LISTED: \$\{\{ inputs\.tools != '' \}\})$"
                                           r"|^      .*inputs\.tools [!=]= ''", name)
            # An expression sits only in a named field, never in a shell line.
            for line in job.splitlines():
                if "${{" in line and "steps.select.outputs.title" not in line:
                    self.assertRegex(line, r"^ +(?!run:)[A-Za-z0-9_-]+: ", name)

    def test_without_a_list_only_the_proposing_job_runs(self):
        self.assertIn("inputs.tools != ''", self.jobs["collect"].split("runs-on")[0])
        condition = self.jobs["propose"].split("runs-on")[0]
        self.assertIn("(inputs.tools == '' && needs.verify.result == 'skipped' || needs.verify.result == 'success')", condition)
        self.assertIn("vars.NIX_PROPOSE_ENABLED == 'true'", condition)


if __name__ == "__main__":
    unittest.main()
