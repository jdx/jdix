"""Plan bounded candidate collection from independently pinned shards."""

from collections import defaultdict
import json
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest

from catalog.discovery.capture import digest
from catalog.discovery.discover import NIXPKGS
from catalog.discovery.plan_jobs import bucket_for, plan
from catalog.discovery.release import BASE


LINUX, MAC = "x86_64-linux", "aarch64-darwin"
REV = "e" * 40


def row(attr, system=LINUX, *, program=None, stage="job", reason="uncaptured"):
    return dict(attr=attr, system=system, program=program or attr, stage=stage, reason=reason)


def encode(value):
    return json.dumps(value).encode()


class PlanJobs(unittest.TestCase):
    def setUp(self):
        root = TemporaryDirectory()
        self.addCleanup(root.cleanup)
        self.tree = Path(root.name).resolve()
        self.approvals = self.tree / "approved.json"
        tool = dict(
            tool="alias", attr="existing", system=LINUX, version="0.2", output="out",
            store_path="/nix/store/" + "0" * 32 + "-existing-0.2", flake=dict(NIXPKGS, rev=REV),
        )
        data = encode([tool])
        self.approvals.write_bytes(data)
        self.approved_digest = digest(data)
        self.source = dict(revision=REV, tree="a" * 40, evaluation=12,
                           release=f"{BASE}nixpkgs-1.0pre123.{REV[:12]}")

    def manifest(self, rows, *, inputs=None, source=None):
        groups = defaultdict(list)
        for record in rows:
            name = f"shards/{record['system']}/{bucket_for(record['attr'])}.json"
            groups[name].append(record)
        files = {}
        for name, records in groups.items():
            path = self.tree / name
            path.parent.mkdir(parents=True, exist_ok=True)
            data = encode(sorted(records, key=lambda item: item["attr"]))
            path.write_bytes(data)
            files[name] = digest(data)
        document = dict(
            approved=False, format="mise-pkg-candidates-v1", files=files, source=source or self.source,
            inputs=inputs or dict(approved_sha256=self.approved_digest),
        )
        raw = encode(document)
        (self.tree / "manifest.json").write_bytes(raw)
        return digest(raw)

    def plan(self, manifest_sha, **options):
        return plan(self.tree, manifest_sha, self.approvals, self.approved_digest, **options)

    def test_only_pending_new_tools_and_platforms_with_known_programs(self):
        manifest_sha = self.manifest([
            row("existing"), row("existing", MAC), row("alias", MAC),
            row("miller", program="mlr"), row("wrong", program="other"),
            row("retry", reason="http_404"), row("known-bad", reason="other"),
            row("needs-root", stage="cache"), row("needs-dependency", stage="closure"),
            row("too-large", stage="closure", reason="closure_limit"),
            row("complete", stage="signed_closure"),
        ])
        result = self.plan(manifest_sha)
        self.assertEqual(
            set(result["jobs"]),
            {f"existing.{MAC}", f"miller.{LINUX}", f"retry.{LINUX}", f"needs-root.{LINUX}", f"needs-dependency.{LINUX}"},
        )
        self.assertFalse(result["approved"])
        self.assertIsNone(result["next_cursor"])

    def test_resume_after_a_fresh_replay_of_the_same_release(self):
        initial = [row("bat"), row("cat"), row("bat", MAC)]
        whole = self.plan(self.manifest(initial))["jobs"]
        self.assertEqual(whole.index(f"bat.{LINUX}"), whole.index(f"bat.{MAC}") + 1)
        first = self.plan(self.manifest(initial), limit=1)
        self.assertEqual(first["jobs"], whole[:1])
        finished = first["jobs"][0]
        replayed = [
            dict(entry, stage="signed_closure")
            if f"{entry['attr']}.{entry['system']}" == finished else entry
            for entry in initial
        ]
        tail = self.plan(self.manifest(replayed), after=first["next_cursor"])
        self.assertEqual(tail["jobs"], whole[1:])
        self.assertIsNone(tail["next_cursor"])
        with self.assertRaisesRegex(ValueError, "different release"):
            self.plan(self.manifest(replayed, source=dict(self.source, evaluation=13)),
                      after=first["next_cursor"])
        bucket = bucket_for("bat")
        single_shard = self.plan(self.manifest(initial), shard=bucket)
        self.assertEqual(single_shard["jobs"], [job for job in whole if job.startswith("bat.")])

    def test_cursor_cannot_change_sweep_scope(self):
        manifest = self.manifest([row("bat"), row("bat", MAC), row("cat")])
        shard = bucket_for("bat")
        first = self.plan(manifest, shard=shard, limit=1)
        tail = self.plan(manifest, shard=shard, after=first["next_cursor"])
        self.assertEqual(tail["jobs"], [f"bat.{LINUX}"])
        self.assertIsNone(tail["next_cursor"])
        for scope in (None, bucket_for("cat")):
            with self.assertRaisesRegex(ValueError, "different shard scope"):
                self.plan(manifest, shard=scope, after=first["next_cursor"])
        whole = self.plan(manifest, limit=1)
        with self.assertRaisesRegex(ValueError, "different shard scope"):
            self.plan(manifest, shard=shard, after=whole["next_cursor"])

    def test_rejects_a_moved_baseline_or_modified_shard(self):
        with self.assertRaisesRegex(ValueError, "for these approved rows"):
            self.plan(self.manifest([row("new")], inputs=dict(approved_sha256="a" * 64)))
        manifest = self.manifest([row("new")])
        shard = self.tree / "shards" / LINUX / f"{bucket_for('new')}.json"
        shard.write_bytes(b"[]")
        with self.assertRaisesRegex(ValueError, "digest mismatch"):
            self.plan(manifest)
        with self.assertRaisesRegex(ValueError, "job limit"):
            self.plan(manifest, limit=21)
