import base64
import contextlib
import io
import json
import os
from pathlib import Path
import re
from tempfile import TemporaryDirectory
from threading import Barrier
import unittest
from unittest.mock import ANY, Mock, patch

from catalog import journal, refresh


def pointer(n):
    return json.dumps(
        {"sequence": n, "snapshot_sha256": "a" * 64}, separators=(",", ":")
    ).encode()


class JournalTests(unittest.TestCase):
    def setUp(self):
        self.state = {"key": "key", "confirmed": None, "pending": None, "reserved": 0}
        mock = patch.object(journal, "github", self.github)
        mock.start()
        self.addCleanup(mock.stop)

    def github(self, path, payload=None):
        if payload:
            self.assertEqual(payload["sha"], "blob")
            self.state = json.loads(base64.b64decode(payload["content"]))
            return {"content": {"sha": "blob"}}
        return {
            "sha": "blob",
            "content": base64.b64encode(json.dumps(self.state).encode()),
        }

    def test_recover_committed_pointer_independently_of_public_rows(self):
        from hashlib import sha256

        key = bytes.fromhex((refresh.ROOT / "catalog/signing-key.hex").read_text())
        self.state.update(key=sha256(key).hexdigest(), pending=[pointer(1).decode()], reserved=1)
        with (
            patch.object(refresh.r2, "get_pointer", return_value=pointer(1)),
            patch.object(refresh, "approved", side_effect=RuntimeError("rows unavailable")) as rows,
        ):
            refresh.reconcile()
            rows.assert_not_called()
        self.assertEqual(self.state["confirmed"], pointer(1).decode())
        self.assertIsNone(self.state["pending"])
        self.assertEqual(self.state["reserved"], 1)

    def test_live_refresh_reconciles_after_staging_capture(self):
        calls = []
        with (
            TemporaryDirectory() as work,
            patch.object(refresh, "approved", return_value=b'[{"system": "aarch64-darwin"}]'),
            patch.dict("os.environ", LEFT_OUT="[]"),
            patch.object(refresh, "without_archive", return_value=[]),
            patch.object(refresh, "capture", side_effect=lambda *_: calls.append("capture") or []),
            patch.object(refresh, "check_build", side_effect=lambda: calls.append("check")),
            patch.object(refresh, "reconcile", side_effect=RuntimeError("stop before signing")),
            self.assertRaisesRegex(RuntimeError, "stop before signing"),
        ):
            refresh.refresh(Path(work), True, None)
        self.assertEqual(calls, ["capture", "check"])

    def test_failed_write_does_not_reuse_sequence(self):
        j = journal.Journal("key", None)
        j.reserve()
        j.prepared(pointer(1))
        j = journal.Journal("key", None)
        self.assertIsNone(j.previous)
        self.assertEqual(j.reserve(), 2)
        with self.assertRaises(ValueError):
            j.prepared(pointer(1))

    def test_lost_confirmation_recovers_only_exact_attempt(self):
        j = journal.Journal("key", None)
        j.reserve()
        j.prepared(pointer(1))
        with self.assertRaises(ValueError):
            journal.Journal("key", pointer(1).replace(b"a" * 64, b"b" * 64))
        j = journal.Journal("key", pointer(1))
        self.assertEqual(j.previous, pointer(1))
        self.assertIsNone(self.state["pending"])
        self.assertEqual(j.reserve(), 2)
        j.prepared(pointer(2))
        j.confirm(pointer(2))
        for rollback in (None, pointer(1), pointer(3)):
            with self.assertRaises(ValueError):
                journal.Journal("key", rollback)

    def test_late_completion_survives_another_reservation_and_write(self):
        for reserve_only in (True, False):
            with self.subTest(reserve_only=reserve_only):
                self.state.update(confirmed=pointer(1).decode(), pending=None, reserved=1)
                first = journal.Journal("key", pointer(1))
                first.reserve()
                first.prepared(pointer(2))
                retry = journal.Journal("key", pointer(1))
                retry.reserve()
                if not reserve_only:
                    retry.prepared(pointer(3))
                recovered = journal.Journal("key", pointer(2))
                self.assertEqual(recovered.previous, pointer(2))
                self.assertIsNone(self.state["pending"])
                self.assertEqual(recovered.reserve(), 4)
                with self.assertRaises(ValueError):
                    journal.Journal("key", pointer(3))

    def test_wrong_signer_fails(self):
        with self.assertRaises(ValueError):
            journal.Journal("other", None)

    @patch.dict("os.environ", GITHUB_SHA="head")
    @patch.object(refresh, "github")
    def test_only_green_current_main_can_publish(self, api):
        check = {
            "app": {"id": 805657},
            "name": "final",
            "head_sha": "head",
            "conclusion": "success",
        }
        main = {"object": {"sha": "head"}}
        api.side_effect = [main, {"check_runs": [check]}]
        refresh.check_build()
        for difference in [
            {"app": {"id": 1}},
            {"head_sha": "old"},
            {"conclusion": None},
        ]:
            api.side_effect = [main, {"check_runs": [check | difference]}]
            with self.assertRaises(RuntimeError):
                refresh.check_build()
        api.side_effect = [{"object": {"sha": "new"}}]
        with self.assertRaises(RuntimeError):
            refresh.check_build()

    @patch.dict("os.environ", GITHUB_SHA="head")
    @patch.object(refresh, "cli_crates", return_value={"crates/jdix-index/"})
    @patch.object(refresh, "github")
    def test_a_list_survives_only_unrelated_changes_of_main(self, api, _):
        def moved(*files, status="ahead"):
            files = [f if isinstance(f, dict) else {"filename": f} for f in files]
            api.side_effect = [{"object": {"sha": "new"}}, {"status": status, "files": files}]
            refresh.check_unmoved()
            self.assertEqual(api.call_args.args, ("compare/head...new",))

        api.side_effect = [{"object": {"sha": "head"}}]
        refresh.check_unmoved()
        moved("docs/index.md", "crates/jdix-indexer/src/lib.rs", "crates/jdix-relocate/src/lib.rs", "src/catalog/x.rs",
              "README.md", "test/propose.bats", {"filename": "docs/new.md", "previous_filename": "docs/old.md"})
        for name in [
            "catalog/review.json", "catalog/discovery/release.py", "tools/native_batches.py",
            ".github/workflows/nix-propose.yml", "Cargo.lock", "Cargo.toml", "rust-toolchain.toml",
            "crates/jdix-index/src/lib.rs", ".buildkite/run.sh", "mise.toml", "mise.lock",
            ".mise.toml", "mise/config.toml", ".config/mise/config.toml", ".mise-tasks/check", "examples/check_platform.rs",
            "unknown", "unknown/README.md",
        ]:
            with self.subTest(name), self.assertRaisesRegex(RuntimeError, "dispatch the list again"):
                moved("docs/index.md", name)
            with self.subTest(name), self.assertRaisesRegex(RuntimeError, "dispatch the list again"):
                moved({"filename": "docs/index.md", "previous_filename": name})
        for status in ("diverged", "behind"):
            with self.assertRaisesRegex(RuntimeError, "too far"):
                moved("docs/index.md", status=status)
        with self.assertRaisesRegex(RuntimeError, "too far"):
            moved(*(f"docs/{i}.md" for i in range(300)))

    def test_the_cli_crates_come_from_cargo(self):
        root = refresh.ROOT
        tree = f"mise-pkg-cli v1 ({root}/crates/mise-pkg-cli)\nserde v1\nproc v1 (proc-macro)\njdix-index v1 ({root}/crates/jdix-index) (*)\n"
        with patch.object(refresh.subprocess, "check_output", return_value=tree) as run:
            self.assertEqual(refresh.cli_crates(), {"crates/mise-pkg-cli/", "crates/jdix-index/"})
        self.assertNotIn("GH_TOKEN", run.call_args.kwargs["env"])
        with patch.object(refresh.subprocess, "check_output", return_value=""), self.assertRaises(RuntimeError):
            refresh.cli_crates()

    @patch.dict("os.environ", GITHUB_SHA="head")
    @patch.object(refresh, "check_unmoved")
    @patch.object(refresh, "github")
    def test_a_list_still_needs_a_green_build_of_its_commit(self, api, unmoved):
        check = {"app": {"id": 805657}, "name": "final", "head_sha": "head", "conclusion": "failure"}
        api.side_effect = [{"check_runs": [check]}]
        with self.assertRaisesRegex(RuntimeError, "must pass"):
            refresh.check_build(listed=True)
        api.side_effect = [{"check_runs": [check | {"conclusion": "success"}]}]
        refresh.check_build(listed=True)
        self.assertEqual(unmoved.call_count, 2)

    def build_states(self, *states, head="head"):
        """Run check_build(wait=900) on a fake clock over successive check states."""
        clock = [0]
        states = list(states)

        def api(path):
            if path == "git/ref/heads/main":
                return {"object": {"sha": head if clock[0] else "head"}}
            state = states.pop(0) if len(states) > 1 else states[0]
            if state == "missing":
                return {"check_runs": []}
            return {
                "check_runs": [
                    {
                        "app": {"id": 805657},
                        "name": "final",
                        "head_sha": "head",
                        "conclusion": state,
                    }
                ]
            }

        def sleep(seconds):
            clock[0] += seconds

        with (
            patch.dict("os.environ", GITHUB_SHA="head"),
            patch.object(refresh, "github", side_effect=api),
            patch.object(refresh.time, "monotonic", side_effect=lambda: clock[0]),
            patch.object(refresh.time, "sleep", side_effect=sleep),
        ):
            try:
                refresh.check_build(wait=900)
                return "passed", clock[0]
            except RuntimeError as error:
                return str(error), clock[0]

    def test_waits_for_an_unfinished_build(self):
        self.assertEqual(self.build_states("success"), ("passed", 0))
        self.assertEqual(self.build_states("missing", None, "success"), ("passed", 60))

    def test_failed_build_stops_without_waiting(self):
        failed = "main must pass Buildkite final before publishing"
        self.assertEqual(self.build_states("failure"), (failed, 0))
        self.assertEqual(self.build_states("cancelled"), (failed, 0))
        self.assertEqual(self.build_states(None, "failure"), (failed, 30))

    def test_wait_is_bounded_and_stops_when_main_advances(self):
        unfinished = "main's Buildkite final check has not finished"
        self.assertEqual(self.build_states(None), (unfinished, 900))
        self.assertEqual(self.build_states("missing"), (unfinished, 900))
        with patch.dict(os.environ, clear=True):
            message, elapsed = self.build_states(None, "success", head="new")
        self.assertEqual(elapsed, 30)
        self.assertIn("current main", message)
        self.assertNotIn("nix-index.yml", message)

    def test_stale_index_reports_only_the_failed_job_in_log_and_summary(self):
        for job, inputs in (
            ("publish", "publish=true, propose=false"),
            ("propose", "publish=false, propose=true"),
            ("stage", "publish=false, propose=false"),
        ):
            with self.subTest(job=job), TemporaryDirectory() as tmp:
                summary = Path(tmp) / "summary"
                summary.write_text("Earlier results\n")
                with patch.dict(os.environ, NIX_INDEX_RECOVERY=job, GITHUB_STEP_SUMMARY=str(summary)):
                    message, elapsed = self.build_states(None, "success", head="new")
                self.assertEqual(elapsed, 30)
                self.assertIn("main advanced", message)
                self.assertIn("Do not rerun", message)
                self.assertIn("current main", message)
                self.assertIn("https://github.com/jdx/jdix/actions/workflows/nix-index.yml", message)
                self.assertIn(inputs, message)
                self.assertIn("Earlier results\n", summary.read_text())
                self.assertIn(message, summary.read_text())


