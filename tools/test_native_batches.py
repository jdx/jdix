import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from native_batches import (
    MAX_NARINFO_BYTES,
    candidates,
    checked,
    export_reviewed,
    passes,
    plan,
    reviewed_records,
    sha,
)

POLICY = "a" * 64
INSTALLER = "b" * 64
SYSTEM = "x86_64-linux"


def record(attr):
    pin = dict(system=SYSTEM, tool=attr, attr=attr, flake=dict(rev="1" * 40), store_path="root")
    return dict(
        resolution=pin,
        program=attr,
        closure={
            "root": dict(sha256="c" * 64, references=["dep"]),
            "dep": dict(sha256="d" * 64, references=[]),
        },
    )


class BatchTests(unittest.TestCase):
    def test_order_and_bounds(self):
        records = [record(attr) for attr in "cba"]
        batches = plan(records, POLICY, INSTALLER, set(), 2)["batches"]
        self.assertEqual(
            [[item["program"] for item in batch] for batch in batches],
            [["a", "b"], ["c"]],
        )
        with self.assertRaises(ValueError):
            plan(records, POLICY, INSTALLER, set(), 0)

    def test_reuse(self):
        def jobs(row, passed, policy=POLICY, installer=INSTALLER):
            return plan([row], policy, installer, passed, 1)["batches"]

        row = record("tool")
        key = jobs(row, set())[0][0]["test_sha256"]
        receipt = dict(test_sha256=key, passed=True, expires_at=10)
        good = passes([receipt], 9)
        self.assertFalse(jobs(row, good))
        self.assertTrue(jobs(row, passes([receipt], 10)))
        self.assertTrue(jobs(row, passes([dict(receipt, passed=False)], 9)))
        with self.assertRaises(ValueError):
            passes([receipt, receipt], 9)
        with self.assertRaises(ValueError):
            passes([dict(receipt, passed="true")], 9)
        self.assertTrue(jobs(row, good, policy=INSTALLER))
        self.assertTrue(jobs(row, good, installer=POLICY))
        self.assertTrue(jobs(dict(row, program="other"), good))
        for change in (dict(system="aarch64-darwin"), dict(flake=dict(rev="2" * 40))):
            self.assertTrue(
                jobs(dict(row, resolution=dict(row["resolution"], **change)), good)
            )
        row["closure"]["dep"]["sha256"] = POLICY
        self.assertTrue(jobs(row, good))

    def test_review_requires_exact_pin_and_program(self):
        a, b, c = records = [record(attr) for attr in "abc"]
        left, right = [
            dict(resolution=row["resolution"], program=row["program"]) for row in (a, c)
        ]
        self.assertEqual(reviewed_records(reversed(records), [right, left]), [a, c])
        for reviews in (
            [],
            [left, left],
            [left, dict(right, program=b["program"])],
            [left, dict(right, resolution=dict(c["resolution"], store_path="old"))],
            [left, dict(right, resolution=dict(c["resolution"], system="aarch64-darwin"))],
            [dict(left, resolution=dict(a["resolution"], attr="missing"))],
        ):
            with self.subTest(reviews=reviews), self.assertRaises(ValueError):
                reviewed_records(records, reviews)

    def test_export_requires_every_current_pass(self):
        records = [record(attr) for attr in "ab"]
        batch = plan(records, POLICY, INSTALLER, set(), 2)["batches"][0]
        receipts = [
            dict(test_sha256=job["test_sha256"], passed=True, expires_at=10)
            for job in batch
        ]
        with patch("native_batches.time.time", return_value=9) as clock:
            with self.assertRaisesRegex(ValueError, "missing current native pass: b$"):
                export_reviewed(records, POLICY, INSTALLER, receipts[:1], None)
            with self.assertRaisesRegex(ValueError, "missing current native pass: a, b$"):
                export_reviewed(records, POLICY, POLICY, receipts, None)
            clock.return_value = 10
            with self.assertRaisesRegex(ValueError, "missing current native pass: a, b$"):
                export_reviewed(records, POLICY, INSTALLER, receipts, None)

    def test_export_checks_serving_cache_for_every_dependency(self):
        keys = [digit * 32 for digit in "01"]
        root, dep = [f"/nix/store/{key}-name" for key in keys]
        row = record("tool")
        dep_data = b"d" * MAX_NARINFO_BYTES
        row["resolution"]["store_path"] = root
        row["closure"] = {
            root: dict(sha256=sha(b"root"), references=[dep]),
            dep: dict(sha256=sha(dep_data), references=[]),
        }
        job = plan([row], POLICY, INSTALLER, set(), 1)["batches"][0][0]
        trusted = [dict(test_sha256=job["test_sha256"], passed=True, expires_at=1 << 62)]
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp).resolve()
            cache = work / "real" / "cache"
            cache.mkdir(parents=True)
            for key, data in zip(keys, (b"root", dep_data)):
                (cache / f"{key}.narinfo").write_bytes(data)
            self.assertEqual(
                export_reviewed([row], POLICY, INSTALLER, trusted, cache),
                [row["resolution"]],
            )
            expiring = [dict(trusted[0], expires_at=10)]
            with (
                patch("native_batches.time.time", side_effect=[9, 10]),
                self.assertRaisesRegex(ValueError, "missing current native pass: tool$"),
            ):
                export_reviewed([row], POLICY, INSTALLER, expiring, cache)
            dep_info = cache / f"{keys[1]}.narinfo"
            dep_info.write_bytes(b"changed dependency")
            with self.assertRaisesRegex(ValueError, "serving cache metadata changed"):
                export_reviewed([row], POLICY, INSTALLER, trusted, cache)
            dep_info.unlink()
            with self.assertRaises(FileNotFoundError):
                export_reviewed([row], POLICY, INSTALLER, trusted, cache)
            dep_info.mkdir()
            with self.assertRaisesRegex(ValueError, "expected regular file"):
                export_reviewed([row], POLICY, INSTALLER, trusted, cache)
            dep_info.rmdir()
            outside = work / "outside.narinfo"
            outside.write_bytes(dep_data)
            dep_info.symlink_to(outside)
            with self.assertRaises(OSError):
                export_reviewed([row], POLICY, INSTALLER, trusted, cache)
            dep_info.unlink()
            dep_info.write_bytes(dep_data)
            alias = work / "alias"
            alias.symlink_to(cache, target_is_directory=True)
            ancestor = work / "ancestor"
            ancestor.symlink_to(cache.parent, target_is_directory=True)
            for linked in (alias, ancestor / "cache"):
                with self.subTest(linked=linked), self.assertRaises(OSError):
                    export_reviewed([row], POLICY, INSTALLER, trusted, linked)

    def test_export_bounds_serving_metadata_even_when_digest_matches(self):
        key = "0" * 32
        root = f"/nix/store/{key}-name"
        row = record("tool")
        row["resolution"]["store_path"] = root
        data = b"x" * (MAX_NARINFO_BYTES + 1)
        row["closure"] = {root: dict(sha256=sha(data), references=[])}
        job = plan([row], POLICY, INSTALLER, set(), 1)["batches"][0][0]
        receipts = [dict(test_sha256=job["test_sha256"], passed=True, expires_at=1 << 62)]
        with tempfile.TemporaryDirectory() as tmp:
            cache = Path(tmp).resolve()
            (cache / f"{key}.narinfo").write_bytes(data)
            with self.assertRaisesRegex(ValueError, "exceeds 65536 bytes"):
                export_reviewed([row], POLICY, INSTALLER, receipts, cache)

    def test_review_file_requires_bounded_regular_file(self):
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp).resolve()
            target = work / "actual.json"
            target.write_bytes(b"[]")
            self.assertEqual(checked(target, sha(b"[]"), limit=2), [])
            with self.assertRaisesRegex(ValueError, "exceeds 1 bytes"):
                checked(target, sha(b"[]"), limit=1)
            reviewed = work / "reviewed.json"
            reviewed.symlink_to(target)
            with self.assertRaises(OSError):
                checked(reviewed, sha(b"[]"), limit=16)
            reviewed.unlink()
            os.mkfifo(reviewed)
            result = subprocess.run(
                [
                    sys.executable,
                    "-B",
                    str(Path(__file__).with_name("native_batches.py")),
                    str(work),
                    POLICY,
                    SYSTEM,
                    POLICY,
                    INSTALLER,
                    "--size",
                    "1",
                    "--reviewed",
                    str(reviewed),
                    sha(b"[]"),
                ],
                capture_output=True,
                text=True,
                timeout=5,
            )
            self.assertEqual(result.returncode, 1)
            self.assertEqual(result.stdout, "")
            self.assertIn("expected regular file: reviewed.json", result.stderr)

    def test_pinned_tree(self):
        with tempfile.TemporaryDirectory() as tmp:
            tree = Path(tmp)

            def write(name, data):
                path = tree / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(json.dumps(data))
                return sha(path.read_bytes())

            expected = record("tool")
            shard = f"shards/{SYSTEM}/{sha(b'tool')[:2]}.json"
            row = dict(
                expected,
                stage="signed_closure",
                system=SYSTEM,
                attr="tool",
                closure=dict(paths=["root", "dep"]),
            )
            files = {
                shard: write(shard, [row, dict(stage="pending")]),
                "objects.json": write("objects.json", expected["closure"]),
            }
            miller = dict(record("miller"), program="mlr")
            yq = dict(record("yq-go"), program="yq")
            ripgrep = dict(record("ripgrep"), program="rg")
            helm = dict(record("kubernetes-helm"), program="helm")
            tofu = dict(record("opentofu"), program="tofu")
            unknown = dict(record("unknown"), program="other")
            for candidate in (helm, miller, tofu, yq, ripgrep, unknown):
                attr = candidate["resolution"]["attr"]
                name = f"shards/{SYSTEM}/{sha(attr.encode())[:2]}.json"
                files[name] = write(name, [dict(row, attr=attr, resolution=candidate["resolution"], program=candidate["program"])])
            manifest = write(
                "manifest.json",
                dict(format="mise-pkg-candidates-v1", approved=False, files=files),
            )
            records = sorted(candidates(tree, manifest, SYSTEM), key=lambda record: record["resolution"]["attr"])
            self.assertEqual(records, [helm, miller, tofu, ripgrep, expected, yq])
            review = dict(resolution=unknown["resolution"], program=unknown["program"])
            with self.assertRaisesRegex(ValueError, "reviewed row does not match a complete candidate"):
                reviewed_records(records, [review])
            self.assertEqual(list(candidates(tree, manifest, "aarch64-darwin")), [])
            write(shard, [])
            with self.assertRaises(ValueError):
                list(candidates(tree, manifest, SYSTEM))
            with self.assertRaises(ValueError):
                checked(tree / "manifest.json", POLICY)
