import contextlib
import hashlib
import io
import json
import subprocess
import sys
import tempfile
import types
import unittest
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import nixpkgs  # noqa: E402
import report  # noqa: E402
import run  # noqa: E402
import scoreboard  # noqa: E402


def git(directory, *args):
    subprocess.run(
        ["git", "-c", "protocol.file.allow=always", "-c", "user.name=t", "-c", "user.email=t@example.invalid",
         "-C", str(directory), *args],
        check=True, capture_output=True, env=scoreboard.git_env())


def repository(path, submodule=None):
    """A repository with one file and maybe a submodule whose edits it hides."""
    path.mkdir(parents=True)
    git(path, "init", "-q", "-b", "main")
    (path / "file").write_text("content\n")
    if submodule:
        git(path, "submodule", "add", str(submodule), "sub")
        git(path, "config", "-f", ".gitmodules", "submodule.sub.ignore", "all")
    git(path, "add", "-A")
    git(path, "commit", "-qm", "test")


class CheckProjectTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        root = Path(temporary.name)
        repository(root / "nested")
        repository(root / "sub", root / "nested")
        repository(root / "project", root / "sub")
        (root / "data" / "git").mkdir(parents=True)
        self.project = root / "data" / "git" / "01"
        git(root, "clone", "-q", str(root / "project"), str(self.project))
        git(self.project, "submodule", "update", "--init", "--recursive")
        for hook in self.project.glob(".git/hooks/*"):
            hook.unlink()

        def output(*args):
            return subprocess.run(["git", "-C", str(self.project), *args], check=True,
                                  capture_output=True, env=scoreboard.git_env()).stdout

        listing = output("ls-files", "-s", "-z", "--recurse-submodules")
        self.assertIn(b"\tsub/sub/file\0", listing)
        self.assertNotIn(b"160000 ", listing)
        (root / "data" / "git" / "01.tracked").write_bytes(listing)
        commit = output("rev-parse", "HEAD").decode().strip()
        self.ctx = types.SimpleNamespace(data=root / "data", cohort={"01": ("01", "o/r", commit)})

    def check(self):
        return scoreboard.check_project(self.ctx, "01")

    def test_unchanged_submodules(self):
        self.assertEqual(self.check(), {"status": "ok", "problems": []})

    def test_changes_that_gitmodules_hides(self):
        for path in ("file", "sub/file", "sub/sub/file", "sub/extra", "sub/sub/extra"):
            with self.subTest(path):
                file = self.project / path
                before = file.read_bytes() if file.exists() else None
                file.write_text("edited\n")
                self.assertEqual(self.check()["status"], "error")
                if before is None:
                    file.unlink()
                else:
                    file.write_bytes(before)
        self.assertEqual(self.check()["status"], "ok")