class RecoveryInputTests(unittest.TestCase):
    """A dispatch with the suggested inputs repeats the work of the job that failed.

    Conditions are read from nix-index.yml, so changing only one of them fails here.
    """

    workflow = (refresh.ROOT / ".github/workflows/nix-index.yml").read_text()

    def field(self, text, indent, name):
        """Return a one-line or folded value, or None if the key is absent."""
        found = re.search(rf"^ {{{indent}}}{name}: *(.*)\n((?: {{{indent + 1},}}.*\n)*)", text, re.M)
        if found:
            # A quoted condition would otherwise pass as a string that is always true.
            self.assertNotIn(found[1][:1], ("'", '"'), f"unquote {name}")
            return " ".join(found[2].split()) if found[1] == ">-" else found[1]

    def evaluate(self, expression, context):
        """Evaluate the GitHub operators these conditions use and refuse any other."""
        # Like GitHub's, Python's `and` and `or` return one of their operands.
        operators = {"&&": "and", "||": "or", "==": "==", "!=": "!=", "(": "(", ")": ")"}

        def translate(token):
            if token in operators or token.startswith("'"):
                return operators.get(token, token)
            self.assertIn(token, context, f"unsupported in {expression!r}")
            return repr(context[token])

        expression = expression.removeprefix("${{").removesuffix("}}")
        tokens = re.findall(r"'[^'\\]*'|&&|\|\||[!=]=|[()]|[\w.-]+|\S", expression)
        return eval(" ".join(map(translate, tokens)), {"__builtins__": {}})

    def run_jobs(self, event, enabled, **inputs):
        """Return the recovery mode and the steps of each job that checks main."""
        context = {
            "github.repository": "jdx/jdix", "github.ref": "refs/heads/main", "github.event_name": event,
            "vars.NIX_INDEX_ENABLED": enabled, "inputs.publish": None, "inputs.propose": None,
            # The reviewed rows still need staging, so every check of main can run.
            "steps.rows.outputs.staged": "false",
        } | {f"inputs.{name}": value for name, value in inputs.items()}

        def runs(text, indent):
            condition = self.field(text, indent, "if")
            return condition is None or self.evaluate(condition, context)

        result = {}
        for job in re.split(r"^(?=  [\w-]+:\n)", self.workflow.split("\njobs:\n")[1], flags=re.M):
            if "check_build" not in job or not runs(job, 4):
                continue
            settings, steps = job.split("\n    steps:\n")
            # Indent the first key of each step like the others.
            steps = ["        " + step for step in re.split(r"^      - ", steps, flags=re.M)[1:]]
            mode = self.field(settings, 6, "NIX_INDEX_RECOVERY")
            self.assertIsNotNone(mode, "a job that checks main needs a recovery mode")
            if mode.startswith("${{"):
                mode = self.evaluate(mode, context)
            result[job.split(":")[0].strip()] = mode, [
                self.field(step, 8, "id") or self.field(step, 8, "name") or step for step in steps if runs(step, 8)
            ]
        return result

    def test_suggested_inputs_follow_the_conditions_of_the_failed_job(self):
        declared = re.findall(r"^      (\w+):\n", self.workflow.split("\npermissions:")[0], re.M)
        for event, enabled, inputs, expected in (
            ("schedule", "true", (), {"discover": "propose", "publish": "publish"}),
            ("schedule", "", (), {"discover": "stage"}),
            ("workflow_dispatch", "true", (False, False), {"discover": "stage"}),
            ("workflow_dispatch", "true", (False, True), {"discover": "propose"}),
            ("workflow_dispatch", "true", (True, False), {"discover": "stage", "publish": "publish"}),
            ("workflow_dispatch", "true", (True, True), {"discover": "propose", "publish": "publish"}),
            ("workflow_dispatch", "", (False, False), {"discover": "stage"}),
            ("workflow_dispatch", "", (False, True), {"discover": "propose"}),
            ("workflow_dispatch", "", (True, False), {"discover": "stage"}),
            ("workflow_dispatch", "", (True, True), {"discover": "propose"}),
        ):
            inputs = dict(zip(("publish", "propose"), inputs))
            jobs = self.run_jobs(event, enabled, **inputs)
            with self.subTest(event=event, enabled=enabled, **inputs):
                self.assertEqual({job: mode for job, (mode, _) in jobs.items()}, expected)
            for job, (mode, steps) in jobs.items():
                with self.subTest(event=event, enabled=enabled, **inputs, job=job):
                    work = "publish" if job == "publish" else "propose" if "propose" in steps else "stage"
                    self.assertEqual(mode, work)
                    with patch.dict(os.environ, {"NIX_INDEX_RECOVERY": mode}, clear=True):
                        message = str(refresh.stale_main_error())
                    suggested = {name: value == "true" for name, value in re.findall(r"(\w+)=(true|false)", message)}
                    self.assertEqual(set(suggested), set(declared))
                    recovery = self.run_jobs("workflow_dispatch", enabled, **suggested)
                    self.assertEqual(recovery[job], (mode, steps))
                    # Recovering one job must not also publish or propose for the other.
                    self.assertEqual("publish" in recovery, job == "publish")
                    self.assertEqual("propose" in recovery["discover"][1], mode == "propose")


