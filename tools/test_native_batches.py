import json
import tempfile
import unittest
from pathlib import Path

from native_batches import (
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
    pin = dict(system=SYSTEM, attr=attr, flake=dict(rev="1" * 40), store_path="root")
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
        with self.assertRaisesRegex(ValueError, "missing current native pass: b$"):
            export_reviewed(records, POLICY, INSTALLER, passes(receipts[:1], 9), None)
        with self.assertRaisesRegex(ValueError, "missing current native pass: a, b$"):
            export_reviewed(records, POLICY, INSTALLER, passes(receipts, 10), None)
        with self.assertRaisesRegex(ValueError, "missing current native pass: a, b$"):
            export_reviewed(records, POLICY, POLICY, passes(receipts, 9), None)

    def test_export_checks_serving_cache_for_every_dependency(self):
        keys = [digit * 32 for digit in "01"]
        root, dep = [f"/nix/store/{key}-name" for key in keys]
        row = record("tool")
        row["resolution"]["store_path"] = root
        row["closure"] = {
            root: dict(sha256=sha(b"root"), references=[dep]),
            dep: dict(sha256=sha(b"dep"), references=[]),
        }
        job = plan([row], POLICY, INSTALLER, set(), 1)["batches"][0][0]
        trusted = {job["test_sha256"]}
        with tempfile.TemporaryDirectory() as tmp:
            cache = Path(tmp)
            for key, data in zip(keys, (b"root", b"dep")):
                (cache / f"{key}.narinfo").write_bytes(data)
            self.assertEqual(
                export_reviewed([row], POLICY, INSTALLER, trusted, cache),
                [row["resolution"]],
            )
            dep_info = cache / f"{keys[1]}.narinfo"
            dep_info.write_bytes(b"changed dependency")
            with self.assertRaisesRegex(ValueError, "serving cache metadata changed"):
                export_reviewed([row], POLICY, INSTALLER, trusted, cache)
            dep_info.unlink()
            with self.assertRaises(FileNotFoundError):
                export_reviewed([row], POLICY, INSTALLER, trusted, cache)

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
            manifest = write(
                "manifest.json",
                dict(format="mise-pkg-candidates-v1", approved=False, files=files),
            )
            self.assertEqual(list(candidates(tree, manifest, SYSTEM)), [expected])
            self.assertEqual(list(candidates(tree, manifest, "aarch64-darwin")), [])
            write(shard, [])
            with self.assertRaises(ValueError):
                list(candidates(tree, manifest, SYSTEM))
            with self.assertRaises(ValueError):
                checked(tree / "manifest.json", POLICY)