class MissingInputTest(unittest.TestCase):
    """`fetch` reports success without an input that it cannot have."""

    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.data = Path(temporary.name)
        project = self.data / "git" / "01"
        for directory in (project, self.data / "nars", self.data / "fetch"):
            directory.mkdir(parents=True)
        (project / "flake.lock").write_text(json.dumps({"root": "root", "nodes": {
            "root": {"inputs": {"a": "a", "b": "b", "c": "c"}},
            "a": {"locked": {"narHash": "sha256-a"}},
            "b": {"locked": {"narHash": "sha256-b"}},
            # As for seeding, an input without a narHash is not looked for.
            "c": {"locked": {"type": "path"}},
        }}))
        self.add("sha256-a")
        (self.data / "fetch" / "01.json").write_text(
            '{"status":"ok","inputs":["a"],"unavailable":{"b":"HTTP 404"}}\n')

    def add(self, sri):
        (self.data / "nars" / f"{hashlib.sha256(sri.encode()).hexdigest()}.nar").write_bytes(b"")

    def compare(self):
        return run.compare_project(self.data, self.data / "results", None, types.SimpleNamespace(ifd=None),
                                   "01", "o/r", ["package", "shell"], "x86_64-linux")

    def test_offline_comparison_is_not_ready(self):
        with mock.patch.object(run, "seed", side_effect=AssertionError("seeded")):
            rows = self.compare()
        self.assertEqual([row["kind"] for row in rows], ["package", "shell"])
        for row in rows:
            self.assertEqual(row["verdict"], "not-ready")
            self.assertEqual(row["native"], {"status": "skipped", "error": "not ready: missing input b: HTTP 404"})
            self.assertEqual(row["nix"], {"status": "skipped"})
            self.assertIn("started", row)
        self.assertIn("**not ready**", report.table(rows, {}))
        self.assertIn("HTTP 404", report.table(rows, {}))

    def test_complete_project_is_seeded(self):
        self.add("sha256-b")
        with mock.patch.object(run, "seed", return_value="stop here"):
            rows = self.compare()
        self.assertEqual({row["verdict"] for row in rows}, {"setup-error"})
        self.assertIn("stop here", rows[0]["native"]["error"])

    def test_input_without_a_recorded_reason(self):
        (self.data / "fetch" / "01.json").unlink()
        self.assertEqual(self.compare()[0]["native"]["error"], "not ready: missing input b: never fetched")

    def test_recorded_run_keeps_the_reason(self):
        reason = "not ready: missing input b: HTTP 404"
        results = self.data / "results"
        results.mkdir()
        (self.data / "cohort.tsv").write_text("01\to/r\trev\n")
        (self.data / "tool").write_text("")
        argv = ["run.py", str(self.data), str(self.data / "tool"), "--recorded-nix", "--jobs", "1"]
        for native in ({"status": "ok", "derivations": 3, "seconds": 1, "rss_mib": 1},
                       {"status": "error", "error": "jdix failed", "seconds": 1, "rss_mib": 1}):
            with self.subTest(native["status"]):
                (results / "results.json").write_text(json.dumps(self.compare()))
                # The second run reads what the first one published.
                for _ in range(2):
                    printed = io.StringIO()
                    with mock.patch.object(sys, "argv", argv), \
                            mock.patch.object(run, "native_eval", return_value=native), \
                            mock.patch.object(run.signal, "signal"), \
                            contextlib.redirect_stderr(printed):
                        run.main()
                    self.assertIn(f"01 {reason}\n", printed.getvalue())
                    self.assertNotIn("jdix failed", printed.getvalue())
                    rows = json.loads((results / "results.json").read_text())
                    self.assertEqual([row["verdict"] for row in rows], ["not-ready"] * 2)
                    self.assertEqual(rows[0]["native"], native)
                    self.assertIn(reason, report.table(rows, {}))
        # A row without the reason, as an earlier version published it.
        old = [{key: value for key, value in row.items() if key != "not_ready"} for row in rows]
        with mock.patch.object(run, "native_eval", return_value=native):
            again = run.recorded_project(self.data, results, None, old, "x86_64-linux")
        self.assertEqual(again[0]["not_ready"], "not ready: no recorded reason")

    def prepare(self, script):
        binary = self.data / "tool"
        binary.write_text("#!/bin/sh\n" + script)
        binary.chmod(0o755)
        nixpkgs.prepare(self.data, binary)

    def test_nixpkgs_prepare_needs_its_archive(self):
        success = """echo '{"status":"ok","unavailable":%s}'\n"""
        with self.assertRaises(SystemExit) as stopped:
            self.prepare(success % '{"nixpkgs":"HTTP 404"}')
        self.assertEqual(str(stopped.exception), "the pinned nixpkgs is not in the cache: nixpkgs: HTTP 404")
        # Nothing but the archive itself counts.
        with self.assertRaises(SystemExit):
            self.prepare(success % "{}")
        self.add(nixpkgs.NAR_HASH)
        self.prepare(success % "{}")