class CaptureTests(unittest.TestCase):
    def test_refresh_preserves_preferred_marker_and_captures_all_versions(self):
        history = {"store_path": "/nix/store/old", "system": "aarch64-darwin"}
        preferred = {"store_path": "/nix/store/new", "system": "aarch64-darwin"}
        rows = [history, {"preferred": preferred}]

        def stage(args, **_):
            self.assertEqual(args[2], "stage-install")
            self.assertEqual([json.loads(Path(path).read_bytes()) for path in args[8:]], rows)
            raise RuntimeError("stop before signing fixture")

        with (
            TemporaryDirectory() as tmp,
            patch.object(refresh, "approved", return_value=json.dumps(rows).encode()),
            patch.object(refresh, "capture", return_value=[]) as capture,
            patch.object(refresh.subprocess, "check_output", side_effect=stage),
            self.assertRaisesRegex(RuntimeError, "stop before signing fixture"),
        ):
            refresh.refresh(Path(tmp), False, Path("fixture"))
        capture.assert_called_once_with([history, preferred], Path(tmp) / "staging", ANY)

    def test_large_capture_overlaps_reads_and_deduplicates_shared_references(self):
        rows = [{"store_path": f"/nix/store/{i:032d}-tool"} for i in range(1025)]
        barrier = Barrier(refresh.CAPTURE_WORKERS, timeout=5)
        shared = "a" * 32

        def read(name):
            if name == shared + ".narinfo":
                return b"References: \n"
            if int(name[:32]) < refresh.CAPTURE_WORKERS:
                barrier.wait()
            return f"References: {shared}-lib\n".encode()

        with TemporaryDirectory() as tmp, patch.object(refresh, "fetch", side_effect=read) as fetch:
            dest = Path(tmp) / "cache"
            refresh.capture(rows, dest)
            self.assertEqual(fetch.call_count, len(rows) + 1)
            self.assertEqual(len(list(dest.iterdir())), len(rows) + 1)

    def test_rejects_oversized_frontier_and_conflicting_names_before_fetch(self):
        root = "0" * 32 + "-root"
        rows = [{"store_path": "/nix/store/" + root}]
        for refs, error in [
            (["1" * 32 + "-a", "2" * 32 + "-b"], "exceeds 2 objects"),
            (["0" * 32 + "-other"], "conflicting store paths"),
        ]:
            data = f"References: {' '.join(refs)}\n".encode()
            with (
                self.subTest(error=error),
                TemporaryDirectory() as tmp,
                patch.object(refresh, "MAX_OBJECTS", 2),
                patch.object(refresh, "fetch", return_value=data) as fetch,
            ):
                with self.assertRaisesRegex(ValueError, error):
                    refresh.capture(rows, Path(tmp) / "cache")
                fetch.assert_called_once_with("0" * 32 + ".narinfo")

    def test_total_metadata_limit_is_per_capture(self):
        rows = [{"store_path": f"/nix/store/{i:032d}-tool"} for i in range(2)]
        with (
            TemporaryDirectory() as tmp,
            patch.object(refresh, "fetch", return_value=b"test"),
            patch.object(refresh, "MAX_METADATA", 8),
        ):
            for name in ("staging", "serving"):
                refresh.capture(rows, Path(tmp) / name)
            with patch.object(refresh, "MAX_METADATA", 7), self.assertRaisesRegex(
                ValueError, "exceeds 7 metadata bytes"
            ):
                refresh.capture(rows, Path(tmp) / "oversized")

    def test_failed_metadata_read_aborts_before_signing(self):
        rows = [{"store_path": f"/nix/store/{i:032d}-tool"} for i in range(8)]
        with (
            TemporaryDirectory() as tmp,
            patch.object(refresh, "approved", return_value=json.dumps(rows)),
            patch.object(refresh, "fetch", side_effect=OSError("unavailable")) as fetch,
            patch.object(refresh.subprocess, "check_output") as catalog,
        ):
            with self.assertRaisesRegex(OSError, "unavailable"):
                refresh.refresh(Path(tmp), False, None)
            self.assertLessEqual(fetch.call_count, refresh.CAPTURE_WORKERS)
            catalog.assert_not_called()

    def test_a_missing_object_names_every_row_that_needs_it(self):
        # b and c share a library that needs the missing object. a does not.
        name = {n: d * 32 + "-" + n for n, d in zip(("a", "b", "c", "lib", "gone"), "01234")}
        refs = {"a": [], "b": ["lib"], "c": ["lib"], "lib": ["gone", "lib"]}
        keys = {v[:32] + ".narinfo": k for k, v in name.items()}
        rows = [{"store_path": "/nix/store/" + name[n]} for n in "abc"]

        def read(key):
            if keys[key] == "gone":
                raise refresh.Unavailable("the cache has no gone")
            return f"References: {' '.join(name[r] for r in refs[keys[key]])}\n".encode()

        with patch.object(refresh, "fetch", side_effect=read):
            with TemporaryDirectory() as tmp:
                out = refresh.capture(rows, Path(tmp) / "cache", lambda _: None)
            self.assertEqual([entry["row"] for entry in out], rows[1:])
            self.assertEqual({entry["reason"] for entry in out}, {"the cache has no gone"})
            # The second capture has no check, so a missing object stops it.
            with TemporaryDirectory() as tmp, self.assertRaises(refresh.Unavailable):
                refresh.capture(rows, Path(tmp) / "cache")

    def test_an_unavailable_cache_stops_at_the_limit(self):
        rows = [
            {"tool": f"t{i}", "version": "1", "system": "x86_64-linux",
             "store_path": f"/nix/store/{i:032d}-tool"}
            for i in range(300)
        ]
        with (
            TemporaryDirectory() as tmp,
            patch.object(refresh, "approved", return_value=json.dumps(rows)),
            patch.object(refresh, "fetch", side_effect=refresh.Unavailable("down")) as fetch,
            patch.object(refresh.subprocess, "check_output") as catalog,
            self.assertRaisesRegex(ValueError, "4 of 300 rows are unusable, more than 1%"),
        ):
            refresh.refresh(Path(tmp), False, None)
        self.assertLess(fetch.call_count, 20)
        catalog.assert_not_called()

    def test_leaves_out_and_names_rows_that_are_missing_or_do_not_install(self):
        rows = [
            {"tool": f"t{i}", "version": "1", "system": "x86_64-linux",
             "store_path": f"/nix/store/{i:032d}-tool"}
            for i in range(200)
        ]
        rows[7] = {"preferred": rows[7]}
        failed = [{"row": rows[3], "reason": "bad | link\n::error::x"}]

        def stage(args, **_):
            staged = [json.loads(Path(path).read_bytes()) for path in args[8:]]
            self.assertEqual(staged, rows[:3] + rows[4:7] + rows[8:])
            raise RuntimeError("stop before signing fixture")

        def read(name, method="GET"):
            if name == f"{7:032d}.narinfo":
                raise refresh.Unavailable("the cache has no such object")
            return b"URL: nar/a.nar.xz\nReferences: \n"

        output = io.StringIO()
        with (
            TemporaryDirectory() as tmp,
            patch.dict("os.environ", LEFT_OUT=json.dumps(failed), GITHUB_STEP_SUMMARY=tmp + "/summary",
                       INDEX_SIGNING_SEED=base64.b64encode(bytes(32)).decode()),
            patch.object(refresh, "approved", return_value=json.dumps(rows)),
            patch.object(refresh, "fetch", side_effect=read),
            patch.object(refresh, "check_build"),
            patch.object(refresh, "reconcile", return_value=(bytes(32), Mock())),
            patch.object(refresh.subprocess, "check_output", side_effect=stage),
            patch.object(refresh, "confirm") as confirm,
            contextlib.redirect_stdout(output),
        ):
            with self.assertRaisesRegex(RuntimeError, "stop before signing fixture"):
                refresh.refresh(Path(tmp), True, None)
            summary = Path(tmp, "summary").read_text()
        self.assertIn("2 of 200 approved rows left out", summary)
        self.assertIn("| t3 | 1 | x86\\_64-linux | bad \\| link ::error::x |\n", summary)
        self.assertIn("| t7 | 1 | x86\\_64-linux | the cache has no such object |\n", summary)
        self.assertEqual(len(output.getvalue().splitlines()), 2)
        self.assertEqual([call.args[1]["tool"] for call in confirm.call_args_list], ["t3", "t7"])

    def test_leaves_out_rows_without_an_archive(self):
        # a and b share a library, whose archive is gone. c has its own.
        rows = [{"tool": n, "store_path": f"/nix/store/{n * 32}-{n}"} for n in "abc"]
        refs = {"a": "l", "b": "l b", "c": "", "l": ""}
        asked = []

        def head(url, method):
            asked.append((url, method))
            if url == "nar/l.nar.xz":
                raise refresh.Unavailable("the cache has no nar/l.nar.xz")

        with TemporaryDirectory() as tmp, patch.object(refresh, "fetch", side_effect=head):
            cache = Path(tmp)
            for name, needs in refs.items():
                needs = " ".join(f"{n * 32}-{n}" for n in needs.split())
                (cache / f"{name * 32}.narinfo").write_text(
                    f"URL: nar/{name}.nar.xz\nReferences: {needs}\n"
                )
            seen = []
            out = refresh.without_archive(rows, cache, seen.append)
            self.assertEqual([entry["row"]["tool"] for entry in out], ["a", "b"])
            self.assertEqual(seen, [out])
            self.assertEqual(sorted(asked), [(f"nar/{n}.nar.xz", "HEAD") for n in "abcl"])
            with self.assertRaisesRegex(ValueError, "limit"):
                refresh.without_archive(rows, cache, Mock(side_effect=ValueError("limit")))
            # A refusal says something else is wrong.
            with (
                patch.object(refresh, "fetch", side_effect=ValueError("403")),
                self.assertRaisesRegex(ValueError, "403"),
            ):
                refresh.without_archive(rows, cache, seen.append)
            for bad in ("https://example.com/x", "nar/../x", ""):
                (cache / f"{'c' * 32}.narinfo").write_text(f"URL: {bad}\nReferences: \n")
                with self.assertRaisesRegex(ValueError, "invalid archive address"):
                    refresh.without_archive(rows, cache, seen.append)

    def test_leaves_out_only_what_a_signed_object_misses(self):
        row = {"tool": "t", "system": "x86_64-linux", "store_path": "/nix/store/" + "0" * 32 + "-t"}
        gone, there = "1" * 32 + ".narinfo", "2" * 32 + ".narinfo"
        with TemporaryDirectory() as tmp:
            work = Path(tmp)
            (work / "staging").mkdir()
            (work / "staging" / there).touch()
            (work / "staging" / ("0" * 32 + ".narinfo")).write_text(
                f"References: {'0' * 32}-t {'1' * 32}-gone {'2' * 32}-there\n"
            )

            def run(code, error):
                def verify(*_, **__):
                    if code == 0:
                        (work / "left-out").mkdir()
                    return Mock(returncode=code, stderr=error.encode())

                with patch.object(refresh.subprocess, "run", side_effect=verify) as verifier:
                    refresh.confirm("cli", row, work / "staging", work)
                # The row's own object and the delivered one it refers to.
                self.assertEqual(verifier.call_count, 2)

            run(0, "")
            run(1, f"cache request {gone} failed: No such file or directory")
            for error in (
                f"cache request {there} failed: Permission denied",
                "/nix/store/x: no valid trusted signature",
                "",
            ):
                with self.subTest(error=error), self.assertRaisesRegex(RuntimeError, "cannot leave out t on"):
                    run(1, error)

    def test_publishing_needs_the_result_of_the_install_check(self):
        with (
            TemporaryDirectory() as tmp,
            patch.dict("os.environ"),
            patch.object(refresh, "approved", return_value=b"[{}]"),
            patch.object(refresh, "capture") as capture,
        ):
            os.environ.pop("LEFT_OUT", None)
            with self.assertRaises(KeyError):
                refresh.refresh(Path(tmp), True, None)
            capture.assert_not_called()

    def test_publishing_merges_linux_arm64_left_out_and_checks_linux_arm64_archives(self):
        arm_row = {
            "tool": "t", "version": "1", "system": "aarch64-linux",
            "store_path": "/nix/store/" + "0" * 32 + "-t",
        }
        other_rows = [
            {
                "tool": f"k{i}", "version": "1", "system": "x86_64-linux",
                "store_path": f"/nix/store/{i:032d}-k{i}",
            }
            for i in range(100)
        ]
        all_rows = [arm_row, *other_rows]
        checked_systems = []

        def fake_without_archive(linux_rows, staging, check):
            checked_systems.extend(r["system"] for r in linux_rows)
            return []

        with (
            TemporaryDirectory() as tmp,
            patch.dict("os.environ", {
                "LEFT_OUT": "[]",
                "LEFT_OUT_LINUX_ARM64": json.dumps([{"row": arm_row, "reason": "cache 404"}]),
            }),
            patch.object(refresh, "approved", return_value=json.dumps(all_rows).encode()),
            patch.object(refresh, "capture", return_value=[]),
            patch.object(refresh, "without_archive", side_effect=fake_without_archive),
            patch.object(refresh, "confirm") as confirm,
            patch.object(refresh, "report"),
            patch.object(refresh, "check_build", side_effect=RuntimeError("stop-before-sign")),
        ):
            with self.assertRaisesRegex(RuntimeError, "stop-before-sign"):
                refresh.refresh(Path(tmp), True, None)
        self.assertIn("aarch64-linux", checked_systems)
        self.assertIn("x86_64-linux", checked_systems)
        confirm.assert_called_once()
        self.assertEqual(confirm.call_args.args[1], arm_row)

    def test_only_an_object_the_cache_does_not_deliver_is_unavailable(self):
        class Connection:
            def __init__(self, *_, **__):
                pass

            def request(self, *_, **__):
                pass

            def getresponse(self):
                if isinstance(answer, Exception):
                    raise answer
                if isinstance(answer[1], Exception):
                    return Mock(status=answer[0], read=Mock(side_effect=answer[1]))
                return Mock(status=answer[0], read=lambda _: answer[1])

            def close(self):
                pass

        with (
            patch.object(refresh, "HTTPSConnection", Connection),
            patch.object(refresh.time, "sleep"),
        ):
            for answer in (404, b""), (503, b""), TimeoutError("timed out"):
                with self.subTest(answer=answer), self.assertRaises(refresh.Unavailable):
                    refresh.fetch("a.narinfo")
            answer = refresh.SSLCertVerificationError("wrong certificate")
            with self.assertRaises(refresh.SSLCertVerificationError):
                refresh.fetch("a.narinfo")
            slow = TimeoutError("timed out")
            for answer in (200, bytes(65537)), (302, b""), (403, b""), (403, slow):
                with self.subTest(answer=answer), self.assertRaises(ValueError):
                    refresh.fetch("a.narinfo")

    @patch.object(refresh, "fetch")
    def test_recursive_capture_is_bounded_by_cache_object_names(self, fetch):
        root = "0" * 32 + "-root"
        leaf = "1" * 32 + "-lib"
        rows = [{"store_path": "/nix/store/" + root}]
        with TemporaryDirectory() as tmp:
            fetch.side_effect = [
                f"References: {root} {leaf}\n".encode(),
                b"StorePath: leaf\n",
            ]
            refresh.capture(rows, Path(tmp) / "cache")
            self.assertEqual(fetch.call_count, 2)
            fetch.side_effect = [b"References: ../elsewhere\n"]
            with self.assertRaises(ValueError):
                refresh.capture(rows, Path(tmp) / "bad")
