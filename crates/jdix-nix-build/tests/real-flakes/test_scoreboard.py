import sys
import tempfile
import types
import unittest
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import scoreboard  # noqa: E402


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


if __name__ == "__main__":
    unittest.main()