class FragmentQuotingTest(unittest.TestCase):
    def test_quote_attr(self):
        self.assertEqual(scoreboard.quote_attr("default"), "default")
        self.assertEqual(scoreboard.quote_attr("jq"), "jq")
        self.assertEqual(scoreboard.quote_attr("my-pkg_1'"), "my-pkg_1'")
        self.assertEqual(scoreboard.quote_attr("0.10.0"), '"0.10.0"')
        self.assertEqual(scoreboard.quote_attr("0.10.1"), '"0.10.1"')
        self.assertEqual(scoreboard.quote_attr("beta.cargo"), '"beta.cargo"')
        self.assertEqual(
            scoreboard.quote_attr("aarch64-android:lib:simplex-chat"),
            '"aarch64-android:lib:simplex-chat"',
        )
        self.assertEqual(scoreboard.quote_attr("0_10_0"), '"0_10_0"')
        self.assertEqual(scoreboard.quote_attr("café"), '"café"')
        self.assertEqual(scoreboard.quote_attr(r"foo\bar"), r'"foo\\bar"')
        self.assertEqual(scoreboard.quote_attr("foo\tbar"), r'"foo\tbar"')
        self.assertEqual(scoreboard.quote_attr("foo\nbar"), r'"foo\nbar"')
        self.assertEqual(scoreboard.quote_attr("foo\rbar"), r'"foo\rbar"')
        self.assertEqual(scoreboard.quote_attr('a"b'), r'"a\"b"')
        self.assertEqual(scoreboard.quote_attr("${foo}"), r'"\${foo}"')

    def test_native_fragment(self):
        self.assertEqual(scoreboard.native_fragment(""), "")
        self.assertEqual(scoreboard.native_fragment("default"), "default")
        self.assertEqual(scoreboard.native_fragment("jq"), "jq")
        self.assertEqual(scoreboard.native_fragment("0.10.0"), '"0.10.0"')
        self.assertEqual(scoreboard.native_fragment("beta.cargo"), '"beta.cargo"')
        self.assertEqual(scoreboard.native_fragment("café"), "café")
        self.assertEqual(scoreboard.native_fragment(r"foo\bar"), r"foo\bar")
        self.assertEqual(scoreboard.native_fragment("foo\tbar"), "foo\tbar")
        with self.assertRaises(ValueError):
            scoreboard.native_fragment('a."b')

    def test_attr_path_uses_same_quoting(self):
        self.assertEqual(
            scoreboard.attr_path("packages", None, "x86_64-linux"),
            "packages.x86_64-linux",
        )
        self.assertEqual(
            scoreboard.attr_path("packages", "default", "x86_64-linux"),
            "packages.x86_64-linux.default",
        )
        self.assertEqual(
            scoreboard.attr_path("packages", "0.10.0", "x86_64-linux"),
            'packages.x86_64-linux."0.10.0"',
        )

    def test_compare_selection_quotes_fragment_for_native_eval(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            ctx = types.SimpleNamespace(
                data=tmp_path,
                binary=tmp_path / "real-flakes",
                system="x86_64-linux",
            )
            selection = scoreboard.Selection("84", "package", "0.10.0", "-", False)
            row = {"name": selection.fragment}
            seen = []

            def fake_native_eval(data, binary, pid, kind, name, out, system, nix_root_hash, online, ifd):
                seen.append(name)
                return {"status": "ok", "drv_path": "/nix/store/fake.drv"}

            with (
                mock.patch.object(scoreboard.h, "native_eval", side_effect=fake_native_eval),
                mock.patch.object(scoreboard.h, "official", return_value={"status": "ok"}),
                mock.patch.object(scoreboard.h, "verdict", return_value="match"),
            ):
                scoreboard.compare_selection(
                    ctx,
                    nix=None,
                    online=None,
                    dirs=types.SimpleNamespace(own=tmp_path),
                    pid="84",
                    out=tmp_path,
                    selection=selection,
                    attribute='packages.x86_64-linux."0.10.0"',
                    nix_root_hash="sha256-test",
                    row=row,
                    ifd=False,
                )

            self.assertEqual(seen, ['"0.10.0"'])
            self.assertEqual(row["name"], "0.10.0")

    def test_native_selection_quotes_fragment_for_realize(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            git_dir = tmp_path / "git"
            git_dir.mkdir()
            (git_dir / "84.meta").write_text("deadbeef 0\n")
            ctx = types.SimpleNamespace(
                data=tmp_path,
                results=tmp_path / "results",
                binary=tmp_path / "real-flakes",
                system="x86_64-linux",
            )
            selection = scoreboard.Selection("84", "package", "0.10.0", "-", True)
            row = {"native": {"drv_path": "/nix/store/fake.drv"}}
            commands = []

            def fake_run_limited(cmd, timeout, grace, stdout, stderr, stdin, env):
                commands.append(cmd)
                stdout.write(b'{"status": "ok", "drv_path": "/nix/store/fake.drv"}\n')
                return 0

            with (
                mock.patch.object(scoreboard.h, "run_limited", side_effect=fake_run_limited),
                mock.patch.object(scoreboard.h, "time_command", return_value=[]),
                mock.patch.object(scoreboard.h, "read_time", return_value=(0.1, 10)),
                mock.patch.object(scoreboard.h, "disk_mib", return_value={}),
                mock.patch.object(scoreboard, "audit", return_value={}),
            ):
                scoreboard.native_selection(ctx, selection, row, tmp_path / "work")

            self.assertEqual(len(commands), 2)
            for cmd in commands:
                idx = cmd.index("package")
                self.assertEqual(cmd[idx + 1], '"0.10.0"')


class LogTailTest(unittest.TestCase):
    def test_window_starting_on_line_boundary_keeps_first_line(self):
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / "build.log"
            window = scoreboard.LOG_TAIL_READ_BYTES
            first = "a" * (window // 2)
            second = "b" * (window // 2 - 1)
            log.write_text("prefix\n" + first + "\n" + second + "\n")
            tail = scoreboard.log_tail(log, max_bytes=window)
            self.assertEqual(tail, first + "\n" + second)

    def test_long_newline_terminated_final_line_is_not_dropped(self):
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / "build.log"
            window = scoreboard.LOG_TAIL_READ_BYTES
            log.write_text("ok\n" + ("E" * (window + 100)) + "\n")
            tail = scoreboard.log_tail(log, max_bytes=64)
            self.assertEqual(tail, "E" * 64)

    def test_byte_cap_on_line_boundary_keeps_first_complete_line(self):
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / "build.log"
            log.write_text("discard\nkeep1\nkeep2\n")
            tail = scoreboard.log_tail(log, max_bytes=len("keep1\nkeep2"))
            self.assertEqual(tail, "keep1\nkeep2")


class ErrorTailTest(unittest.TestCase):
    def test_quoted_source_is_dropped_and_positions_stay(self):
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / "names.err"
            log.write_text(
                "error:\n"
                "       … while calling the 'example' builtin\n"
                "         at /nix/store/x/a.nix:9:3:\n"
                "            8| let\n"
                "            9|   secret = 1;\n"
                "             |   ^\n"
                "           10|\n"
                "\n"
                "       error: undefined variable 'b' | c\n")
            text = scoreboard.h.error_tail(log, 2000)
            self.assertEqual(text, "error:\n"
                             "       … while calling the 'example' builtin\n"
                             "         at /nix/store/x/a.nix:9:3:\n"
                             "\n"
                             "       error: undefined variable 'b' | c\n")
            self.assertEqual(scoreboard.h.error_tail(log, 4), "| c\n")
            self.assertEqual(scoreboard.log_tail(log), text.rstrip("\n"))
            log.write_text("123|build step failed\n  4| retry\n"
                           "  at «string»:1:2:\n   1| secret")
            self.assertEqual(scoreboard.h.error_tail(log, 2000),
                             "123|build step failed\n  4| retry\n  at «string»:1:2:\n")
            self.assertEqual(scoreboard.h.error_tail(log.with_name("none"), 4), "")
            # A command's own position line names no column.
            log.write_text("  at job.log:9:\n123|build step failed\n  4| retry\n")
            self.assertEqual(scoreboard.h.error_tail(log, 2000), log.read_text())

    def test_quoted_source_is_dropped_across_the_read_window(self):
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / "names.err"
            quoted = ("  at /nix/store/x/a.nix:2:3:\n   1| secret\n   2| secret\n"
                      "    |   ^\n   3| secret\n   4| secret\nend\n")
            log.write_text("start\n" * 40 + quoted)
            for window in range(8, len(quoted) + 8):
                with mock.patch.object(scoreboard, "LOG_TAIL_READ_BYTES", window):
                    self.assertNotIn("secret", scoreboard.log_tail(log, max_bytes=4))
                    self.assertNotIn("secret", scoreboard.log_tail(log, max_bytes=window // 2))
            log.write_text("start\n" * 40 + "1|step\n2|step\n")
            with mock.patch.object(scoreboard, "LOG_TAIL_READ_BYTES", 8):
                self.assertEqual(scoreboard.log_tail(log, max_bytes=6), "2|step")

    def test_quoted_source_is_dropped_when_only_part_of_its_line_is_read(self):
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / "names.err"
            log.write_text("  at /nix/store/x/a.nix:1:1:\n   1| " + "secret" * 20 + "\n")
            with mock.patch.object(scoreboard, "LOG_TAIL_READ_BYTES", 8):
                self.assertEqual(scoreboard.log_tail(log, max_bytes=4), "1:1:")
                with mock.patch.object(scoreboard, "LOG_TAIL_MAX_READ_BYTES", 32):
                    self.assertEqual(scoreboard.log_tail(log, max_bytes=4), "")

    def test_numbered_lines_past_the_read_limit_are_dropped(self):
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / "names.err"
            log.write_text("  at /nix/store/x/a.nix:1:1:\n" + "   1| secret\n" * 40 + "end\n")
            with mock.patch.object(scoreboard, "LOG_TAIL_READ_BYTES", 16), \
                    mock.patch.object(scoreboard, "LOG_TAIL_MAX_READ_BYTES", 64):
                self.assertEqual(scoreboard.log_tail(log, max_bytes=8), "end")

    def test_a_long_line_before_lines_that_only_hold_escapes_is_kept(self):
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / "names.err"
            for blank in ("\x1b[0m\n", "\x01\n", " \n"):
                with self.subTest(blank=blank):
                    log.write_text("first\nerror: " + "x" * 40 + "\n" + blank)
                    with mock.patch.object(scoreboard, "LOG_TAIL_READ_BYTES", 16):
                        self.assertEqual(scoreboard.log_tail(log, max_bytes=8), "x" * 8)


class ScoreboardFixesTest(unittest.TestCase):
    def test_enumerate_project_inits_ifd_cache_and_keeps_seed_error(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            ctx = types.SimpleNamespace(
                data=tmp_path,
                results=tmp_path / "results",
                system="x86_64-linux",
                cohort={"01": ("01", "owner/repo")},
                slug=lambda pid: "owner/repo",
            )
            calls = []

            def fake_seed(nix, data, pid, dirs, missing_ok=True):
                calls.append(("seed", dirs.ifd))
                return "seed boom" if dirs.ifd else None

            class FakeNix:
                def __init__(self, *args, **kwargs):
                    pass

                def run(self, dirs, project, args, out, err):
                    err.write_text("unable to start any build\n")
                    return (1, 0.1, 10)

            with (
                mock.patch.object(scoreboard.h, "DARWIN", False),
                mock.patch.object(scoreboard, "Nix", FakeNix),
                mock.patch.object(scoreboard.h, "seed", side_effect=fake_seed),
                mock.patch.object(scoreboard.h, "ifd_cache", side_effect=lambda d: calls.append(("ifd_cache", d))),
                mock.patch.object(scoreboard.h, "enumerate_expressions", return_value={"packages": "1"}),
                mock.patch.object(scoreboard, "metadata_expressions", return_value={}),
                mock.patch.object(scoreboard, "resolve_imports") as mock_resolve,
            ):
                result = scoreboard.enumerate_project(ctx, "01")

            self.assertIn(("ifd_cache", tmp_path), calls)
            self.assertLess(calls.index(("ifd_cache", tmp_path)), calls.index(("seed", True)))
            self.assertEqual(result["errors"]["seed"], "seed boom")
            mock_resolve.assert_not_called()

    def test_resolve_imports_uses_one_deadline_and_stops_when_exhausted(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            ctx = types.SimpleNamespace(data=tmp_path, system="x86_64-linux")
            stderr = tmp_path / "eval.err"
            stdout = tmp_path / "eval.out"
            now = [100.0]
            timeouts = []

            class FakeNix:
                def __init__(self, *args, **kwargs):
                    pass

                def timed(self, dirs, project, args, out, err, timeout):
                    timeouts.append((args[0], timeout))
                    if args[0] == "eval":
                        err.write_text("Cannot build '/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-foo.drv'.\n"
                                       "Reason: local builds are disabled\n")
                        now[0] += 10.0
                        return (1, 10.0, 10)
                    now[0] += 20.0
                    return (0, 20.0, 10)

            with (
                mock.patch.object(scoreboard, "PHASE_TIMEOUT", 25),
                mock.patch.object(scoreboard.time, "monotonic", side_effect=lambda: now[0]),
                mock.patch.object(scoreboard, "Nix", FakeNix),
            ):
                rc, obtained = scoreboard.resolve_imports(
                    ctx, types.SimpleNamespace(), tmp_path, ["eval"], stdout, stderr
                )

            self.assertEqual(rc, 1)
            self.assertEqual(obtained, ["/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-foo.drv"])
            # First eval gets full 25s, obtain's plan gets remaining 15s, then deadline is exceeded.
            self.assertEqual(timeouts, [("eval", 25.0), ("build", 15.0)])

    def test_compare_project_busy_lock_returns_setup_error(self):
        import fcntl

        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            (tmp_path / "ifd-state").mkdir()
            lock_path = tmp_path / "ifd-state" / "01.lock"
            sel = scoreboard.Selection("01", "package", "default", "-", True)
            ctx = types.SimpleNamespace(
                data=tmp_path,
                results=tmp_path / "results",
                binary=tmp_path / "real-flakes",
                system="x86_64-linux",
                selections={"01": [sel]},
                slug=lambda pid: "owner/repo",
                names=lambda pid: {},
            )
            with open(lock_path, "w") as held:
                fcntl.flock(held, fcntl.LOCK_EX | fcntl.LOCK_NB)
                with (
                    mock.patch.object(scoreboard.h, "Nix"),
                    mock.patch.object(scoreboard.h, "Dirs"),
                ):
                    rows = scoreboard.compare_project(ctx, "01")

            self.assertIn(sel.key, rows)
            self.assertEqual(rows[sel.key]["verdict"], "setup-error")
            self.assertTrue(rows[sel.key]["lock_busy"])
            self.assertIn("01.lock", rows[sel.key]["native"]["error"])

    def test_stage_compare_skips_publish_for_busy_lock_rows(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            ctx = types.SimpleNamespace(
                data=tmp_path,
                results=tmp_path / "results",
                system="aarch64-darwin",
                jobs=1,
            )
            busy_rows = {
                "01:package:default": {
                    "verdict": "setup-error",
                    "lock_busy": True,
                    "native": {"status": "error", "error": "setup: busy"},
                    "nix": {"status": "skipped"},
                }
            }
            with (
                mock.patch.object(scoreboard, "compare_project", return_value=busy_rows),
                mock.patch.object(scoreboard, "publish") as mock_publish,
            ):
                scoreboard.stage_compare(ctx, ["01"], recorded_only=False)
            mock_publish.assert_not_called()

    def test_update_regressions_locks_and_writes_atomically(self):
        with tempfile.TemporaryDirectory() as tmp:
            ledger_path = Path(tmp) / "regressions.tsv"
            ledger_path.write_text(
                "# id\tkind\tfragment\tstatus\tfirst differing derivation\n"
                "01\tpackage\t-\topen\tfoo.drv\n"
            )
            sel = scoreboard.Selection("02", "package", "bar", "-", False)
            ctx = types.SimpleNamespace(selections={"02": [sel]})
            compared = {sel.key: {"verdict": "mismatch", "diff": {"differing": ["bar.drv"]}}}
            ledger, cases, problems = scoreboard.update_regressions(
                ctx, compared, ["02"], record=True, path=ledger_path
            )
            self.assertEqual(problems, [])
            self.assertEqual(len(cases), 1)
            self.assertIn(("01", "package", ""), ledger)
            self.assertIn(("02", "package", "bar"), ledger)
            self.assertTrue((Path(tmp) / "regressions.tsv.lock").exists())
            text = ledger_path.read_text()
            self.assertIn("01\tpackage\t-\topen\tfoo.drv", text)
            self.assertIn("02\tpackage\tbar\topen\tbar.drv", text)

    def test_rerun_section_uses_set_e(self):
        linux_ctx = types.SimpleNamespace(system="x86_64-linux", nix_cold=scoreboard.COLD_MODES[0])
        darwin_ctx = types.SimpleNamespace(system="aarch64-darwin", nix_cold=scoreboard.COLD_MODES[0])
        linux = "\n".join(scoreboard.rerun_section(linux_ctx, ["01"]))
        darwin = "\n".join(scoreboard.rerun_section(darwin_ctx, ["01"]))
        self.assertEqual(linux.count("set -e"), 1)
        self.assertEqual(darwin.count("set -e"), 2)

    def test_comparison_id_includes_native_binary_digest(self):
        sel = scoreboard.Selection("01", "package", "default", "-", True)
        row = {
            "verdict": "match",
            "nix": {"status": "ok", "drv_path": "/nix/store/a.drv", "program": None},
            "native": {"drv_path": "/nix/store/a.drv"},
        }
        old_native = scoreboard.comparison_id(sel, row, "native", "aaa")
        new_native = scoreboard.comparison_id(sel, row, "native", "bbb")
        self.assertNotEqual(old_native, new_native)
        self.assertEqual(
            scoreboard.comparison_id(sel, row, "nix", "aaa"),
            scoreboard.comparison_id(sel, row, "nix", "bbb"),
        )


class SelectTest(unittest.TestCase):
    def draft(self, slug, ecosystem, kind, inputs=None):
        categories = {"package": "packages", "app": "apps", "shell": "devShells"}
        names = {c: [] for c in ("packages", "apps", "devShells", "legacy")}
        names[categories[kind]] = ["default"]
        ctx = types.SimpleNamespace(cohort={"p1": ["p1", slug, "rev", ecosystem]}, slug=lambda pid: slug)
        with mock.patch.object(scoreboard, "shell_inputs", return_value=inputs):
            rows = scoreboard.draft_project(ctx, "p1", names, "x86_64-linux")
        return next(row[3] for row in rows if row[1] == kind)

    def test_a_node_shell_runs_a_script(self):
        self.assertEqual(self.draft("a/b", "node", "shell"), "node -e 0")
        self.assertEqual(self.draft("a/b", "nix", "shell", ["nodejs"]), "node -e 0")

    def test_projects_have_their_own_arguments(self):
        self.assertEqual(self.draft("a/b", "node", "package"), "--version")
        self.assertEqual(self.draft("snowfallorg/frost", "node", "package"), "--help")
        self.assertEqual(self.draft("numtide/devshell", "nix", "package"), "mdbook --version")
        # The table is by kind.
        self.assertEqual(self.draft("snowfallorg/frost", "node", "shell"), "node -e 0")


class DrvContextTest(unittest.TestCase):
    def test_failing_drv_context_extracts_v4_and_legacy_metadata(self):
        import json

        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            results = tmp_path / "results"
            compare_dir = results / "compare" / "66" / "shell.-"
            compare_dir.mkdir(parents=True)
            pypi_drv = "5rj6drsq9kgvg8klgpc2cispflz7dz1g-levenshtein-0.27.3.whl.drv"
            fixed_drv = "b5fp44kdp69c5dwk2nnh41zp0l77r1cg-cli-128-fixed-empty.drv"
            (compare_dir / "shell.native.json").write_text(json.dumps({
                "derivations": {
                    pypi_drv: {
                        "builder": "/nix/store/bash/bin/bash",
                        "args": ["-e", "/nix/store/cpvmgsf60c4x7wy7zqyh590pihg47ndd-fetch-from-pypi.sh"],
                        "outputs": {"out": {"method": "flat", "hash": "sha256-abc"}},
                        "inputs": {
                            "srcs": ["/nix/store/cpvmgsf60c4x7wy7zqyh590pihg47ndd-fetch-from-pypi.sh"],
                            "drvs": {"dep.drv": {"outputs": ["out"]}},
                        },
                        "env": {
                            "predictedURL": "https://files.pythonhosted.org/packages/foo.whl",
                            "big": "x" * 1000,
                        },
                    }
                }
            }))
            (compare_dir / "shell.nix.json").write_text(json.dumps({
                "derivations": {
                    fixed_drv: {
                        "builder": "/nix/store/bash/bin/bash",
                        "args": ["-c", "echo hi"],
                        "outputs": {"out": {"method": "flat", "hash": "sha256-def"}},
                        "inputSrcs": ["/nix/store/src-helper.sh"],
                        "inputDrvs": {"other.drv": ["out"]},
                        "env": {"outputHashMode": "flat"},
                    }
                }
            }))
            ctx = types.SimpleNamespace(results=results)
            sel = scoreboard.Selection("66", "shell", "", "-", True)
            value = {
                "status": "error",
                "error": f"unsupported derivation: /nix/store/{pypi_drv} is not in the binary cache",
                "runs": [{"error": f"failed planning /nix/store/{fixed_drv}"}],
            }
            got = scoreboard.failing_drv_context(ctx, sel, value)
            self.assertEqual(set(got.keys()), {pypi_drv, fixed_drv})
            self.assertEqual(
                got[pypi_drv]["inputs"]["srcs"],
                ["/nix/store/cpvmgsf60c4x7wy7zqyh590pihg47ndd-fetch-from-pypi.sh"],
            )
            self.assertEqual(got[pypi_drv]["inputs"]["drvs"], ["dep.drv"])
            self.assertTrue(got[pypi_drv]["env"]["big"].endswith("...[truncated]"))
            self.assertEqual(got[fixed_drv]["inputs"]["srcs"], ["/nix/store/src-helper.sh"])
            self.assertEqual(got[fixed_drv]["inputs"]["drvs"], ["other.drv"])

    def test_native_selection_attaches_drv_context_on_failure(self):
        import json

        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            git_dir = tmp_path / "git"
            git_dir.mkdir()
            (git_dir / "42.meta").write_text("deadbeef 0\n")
            results = tmp_path / "results"
            compare_dir = results / "compare" / "42" / "shell.-"
            compare_dir.mkdir(parents=True)
            drv_name = "b5fp44kdp69c5dwk2nnh41zp0l77r1cg-cli-128-fixed-empty.drv"
            (compare_dir / "shell.native.json").write_text(json.dumps({
                "derivations": {
                    drv_name: {
                        "builder": "/bin/sh",
                        "args": ["-c", "true"],
                        "outputs": {"out": {"method": "flat"}},
                        "inputs": {"srcs": [], "drvs": {}},
                        "env": {"name": "cli-128-fixed-empty"},
                    }
                }
            }))
            ctx = types.SimpleNamespace(
                data=tmp_path,
                results=results,
                binary=tmp_path / "real-flakes",
                system="x86_64-linux",
            )
            sel = scoreboard.Selection("42", "shell", "", "-", True)
            row = {"native": {"drv_path": "/nix/store/root.drv"}}
            err_msg = f"unsupported derivation: /nix/store/{drv_name} is not in the binary cache"

            def fake_run_limited(cmd, timeout, grace, stdout, stderr, stdin, env):
                stdout.write(json.dumps({
                    "status": "error",
                    "stage": "plan",
                    "error": err_msg,
                }).encode() + b"\n")
                return 0

            with (
                mock.patch.object(scoreboard.h, "run_limited", side_effect=fake_run_limited),
                mock.patch.object(scoreboard.h, "time_command", return_value=[]),
                mock.patch.object(scoreboard.h, "read_time", return_value=(0.1, 10)),
                mock.patch.object(scoreboard.h, "disk_mib", return_value={}),
                mock.patch.object(scoreboard, "audit", return_value={}),
            ):
                res = scoreboard.native_selection(ctx, sel, row, tmp_path / "work")

            self.assertEqual(res["online"]["error"], err_msg)
            self.assertIn(drv_name, res["online"]["drv_context"])
            self.assertEqual(res["online"]["drv_context"][drv_name]["builder"], "/bin/sh")

    def test_error_drv_paths_scans_nested_warm_and_smoke_errors(self):
        d1 = "/nix/store/11111111111111111111111111111111-warm.drv"
        d2 = "/nix/store/22222222222222222222222222222222-smoke.drv"
        d3 = "/nix/store/33333333333333333333333333333333-warm-smoke.drv"
        d4 = "/nix/store/44444444444444444444444444444444-run-smoke.drv"
        value = {
            "status": "error",
            "warm": {"error": f"warm failed on {d1}", "smoke": {"error": f"warm smoke failed on {d3}"}},
            "smoke": {"error": f"smoke failed on {d2}"},
            "runs": [{"smoke": {"error": f"run smoke failed on {d4}"}}],
        }
        self.assertEqual(scoreboard._error_drv_paths(value), [d1, d3, d2, d4])

    def test_summarize_drv_prioritizes_fetcher_env_keys_before_cap(self):
        env = {f"aaa_{i:02d}": f"v{i}" for i in range(scoreboard.DRV_CONTEXT_ENV_KEYS + 10)}
        env.update({
            "outputHash": "sha256-deadbeef",
            "outputHashMode": "flat",
            "predictedURL": "https://example.invalid/a.tar.gz",
            "url": "https://example.invalid/b.tar.gz",
            "urls": "https://example.invalid/c.tar.gz",
            "pname": "example",
            "version": "1.2.3",
            "src": "/nix/store/src",
            "builder": "/bin/sh",
        })
        summary = scoreboard._summarize_drv({"env": env})
        self.assertEqual(len(summary["env"]), scoreboard.DRV_CONTEXT_ENV_KEYS)
        for key in (
            "outputHash",
            "outputHashMode",
            "predictedURL",
            "url",
            "urls",
            "pname",
            "version",
            "src",
            "builder",
        ):
            self.assertIn(key, summary["env"])

    def test_native_selection_attaches_drv_context_on_selection_mismatch(self):
        import json

        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            git_dir = tmp_path / "git"
            git_dir.mkdir()
            (git_dir / "42.meta").write_text("deadbeef 0\n")
            results = tmp_path / "results"
            compare_dir = results / "compare" / "42" / "package.default"
            compare_dir.mkdir(parents=True)
            realized_name = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-realized.drv"
            matched_name = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-matched.drv"
            (compare_dir / "package.native.json").write_text(json.dumps({
                "derivations": {
                    realized_name: {
                        "builder": "/bin/sh",
                        "args": [],
                        "outputs": {},
                        "inputs": {"srcs": [], "drvs": {}},
                        "env": {"name": "realized"},
                    },
                    matched_name: {
                        "builder": "/bin/sh",
                        "args": [],
                        "outputs": {},
                        "inputs": {"srcs": [], "drvs": {}},
                        "env": {"name": "matched"},
                    },
                }
            }))
            ctx = types.SimpleNamespace(
                data=tmp_path,
                results=results,
                binary=tmp_path / "real-flakes",
                system="x86_64-linux",
            )
            sel = scoreboard.Selection("42", "package", "default", "-", True)
            row = {"native": {"drv_path": f"/nix/store/{matched_name}"}}

            def fake_run_limited(cmd, timeout, grace, stdout, stderr, stdin, env):
                stdout.write(json.dumps({
                    "status": "ok",
                    "drv_path": f"/nix/store/{realized_name}",
                }).encode() + b"\n")
                return 0

            with (
                mock.patch.object(scoreboard.h, "run_limited", side_effect=fake_run_limited),
                mock.patch.object(scoreboard.h, "time_command", return_value=[]),
                mock.patch.object(scoreboard.h, "read_time", return_value=(0.1, 10)),
                mock.patch.object(scoreboard.h, "disk_mib", return_value={}),
                mock.patch.object(scoreboard, "audit", return_value={}),
            ):
                res = scoreboard.native_selection(ctx, sel, row, tmp_path / "work")

            self.assertEqual(res["online"]["status"], "error")
            self.assertEqual(res["online"]["stage"], "selection")
            self.assertIn(realized_name, res["online"]["drv_context"])
            self.assertIn(matched_name, res["online"]["drv_context"])


if __name__ == "__main__":
    unittest.main()
