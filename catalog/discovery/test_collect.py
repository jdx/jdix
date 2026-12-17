"""Exercise the collector without contacting an upstream service."""

import json
import os
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import Mock, patch

from catalog.discovery.collect import CACHE, HYDRA, Recorder, Transport, private_capture
from catalog.discovery.capture import Capture, Missing, digest


JOB = f"https://{HYDRA}/eval/8/job/demo.x86_64-linux"
BUILD = f"https://{HYDRA}/build/91"


class Collector(unittest.TestCase):
    def setUp(self):
        directory = TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)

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
    def test_budget_rate_limit_and_byte_cap(self, connect, _sleep):
        response = connect.return_value.getresponse.return_value.__enter__.return_value
        response.status = 429
        transport = Transport({HYDRA: 20, CACHE: 1})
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

    def test_resume_observations_and_persist_404(self):
        transport = Mock()
        transport.get.side_effect = [b"fixture", Missing("http_404"), b"tampered"]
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
        with self.assertRaisesRegex(Missing, "http_404"):
            resume.get("job", JOB, 128)
        self.assertEqual(transport.get.call_count, 3)
        ledger = [json.loads(line) for line in (self.root / "sources.jsonl").read_bytes().splitlines()]
        self.assertEqual([entry["file"] for entry in ledger], ["build.json", "job"])
        with self.assertRaisesRegex(RuntimeError, "origin mismatch"):
            Capture(self.root).get("build.json", JOB, 128)

    def test_interrupted_ledger_write_can_resume(self):
        transport = Mock()
        transport.get.return_value = b"fixture"
        recorder = Recorder(self.root, transport)
        write = os.write
        with patch("catalog.discovery.collect.os.write", side_effect=lambda fd, line: write(fd, line[:8])):
            with self.assertRaisesRegex(OSError, "incomplete observation ledger write"):
                recorder.get("build.json", BUILD, 128)
        self.assertEqual((self.root / "sources.jsonl").read_bytes(), b"")
        self.assertEqual((self.root / "build.json").read_bytes(), b"fixture")
        self.assertEqual(Recorder(self.root, transport).get("build.json", BUILD, 128), b"fixture")

    def test_private_directory_lock_and_symlinks(self):
        with private_capture(self.root):
            with self.assertRaises(BlockingIOError), private_capture(self.root):
                self.fail("capture locked twice")
        target = self.root / "linked"
        target.symlink_to(self.root, target_is_directory=True)
        with self.assertRaisesRegex(ValueError, "private capture directory"), private_capture(target):
            self.fail("symlink accepted as capture root")
        with self.assertRaisesRegex(ValueError, "invalid capture directory"):
            Recorder(self.root, Mock()).record("linked/observation", BUILD, b"fixture", 128)
