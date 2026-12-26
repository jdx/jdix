"""Exercise the collector without contacting an upstream service."""

import json
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import Mock, call, patch

from catalog.discovery.collect import BASE, CACHE, GITHUB, HYDRA, RELEASE_HOST, Recorder, Transport, private_capture, replace_bytes, update_observation
from catalog.discovery.capture import Capture, Missing, digest


JOB = f"https://{HYDRA}/eval/8/job/demo.x86_64-linux"
BUILD = f"https://{HYDRA}/build/91"


class Collector(unittest.TestCase):
    def setUp(self):
        directory = TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name).resolve()

    @patch("catalog.discovery.collect.time.sleep")
    @patch("catalog.discovery.collect.http.client.HTTPSConnection")
    def test_only_exact_metadata_paths_and_redirects(self, connect, _sleep):
        connection = connect.return_value
        response = connection.getresponse.return_value.__enter__.return_value
        response.status = 302
        response.getheader.side_effect = [BUILD, "https://hydra.nixos.org.example/build/91"]
        transport = Transport({HYDRA: 3, CACHE: 1})
        self.assertEqual(transport.get(JOB, 128), BUILD.encode())
        with self.assertRaisesRegex(ValueError, "unexpected Hydra redirect"):
            transport.get(JOB, 128)
        with self.assertRaisesRegex(Missing, "request_budget_hydra"):
            transport.get(BUILD, 128)
        with self.assertRaisesRegex(ValueError, "unsupported metadata URL"):
            transport.get(f"https://{CACHE}/nar/archive.nar.zst", 128)
        with self.assertRaisesRegex(ValueError, "unsupported metadata URL"):
            transport.get(BUILD + "?query=1", 128)
        self.assertEqual(connection.request.call_count, 2)
        for call in connection.request.call_args_list:
            self.assertEqual(call.args, ("GET", "/eval/8/job/demo.x86_64-linux"))
            self.assertNotIn("Authorization", call.kwargs["headers"])
        response.read.assert_not_called()

    @patch("catalog.discovery.collect.time.sleep")
    @patch("catalog.discovery.collect.http.client.HTTPSConnection")
    def test_update_transport_only_allows_public_release_endpoints(self, connect, _sleep):
        old, new = "a" * 40, "b" * 40
        path = f"/repos/NixOS/nixpkgs/compare/{old}...{new}"
        origin = f"https://{GITHUB}"
        response = connect.return_value.getresponse.return_value.__enter__.return_value
        response.status = 200
        response.length = 2
        response.read.return_value = b"{}"
        transport = Transport({GITHUB: 4})
        for invalid in (
            path, path + "?page=1&per_page=1", path + "?page=2&per_page=1&extra=1",
            "/repos/sample/project/issues", "/repos/sample/project/releases/tags/latest%2Fnew",
            "/repos/sample/project/releases/tags/latest%252Fnew",
            "/repos/sample/project/releases/tags/v1%0A",
            "/repos/sample/project/releases/tags/%2E%2E",
            "/repos/sample/project/releases/tags/1" + "%2B" * 171,
        ):
            with self.assertRaisesRegex(ValueError, "unsupported metadata URL"):
                transport.get(origin + invalid, 128)
        valid = [
            path + "?page=2&per_page=1",
            "/repos/sample/project/releases/tags/v1~rc%2B2",
            "/repos/sample/project/releases/tags/v1-%C3%A9",
            "/repos/sample/project/releases/tags/1" + "%2B" * 84,
        ]
        for endpoint in valid:
            self.assertEqual(transport.get(origin + endpoint, 128), b"{}")
        calls = connect.return_value.request.call_args_list
        self.assertEqual([call.args for call in calls], [("GET", endpoint) for endpoint in valid])
        self.assertTrue(all("Authorization" not in call.kwargs["headers"] for call in calls))

    @patch("catalog.discovery.collect.time.sleep")
    @patch("catalog.discovery.collect.http.client.HTTPSConnection")
    def test_only_github_gets_a_token(self, connect, _sleep):
        response = connect.return_value.getresponse.return_value.__enter__.return_value
        response.status, response.length = 200, 2
        response.read.return_value = b"{}"
        commit = f"https://{GITHUB}/repos/NixOS/nixpkgs/git/commits/{'a' * 40}"
        urls = [commit, BUILD, f"https://{CACHE}/{'0' * 32}.narinfo", f"{BASE}nixpkgs-27.05pre1.aaaaaaaaaaaa/git-revision"]
        for token, expected in ((None, [None] * 4), ("test-token", ["Bearer test-token", None, None, None])):
            connect.return_value.request.reset_mock()
            transport = Transport({GITHUB: 1, HYDRA: 1, CACHE: 1, RELEASE_HOST: 1}, token)
            for url in urls:
                transport.get(url, 128)
            calls = connect.return_value.request.call_args_list
            self.assertEqual([call.kwargs["headers"].get("Authorization") for call in calls], expected)

    def test_tag_observation_names_do_not_collide_on_case_insensitive_filesystems(self):
        path = "/repos/sample/project/releases/tags/"
        names = [update_observation(path + tag, "") for tag in ("V1", "v1")]
        self.assertEqual(names, [f"releases/sample/project/tags/{digest(tag)}.json" for tag in (b"V1", b"v1")])
        self.assertNotEqual(names[0].casefold(), names[1].casefold())

    @patch("catalog.discovery.collect.time.sleep")
    @patch("catalog.discovery.collect.http.client.HTTPSConnection")
    def test_budget_rate_limit_and_byte_cap(self, connect, _sleep):
        response = connect.return_value.getresponse.return_value.__enter__.return_value
        response.status = 429
        transport = Transport({HYDRA: 20, CACHE: 3})
        with self.assertRaisesRegex(Missing, "http_429"):
            transport.get(JOB, 5)
        with self.assertRaisesRegex(Missing, "request_budget_hydra.nixos.org"):
            transport.get(BUILD, 5)
        narinfo = f"https://{CACHE}/{'0' * 32}.narinfo"
        response.status = 200
        response.length = None
        response.read.return_value = b"123456"
        with self.assertRaisesRegex(ValueError, "oversized metadata"):
            transport.get(narinfo, 5)
        response.read.assert_called_once_with(6)
        with self.assertRaisesRegex(Missing, "request_budget_cache.nixos.org"):
            transport.get(narinfo, 5)
        self.assertEqual(connect.call_count, 2)

    @patch("catalog.discovery.collect.time.sleep")
    @patch("catalog.discovery.collect.http.client.HTTPSConnection")
    def test_rejects_declared_oversize_before_reading(self, connect, _sleep):
        response = connect.return_value.getresponse.return_value.__enter__.return_value
        response.status = 200
        response.length = 6
        with self.assertRaisesRegex(ValueError, "oversized metadata"):
            Transport({HYDRA: 1}).get(BUILD, 5)
        response.read.assert_not_called()

    @patch("catalog.discovery.collect.time.sleep")
    @patch("catalog.discovery.collect.http.client.HTTPSConnection")
    def test_truncated_body_stops_requests_to_origin(self, connect, _sleep):
        response = connect.return_value.getresponse.return_value.__enter__.return_value
        response.status = 200
        response.length = 6
        response.read.return_value = b"short"
        transport = Transport({HYDRA: 2})
        with self.assertRaisesRegex(ValueError, "incomplete metadata"):
            transport.get(BUILD, 16)
        with self.assertRaisesRegex(Missing, "request_budget_hydra"):
            transport.get(BUILD, 16)
        self.assertEqual(connect.call_count, 1)

    def test_resume_observations_and_recheck_404(self):
        transport = Mock()
        transport.get.side_effect = [b"fixture", Missing("http_404"), b"tampered", b"job recovered"]
        recorder = Recorder(self.root, transport)
        (self.root / "build.json").write_bytes(b"fixture")
        self.assertEqual(recorder.get("build.json", BUILD, 128), b"fixture")
        with self.assertRaisesRegex(Missing, "http_404"):
            recorder.get("job", JOB, 128)
        with self.assertRaisesRegex(ValueError, "bad release digest"):
            recorder.get("revision", BUILD, 128, digest(b"expected"))
        self.assertFalse((self.root / "revision").exists())

        resume = Recorder(self.root, transport)
        self.assertEqual(resume.get("build.json", BUILD, 128), b"fixture")
        self.assertEqual(resume.get("job", JOB, 128), b"job recovered")
        self.assertEqual(transport.get.call_count, 4)
        ledger = [json.loads(line) for line in (self.root / "sources.jsonl").read_bytes().splitlines()]
        self.assertEqual([entry["file"] for entry in ledger], ["build.json", "job"])
        with self.assertRaisesRegex(RuntimeError, "origin mismatch"):
            Capture(self.root).get("build.json", JOB, 128)

    def test_saved_negative_is_replaced_only_after_successful_validation(self):
        transport = Mock()
        transport.get.side_effect = [b"trusted", Missing("http_404"), b"\xff", b"recovered"]
        Recorder(self.root, transport).get("trusted", BUILD, 128)
        ledger = self.root / "sources.jsonl"
        unchanged = ledger.read_bytes()
        previous = unchanged + (json.dumps(dict(file="job", url=JOB, status=404)) + "\n").encode()
        ledger.write_bytes(previous)
        with self.assertRaisesRegex(Missing, "http_404"):
            Capture(self.root).get("job", JOB, 128)

        recorder = Recorder(self.root, transport)
        with self.assertRaisesRegex(RuntimeError, "origin mismatch"):
            recorder.get("job", BUILD, 128)
        with self.assertRaisesRegex(Missing, "http_404"):
            recorder.get("job", JOB, 128)
        self.assertEqual(ledger.read_bytes(), previous)
        with self.assertRaises(UnicodeDecodeError):
            recorder.get("job", JOB, 128, parse=lambda raw: raw.decode("ascii"))
        self.assertEqual(ledger.read_bytes(), previous)
        self.assertEqual(recorder.get("job", JOB, 128, parse=lambda raw: raw.decode("ascii")), "recovered")
        self.assertTrue(ledger.read_bytes().startswith(unchanged))
        self.assertEqual(Capture(self.root).get("job", JOB, 128), b"recovered")
        self.assertEqual(Recorder(self.root, transport).get("trusted", BUILD, 128), b"trusted")
        self.assertEqual(transport.get.call_count, 4)

    def test_interrupted_before_ledger_rename_preserves_earlier_observations(self):
        transport = Mock()
        transport.get.side_effect = [b"trusted", b"orphan", b"also orphaned", b"recovered"]
        recorder = Recorder(self.root, transport)
        recorder.get("trusted", JOB, 128)
        before = (self.root / "sources.jsonl").read_bytes()

        def interrupt(path, data):
            if path.name == "sources.jsonl":
                (self.root / "partial-ledger").write_bytes(data[:-4])
                raise OSError("interrupted before ledger rename")
            replace_bytes(path, data)

        with patch("catalog.discovery.collect.replace_bytes", side_effect=interrupt):
            with self.assertRaisesRegex(OSError, "interrupted before ledger rename"):
                with recorder.transaction():
                    recorder.get("build.json", BUILD, 128)
                    recorder.get("job", JOB, 128)
        self.assertEqual((self.root / "sources.jsonl").read_bytes(), before)
        self.assertEqual((self.root / "build.json").read_bytes(), b"orphan")
        self.assertEqual((self.root / "job").read_bytes(), b"also orphaned")
        resume = Recorder(self.root, transport)
        self.assertEqual(set(resume.capture.records), {"trusted"})
        self.assertEqual(resume.get("trusted", JOB, 128), b"trusted")
        self.assertEqual(resume.get("build.json", BUILD, 128), b"recovered")
        self.assertEqual(transport.get.call_count, 4)

    def test_private_directory_lock_and_symlinks(self):
        with private_capture(self.root):
            with self.assertRaises(BlockingIOError), private_capture(self.root):
                self.fail("capture locked twice")
        target = self.root / "linked"
        target.symlink_to(self.root, target_is_directory=True)
        with self.assertRaisesRegex(ValueError, "private capture directory"), private_capture(target):
            self.fail("symlink accepted as capture root")
        with self.assertRaisesRegex(ValueError, "invalid capture directory"):
            Recorder(self.root, Mock()).record_all([("linked/observation", BUILD, b"fixture")])

    def test_payload_directories_are_synced_before_publishing_ledger(self):
        transport = Mock()
        transport.get.return_value = b"verified"
        capture = self.root / "capture"
        with patch("catalog.discovery.collect.replace_bytes", wraps=replace_bytes) as replace, patch(
            "catalog.discovery.collect.sync_directory"
        ) as sync:
            events = Mock()
            events.attach_mock(replace, "replace")
            events.attach_mock(sync, "sync")
            Recorder(capture, transport).get("new/nested/job", JOB, 128)
        self.assertEqual(events.mock_calls, [
            call.replace(capture / "new/nested/job", b"verified"),
            call.sync(capture / "new/nested"),
            call.sync(capture / "new"),
            call.sync(capture),
            call.sync(self.root),
            call.replace(capture / "sources.jsonl", (capture / "sources.jsonl").read_bytes()),
            call.sync(capture),
        ])

    def test_private_capture_syncs_its_parent_when_reached_through_a_symlink(self):
        parent = self.root / "storage"
        parent.mkdir()
        link = self.root / "linked"
        link.symlink_to(parent, target_is_directory=True)
        with patch("catalog.discovery.collect.sync_directory") as sync:
            with private_capture(link / "capture"):
                sync.assert_called_once_with(parent.resolve())
