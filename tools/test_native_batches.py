import json
import tempfile
import unittest
from pathlib import Path

from native_batches import candidates, checked, passes, plan, sha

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
