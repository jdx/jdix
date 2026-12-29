"""Synthetic native plans and offline checker responses."""

import json
from pathlib import Path
import subprocess
import sys
import time
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

from catalog.discovery import native_pages, native_plan, native_worker as worker
from tools import native_batches as native


class NativeWorker(unittest.TestCase):
    def setUp(self):
        temp = TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        self.path = "/nix/store/" + "1" * 32 + "-fixture"
        self.url = "nar/" + "0" * 52 + ".nar.zst"
        self.raw = (f"StorePath: {self.path}\nURL: {self.url}\nFileSize: 4\n"
                    f"FileHash: {worker.nix_hash(b'data')}\n")
        self.obj = dict(file_bytes=4, nar_bytes=8, sha256=native.sha(self.raw.encode()))
        self.system = "aarch64-darwin"
        records = [self.row("a"), self.row("b")]
        self.work = dict(system=self.system, approved=False, records=records,
                         metadata={self.path: self.raw}, costs=worker.costs(records))

    def row(self, attr):
        pin = dict(attr=attr, tool=attr, version="1", store_path=self.path)
        return dict(resolution=pin, program=attr, closure={self.path: self.obj})

    def test_shared_archive_and_per_install_cost(self):
        self.assertEqual(self.work["costs"], dict(jobs=2, objects=1, archive_bytes=4, nar_bytes=8, install_bytes=16))
        with patch.object(worker, "fetch", return_value=b"data") as fetch:
            worker.stage(self.work, self.root)
            fetch.assert_called_once_with(self.url, 4, 30)
        self.assertEqual((self.root / self.url).read_bytes(), b"data")

    def test_retry_stalled_archive_only_within_budget_and_verify_again(self):
        timeout = subprocess.TimeoutExpired([], 30)
        for i, (budget, second, ok) in enumerate([
            ({}, b"data", True), ({}, b"evil", False), ({}, timeout, False),
            ({"archive_bytes": 7}, None, False), ({"objects": 1}, None, False),
        ]):
            cache = self.root / str(i)
            cache.mkdir()
            with patch.dict(worker.BUDGET, budget), patch.object(
                worker, "fetch", side_effect=[timeout, second]
            ) as fetch:
                failures = worker.stage(self.work, cache)
            self.assertEqual(fetch.call_count, 1 if budget else 2)
            self.assertEqual(not failures, ok)
            self.assertEqual((cache / self.url).exists(), ok)

    @patch.object(worker.platform, "system", return_value="Darwin")
    @patch.object(worker.platform, "machine", return_value="arm64")
    def test_retry_timeout_after_the_page_with_a_fresh_exact_check(self, machine, system):
        checker = self.root / "checker"
        checker.write_bytes(b"trusted")
        for i, (budget, repeat) in enumerate([({}, False), ({}, True), ({"jobs": 2}, False),
                                               ({"install_bytes": 23}, False)]):
            calls = []

            def check(host, binary, cache, pins, timeout=None):
                if not pins:
                    return subprocess.CompletedProcess([], 0, b"read-only store publication succeeded\n", b"")
                tool = pins[0]["tool"]
                calls.append(tool)
                if tool == "b":
                    return subprocess.CompletedProcess([], 1, b"", b"unsupported")
                if repeat or calls.count(tool) == 1:
                    raise subprocess.TimeoutExpired([], 60)
                message = f"Checking {host} a@1 ({self.path})\n1 verified objects,"
                return subprocess.CompletedProcess([], 0, message.encode(), b"")

            output = self.root / str(i)
            with (patch.dict(worker.BUDGET, budget), patch.object(worker, "stage", return_value={}),
                  patch.object(worker, "check", side_effect=check)):
                worker.verify(self.work, checker, output, "fixture", started=time.time())
            self.assertCountEqual(calls[:2], ["a", "b"])
            self.assertEqual(calls[2:], [] if budget else ["a"])
            receipts = json.loads((output / "receipts.json").read_bytes())
            self.assertEqual(len(receipts), 2)
            self.assertEqual(receipts[0].get("retried_timeout", False), not budget)
            self.assertEqual(receipts[0]["passed"], not (budget or repeat))
            self.assertFalse(receipts[1]["passed"])

    def test_only_transient_fetch_errors_retry(self):
        for i, (message, retried) in enumerate([
            ("OSError: [Errno 104] Connection reset by peer", True),
            ("RemoteDisconnected: Remote end closed connection without response", True),
            ("SSLEOFError: [SSL: UNEXPECTED_EOF_WHILE_READING] EOF occurred in violation of protocol", True),
            ("SSLCertVerificationError: certificate verify failed", False),
            (f"ValueError: unexpected cache response for {self.url}: 503", True),
            (f"ValueError: unexpected cache response for {self.url}: 429", True),
            (f"ValueError: unexpected cache response for {self.url}: 404", False),
            ("ValueError: unexpected cache path or size", False),
        ]):
            failed = subprocess.CompletedProcess([], 1, b"", message.encode())
            ok = subprocess.CompletedProcess([], 0, b"data", b"")
            cache = self.root / str(i)
            cache.mkdir()
            with patch.object(worker.subprocess, "run", side_effect=[failed, ok]) as run:
                failures = worker.stage(self.work, cache)
            self.assertEqual(run.call_count, 2 if retried else 1, message)
            self.assertEqual(not failures, retried, message)

    def test_retried_archive_still_needs_the_pinned_digest(self):
        transient = worker.TransientFetchError("OSError: reset")
        with patch.object(worker, "fetch", side_effect=[transient, b"evil"]) as fetch:
            failures = worker.stage(self.work, self.root)
        self.assertEqual(fetch.call_count, 2)
        self.assertIn("digest", failures[self.path])
        self.assertFalse((self.root / self.url).exists())

    def test_timeout_grows_with_installed_bytes(self):
        job = self.row("a")
        self.assertEqual(worker.timeout_for(job), worker.TIMEOUT)
        job["closure"] = {self.path: dict(self.obj, nar_bytes=200 << 20)}
        self.assertEqual(worker.timeout_for(job), worker.TIMEOUT + 200)
        job["closure"] = {self.path: dict(self.obj, nar_bytes=4 << 30)}
        self.assertEqual(worker.timeout_for(job), worker.MAX_TIMEOUT)

    @patch.object(worker.platform, "system", return_value="Darwin")
    @patch.object(worker.platform, "machine", return_value="arm64")
    def test_near_the_cutoff_large_checks_wait_and_timeouts_still_retry(self, machine, system):
        # 150 seconds before the cutoff a 260-second check would overrun
        # the job, so it never starts, yet a later timeout is retried.
        big = dict(self.obj, nar_bytes=200 << 20)
        self.work["records"][0]["closure"] = {self.path: big}
        self.work["costs"] = worker.costs(self.work["records"])
        checker = self.root / "checker"
        checker.write_bytes(b"trusted")
        calls = []

        def check(host, binary, cache, pins, timeout=None):
            if not pins:
                return subprocess.CompletedProcess([], 0, b"read-only store publication succeeded\n", b"")
            calls.append((pins[0]["tool"], timeout))
            if len(calls) == 1:
                raise subprocess.TimeoutExpired([], timeout)
            message = f"Checking {host} b@1 ({self.path})\n1 verified objects,"
            return subprocess.CompletedProcess([], 0, message.encode(), b"")

        output = self.root / "out"
        with patch.object(worker, "stage", return_value={}), patch.object(worker, "check", side_effect=check):
            worker.verify(self.work, checker, output, "fixture", started=time.time() - worker.INSTALL_CUTOFF + 150)
        self.assertEqual(calls, [("b", worker.TIMEOUT)] * 2)
        receipts = json.loads((output / "receipts.json").read_bytes())
        self.assertEqual([r["status"] for r in receipts], ["worker_deadline", 0])
        self.assertTrue(receipts[1]["retried_timeout"] and receipts[1]["passed"])

    def test_failure_reasons_label_but_never_pass(self):
        cases = [
            ("timeout", "", "timeout"),
            (1, "Error: \"expected relocated native executable at /w/bin/x, found a script\"", "script_entry_point"),
            (1, "Error: \"expected relocated native executable at /w/bin/x\"", "executable_not_relocated"),
            (1, "x.pyc: store reference in an unsupported binary format", "unsupported_file_format"),
            (1, "libnixf.so: unmapped store reference /nix/store/x-source", "reference_outside_closure"),
            (1, "symlink may escape store object", "unsupported_symlink"),
            (1, 'Os { code: 2, kind: NotFound, message: "No such file or directory" }', "missing_executable"),
            (1, "something new", "other"),
        ]
        for status, diagnostic, label in cases:
            self.assertEqual(worker.reason(dict(status=status, diagnostic=diagnostic, passed=False)), label)

    def test_exhausted_staging_budget_stops_requests(self):
        with patch.object(worker, "fetch") as fetch:
            failures = worker.stage(self.work, self.root, cutoff=0)
        fetch.assert_not_called()
        self.assertIn("budget exhausted", failures[self.path])

    def test_fetch_deadline_interrupts_a_stalled_transfer(self):
        stalled = self.root / "stalled.py"
        stalled.write_text("import time; time.sleep(2)")
        with patch.object(worker, "FETCHER", stalled), self.assertRaises(subprocess.TimeoutExpired):
            worker.fetch(self.url, 4, 0.05)
        with self.assertRaisesRegex(ValueError, "unexpected cache path"):
            worker.fetch("../outside", 4, 5)

    @patch.object(worker.platform, "system", return_value="Darwin")
    @patch.object(worker.platform, "machine", return_value="arm64")
    def test_read_only_publication_failure_stops_before_fetch(self, machine, system):
        checker = self.root / "checker"
        checker.write_bytes(b"trusted")
        output = self.root / "out"
        for status in (1, 0):
            probe = subprocess.CompletedProcess([], status, b"", b"Permission denied")
            with (
                patch.object(worker, "stage") as stage,
                patch.object(worker, "check", return_value=probe),
                self.assertRaisesRegex(RuntimeError, "read-only store directory: Permission denied"),
            ):
                worker.verify(self.work, checker, output, "fixture", started=time.time())
            stage.assert_not_called()
            self.assertFalse(output.exists())

    @patch.object(worker.platform, "system", return_value="Darwin")
    @patch.object(worker.platform, "machine", return_value="arm64")
    def test_install_cutoff_preserves_evidence_without_starting_jobs(self, machine, system):
        checker = self.root / "checker"
        checker.write_bytes(b"trusted")
        output = self.root / "out"
        probe = subprocess.CompletedProcess([], 0, b"read-only store publication succeeded\n", b"")
        with patch.object(worker, "check", return_value=probe) as check:
            worker.verify(self.work, checker, output, "fixture", started=time.time() - worker.INSTALL_CUTOFF)
        self.assertEqual(check.call_count, 1)
        receipts = json.loads((output / "receipts.json").read_bytes())
        self.assertEqual([r["status"] for r in receipts], ["worker_deadline"] * 2)
        self.assertFalse(native.passes(receipts, 0))

    @patch.object(worker.platform, "system", return_value="Darwin")
    @patch.object(worker.platform, "machine", return_value="arm64")
    def test_failed_page_provides_diagnostics_but_no_exportable_receipts(self, machine, system):
        checker = self.root / "checker"
        checker.write_bytes(b"trusted")
        output = self.root / "out"
        probe = subprocess.CompletedProcess([], 0, b"read-only store publication succeeded\n", b"")
        failed = subprocess.CompletedProcess([], 1, b"", b"Permission denied")
        with patch.object(worker, "fetch", return_value=b"data"), patch.object(
            worker, "check", side_effect=[probe, failed, failed]
        ):
            worker.verify(self.work, checker, output, "fixture", started=time.time())
        summary = json.loads((output / "summary.json").read_bytes())
        self.assertEqual((summary["checked"], summary["blocked"], summary["native_passes"]), (2, 0, 0))
        plan = json.loads((output / "plan.json").read_bytes())
        receipts = json.loads((output / "receipts.json").read_bytes())
        self.assertEqual([r["diagnostic"] for r in receipts], ["Permission denied"] * 2)
        with self.assertRaisesRegex(ValueError, "missing current native pass"):
            native.export_reviewed(self.work["records"], plan["policy_sha256"], plan["installer_sha256"], receipts, None)

    def test_reject_archive_substitution(self):
        with patch.object(worker, "fetch", return_value=b"evil"):
            self.assertIn("digest", worker.stage(self.work, self.root)[self.path])
        self.assertFalse((self.root / self.url).exists())

    @patch.object(worker.platform, "system", return_value="Darwin")
    @patch.object(worker.platform, "machine", return_value="arm64")
    def test_unavailable_shared_dependency_blocks_only_dependent_jobs(self, machine, system):
        checker = self.root / "checker"
        checker.write_bytes(b"trusted")
        output = self.root / "out"
        path = "/nix/store/" + "2" * 32 + "-other"
        url = "nar/" + "1" * 52 + ".nar.zst"
        raw = self.raw.replace(self.path, path).replace(self.url, url)
        self.work["metadata"][path] = raw
        row = self.row("c")
        row["resolution"]["store_path"] = path
        row["closure"] = {path: dict(self.obj, sha256=native.sha(raw.encode()))}
        self.work["records"].append(row)
        self.work["costs"] = worker.costs(self.work["records"])
        probe = subprocess.CompletedProcess([], 0, b"read-only store publication succeeded\n", b"")
        message = f"Checking {self.system} c@1 ({path})\n1 verified objects,"
        success = subprocess.CompletedProcess([], 0, message.encode(), b"")
        with (
            patch.object(worker, "fetch", side_effect=[TimeoutError(), b"data"]) as fetch,
            patch.object(worker, "check", side_effect=[probe, success]) as check,
        ):
            worker.verify(self.work, checker, output, "fixture", started=time.time())
        self.assertEqual(fetch.call_count, 2)
        self.assertEqual(check.call_count, 2)
        self.assertEqual(check.call_args.args[-1], [row["resolution"]])
        receipts = json.loads((output / "receipts.json").read_bytes())
        self.assertEqual([r["status"] for r in receipts], ["archive_unavailable", "archive_unavailable", 0])
        self.assertEqual(native.passes(receipts, 0), {receipts[-1]["test_sha256"]})
        summary = json.loads((output / "summary.json").read_bytes())
        self.assertEqual((summary["checked"], summary["blocked"], summary["native_passes"]), (1, 2, 1))

    def test_reject_paths_and_changed_metadata_before_download(self):
        for i, key in enumerate(["https://example.org", "../outside", "nar/../../x", self.url]):
            raw = self.raw.replace(self.url, key)
            self.obj["sha256"] = native.sha(raw.encode()) if key != self.url else "0" * 64
            self.work["metadata"][self.path] = raw
            cache = self.root / str(i)
            cache.mkdir()
            with patch.object(worker, "fetch") as fetch, self.assertRaises(ValueError):
                worker.stage(self.work, cache)
            fetch.assert_not_called()

    def test_stable_pages_hold_oversized_jobs(self):
        huge = self.row("c")
        huge["closure"] = {self.path: dict(self.obj, file_bytes=worker.BUDGET["archive_bytes"] + 1)}
        a, b = self.work["records"]
        with patch.dict(worker.BUDGET, install_bytes=8):
            self.assertEqual(native_pages.select([b, huge, a]), ([[a], [b]], dict(pages=2, oversized=["c"])))
            with self.assertRaisesRegex(ValueError, "budget"):
                worker.stage(self.work, self.root)

    def test_only_unoffered_pages_are_queued(self):
        rows = [self.row(chr(97 + n)) for n in range(7)]
        rows[-1]["closure"] = {self.path: dict(self.obj, file_bytes=worker.BUDGET["archive_bytes"] + 1)}
        with patch.dict(worker.BUDGET, jobs=1):
            groups, limits = native_pages.select(rows)
        self.assertEqual(limits, dict(pages=6, oversized=["g"]))
        pages = [(self.system, len(rows), groups, limits),
                 ("x86_64-linux", 2, [[self.row("a"), self.row("f")]], dict(pages=1, oversized=[]))]
        offered, deferred = native_pages.coverage(pages)
        self.assertEqual(offered, {f"{attr}.{self.system}" for attr in "ab"} | {"a.x86_64-linux"})
        self.assertEqual(deferred, {f"{attr}.{self.system}" for attr in "cdef"} | {"f.x86_64-linux"})

    def test_sandbox_uses_clean_environment_and_cleans_read_only_store(self):
        outside = self.root / "outside"
        outside.mkdir(mode=0o700)
        outside.chmod(0o500)

        def timeout(command, **options):
            self.assertEqual(command[0], "/usr/bin/sandbox-exec")
            self.assertEqual(command[-1], "--probe-store")
            self.assertEqual(options["env"], {"TMPDIR": str(options["cwd"])})
            self.assertEqual(options["input"], b"[]")
            store = options["cwd"] / "store"
            store.mkdir()
            (store / "link").symlink_to(outside)
            store.chmod(0o500)
            raise subprocess.TimeoutExpired(command, 1)

        with patch.object(worker.subprocess, "run", side_effect=timeout), self.assertRaises(subprocess.TimeoutExpired):
            worker.check(self.system, self.root / "checker", self.root / "cache", [])
        self.assertEqual(list(self.root.iterdir()), [outside])
        self.assertEqual(outside.stat().st_mode & 0o777, 0o500)
        command = worker.sandbox("x86_64-linux", "checker", "cache", "work")
        self.assertIn("--unshare-all", command)
        self.assertIn("--clearenv", command)

    @unittest.skipUnless(sys.platform == "darwin", "needs sandbox-exec")
    def test_macos_sandbox_shows_only_its_own_processes(self):
        root = self.root.resolve()
        source = Path(worker.__file__).parents[2] / "crates/jdix-nix-runtime/tests/fixtures/processes.c"
        work, checker = root / "work", root / "checker"
        work.mkdir()
        subprocess.run(["/usr/bin/cc", source, "-o", checker], check=True)
        with subprocess.Popen([checker, "wait", "jdix-test-word"],
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE) as outside:
            try:
                self.assertEqual(outside.stdout.readline(), b"ready\n")
                (work / "outside").write_text(str(outside.pid))
                command = worker.sandbox("aarch64-darwin", checker, root, work)
                shown = subprocess.run(command, cwd=work, env={}, capture_output=True, timeout=60).stderr
            finally:
                outside.kill()
        self.assertEqual(shown, b"child: arguments\nchild: path\nchild: details\ndone\n")

    @patch.object(worker.platform, "system", return_value="Darwin")
    @patch.object(worker.platform, "machine", return_value="arm64")
    def test_only_exact_success_gets_a_current_pass(self, machine, system):
        checker = self.root / "checker"
        checker.write_bytes(b"trusted")
        output = self.root / "out"

        def response(host, binary, cache, pins, timeout=None):
            if not pins:
                return subprocess.CompletedProcess([], 0, b"read-only store publication succeeded\n", b"")
            if pins[0]["tool"] == "c":
                raise subprocess.TimeoutExpired([], 1)
            message = f"Checking {host} a@1 ({self.path})\n1 verified objects,"
            return subprocess.CompletedProcess([], 0, message.encode(), b"")

        self.work["records"].append(self.row("c"))
        with patch.object(worker, "stage", return_value={}), patch.object(worker, "check", side_effect=response):
            worker.verify(self.work, checker, output, "fixture", started=time.time())
        receipts = json.loads((output / "receipts.json").read_bytes())
        policy = json.loads((output / "policy.json").read_bytes())
        context = native.test_context(native.sha(json.dumps(policy, sort_keys=True).encode()), native.sha(b"trusted"))
        self.assertEqual(native.passes(receipts, 0), {native.test_key(context, self.row("a"))})
        self.assertFalse(native.passes(receipts, max(r["expires_at"] for r in receipts)))
        self.assertEqual(receipts[-1]["status"], "timeout")
        self.assertEqual(json.loads((output / "summary.json").read_bytes())["native_passes"], 1)

    def test_aarch64_linux_sandbox_omits_missing_lib64(self):
        with patch.object(Path, "is_dir", return_value=False):
            command = worker.sandbox("aarch64-linux", Path("/c"), Path("/k"), Path("/w"))
        self.assertEqual(command[0], "/usr/bin/bwrap")
        self.assertNotIn("/usr/lib64", command)
        self.assertIn("/usr/lib", command)

        with patch.object(Path, "is_dir", return_value=True):
            command = worker.sandbox("aarch64-linux", Path("/c"), Path("/k"), Path("/w"))
        self.assertIn("/usr/lib64", command)

    def test_reject_other_sources_before_artifact_lookup(self):
        run = dict(id=42, path=native_plan.scheduled.WORKFLOW, head_branch="main", event="schedule",
                   repository=dict(full_name="jdx/jdix"), head_repository=dict(full_name="jdx/jdix"),
                   conclusion="success", run_attempt=1)
        for change in [dict(head_branch="feature"), dict(run_attempt=2), dict(path="another.yml"),
                       dict(head_repository=dict(full_name="fork/mise-pkg")), dict(event="pull_request"),
                       dict(conclusion="failure"), dict(id=1)]:
            with patch.object(native_plan.scheduled, "api", return_value={**run, **change}) as api:
                with self.assertRaisesRegex(ValueError, "main discovery"):
                    native_plan.fetch(42, self.root)
                api.assert_called_once_with("runs/42")
