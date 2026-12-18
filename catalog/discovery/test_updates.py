"""Offline fixtures for release-pinned updates and approval retention."""

import json
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import Mock

from catalog.discovery.capture import digest
from catalog.discovery.discover import NIXPKGS
from catalog.discovery.test_candidates import encode, observe
from catalog.discovery.updates import Evidence, Snapshot, github_project, propose, run, verify_update


SYSTEM = "x86_64-linux"
OLD = "a" * 40
NEW = "b" * 40
PROJECT = "https://github.com/Example/Demo"


def pin(version, rev, digit):
    return dict(tool="demo", attr="demo", system=SYSTEM, output="out", version=version,
                store_path="/nix/store/" + digit * 32 + "-demo-" + version, flake=dict(NIXPKGS, rev=rev))


def snapshot(root, row, eval_id, *, homepage=PROJECT, changelog=None, program="demo", signed=True):
    rev = row["flake"]["rev"]
    root.mkdir()
    files = {}

    def write(name, value):
        path = root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        data = encode(value)
        path.write_bytes(data)
        files[name] = digest(data)

    write("inventory.json", [dict(attr="demo", systems=[SYSTEM], program=program, homepage=homepage, changelog=changelog,
                                  version=row["version"], output="out", paths=[row["store_path"]])])
    write("objects.json", {row["store_path"]: dict(sha256="a" * 64, references=[])})
    if signed:
        write(f"shards/{SYSTEM}/{digest(b'demo')[:2]}.json", [dict(
            attr="demo", system=SYSTEM, program=program, stage="signed_closure", resolution=row,
            closure=dict(paths=[row["store_path"]]),
        )])
    manifest = root / "manifest.json"
    manifest.write_bytes(encode(dict(
        format="mise-pkg-candidates-v1", approved=False, files=files,
        source=dict(revision=rev, evaluation=eval_id, tree="c" * 40,
                    release=f"https://releases.nixos.org/nixpkgs/nixpkgs-1.0pre{eval_id}.{rev[:12]}"),
    )))
    return digest(manifest.read_bytes())


class Updates(unittest.TestCase):
    def setUp(self):
        directory = TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.before = pin("2029.100", OLD, "0")
        self.after = pin("spring", NEW, "1")
        self.history = pin("history", "c" * 40, "2")
        self.rows = [self.history, dict(preferred=self.before)]
        self.old = self.root / "old"
        self.new = self.root / "new"
        self.old_sha = snapshot(self.old, self.before, 91)
        self.new_sha = snapshot(self.new, self.after, 92)
        self.ancestry = dict(status="ahead", base_commit=dict(sha=OLD), merge_base_commit=dict(sha=OLD))
        self.latest = dict(tag_name="vspring", draft=False, prerelease=False, published_at="2030-01-01T00:00:00Z")
        self.earlier = dict(tag_name="v2029.100", draft=False, prerelease=False, published_at="2029-01-01T00:00:00Z")

    def proof(self, *, tags=True):
        capture = self.root / "proof"
        observe(capture, f"ancestry/{OLD}...{NEW}.json",
                f"https://api.github.com/repos/NixOS/nixpkgs/compare/{OLD}...{NEW}?page=2&per_page=1",
                encode(self.ancestry))
        if tags:
            observe(capture, "releases/example/demo/latest.json",
                    "https://api.github.com/repos/example/demo/releases/latest", encode(self.latest))
            observe(capture, f"releases/example/demo/tags/{digest(b'v2029.100')}.json",
                    "https://api.github.com/repos/example/demo/releases/tags/v2029.100", encode(self.earlier))
        return capture, digest((capture / "sources.jsonl").read_bytes())

    def plan(self, **settings):
        proof, expected = self.proof(**settings)
        return propose(self.rows, {OLD: [Snapshot(self.old, self.old_sha)]},
                       Snapshot(self.new, self.new_sha), Evidence(proof, expected))

    def test_mapped_release_prefix_is_specific_to_the_project_and_attr(self):
        repo = "reubeno/brush"
        tag = "brush-shell-v0.5.0"
        url = f"https://github.com/{repo}/releases/tag/{tag}"
        hint = dict(attr="brush", version="0.5.0", changelog=url)
        self.assertEqual(github_project(hint), repo)
        for prefix in ("", "v", "brush-"):
            self.assertEqual(github_project(dict(hint, changelog=url.replace("brush-shell-v", prefix))), repo)
        self.assertIsNone(github_project(dict(hint, attr="other")))
        self.assertIsNone(github_project(dict(hint, changelog=url.replace(repo, "other/brush"))))

        evidence = Mock()
        evidence.github.side_effect = [
            self.ancestry, dict(self.latest, tag_name="brush-shell-v0.6.0"), dict(self.earlier, tag_name=tag),
        ]
        result = verify_update(evidence, repo, dict(self.before, attr="brush", version="0.5.0"),
                               dict(self.after, attr="brush", version="0.6.0"), Mock(revision=NEW))
        self.assertEqual(result["from_tag"], tag)
        self.assertEqual(evidence.github.call_args.args[1], f"/repos/{repo}/releases/tags/{tag}")

    def test_exact_newer_stable_tag_keeps_old_pins_and_sets_explicit_preference(self):
        proposed, report = self.plan()
        self.assertEqual(proposed, [self.history, self.before, dict(preferred=self.after)])
        self.assertEqual(report["updated"][0]["upstream"]["to_tag"], "vspring")
        self.assertEqual(report["withheld"], [])

    def test_multiple_partial_snapshots_can_cover_one_previous_revision(self):
        partial = self.root / "partial"
        partial_sha = snapshot(partial, self.before, 91, signed=False)
        evidence, sha256 = self.proof()
        proposed, report = propose(
            self.rows, {OLD: [Snapshot(partial, partial_sha), Snapshot(self.old, self.old_sha)]},
            Snapshot(self.new, self.new_sha), Evidence(evidence, sha256),
        )
        self.assertEqual(proposed[-1], dict(preferred=self.after))
        self.assertEqual(report["withheld"], [])

    def test_missing_release_evidence_requests_exact_upstream_identity(self):
        proposed, report = self.plan(tags=False)
        self.assertEqual(proposed, self.rows)
        self.assertEqual(report["evidence_needed"], {
            "releases/example/demo/latest.json": "https://api.github.com/repos/example/demo/releases/latest",
        })

    def test_missing_old_tag_retains_opaque_version_spelling(self):
        self.before = dict(self.before, version="2029.100~old+2")
        self.rows = [self.history, dict(preferred=self.before)]
        self.old = self.root / "opaque"
        self.old_sha = snapshot(self.old, self.before, 91)
        proof, _ = self.proof(tags=False)
        observe(proof, "releases/example/demo/latest.json",
                "https://api.github.com/repos/example/demo/releases/latest", encode(self.latest))
        expected = digest((proof / "sources.jsonl").read_bytes())
        _, report = propose(self.rows, {OLD: [Snapshot(self.old, self.old_sha)]},
                            Snapshot(self.new, self.new_sha), Evidence(proof, expected))
        self.assertEqual(report["evidence_needed"], {
            f"releases/example/demo/tags/{digest(b'v2029.100~old+2')}.json":
                "https://api.github.com/repos/example/demo/releases/tags/v2029.100~old%2B2",
        })

    def test_missing_new_build_requests_exact_candidate_job(self):
        self.new = self.root / "pending"
        self.new_sha = snapshot(self.new, self.after, 92, signed=False)
        proposed, report = self.plan(tags=False)
        self.assertEqual(proposed, self.rows)
        self.assertEqual(report["jobs_needed"], ["demo.x86_64-linux"])

    def test_snapshot_requires_the_official_immutable_release_url(self):
        manifest = self.new / "manifest.json"
        document = json.loads(manifest.read_bytes())
        document["source"]["release"] = document["source"]["release"].rsplit("/", 1)[1]
        raw = encode(document)
        manifest.write_bytes(raw)
        with self.assertRaisesRegex(ValueError, "invalid candidate release identity"):
            Snapshot(self.new, digest(raw))

    def test_identity_changes_stay_out_of_proposal(self):
        self.new = self.root / "fork"
        self.new_sha = snapshot(self.new, self.after, 92, homepage="https://github.com/other/demo")
        proposed, report = self.plan()
        self.assertEqual(proposed, self.rows)
        self.assertIn("changed upstream repository", report["withheld"][0]["reason"])

    def test_accepts_same_repository_when_homepage_moves_to_documentation(self):
        self.new = self.root / "docs-homepage"
        self.new_sha = snapshot(
            self.new, self.after, 92, homepage="https://example.readthedocs.io/",
            changelog=f"{PROJECT}/releases/tag/vspring",
        )
        proposed, report = self.plan()
        self.assertEqual(proposed[-1], dict(preferred=self.after))
        self.assertEqual(report["withheld"], [])

    def test_changelog_for_a_different_version_does_not_establish_identity(self):
        self.new = self.root / "wrong-changelog"
        self.new_sha = snapshot(
            self.new, self.after, 92, homepage="https://example.readthedocs.io/",
            changelog=f"{PROJECT}/releases/tag/v2029.100",
        )
        proposed, report = self.plan()
        self.assertEqual(proposed, self.rows)
        self.assertIn("changed upstream repository", report["withheld"][0]["reason"])

    def test_changelog_accepts_literal_and_percent_encoded_plus(self):
        hint = dict(attr="demo", version="1.2.3+Build", homepage="https://example.readthedocs.io/")
        for suffix in ("v1.2.3+Build", "v1.2.3%2BBuild", "v1.2.3%2bBuild"):
            with self.subTest(suffix=suffix):
                self.assertEqual(
                    github_project(dict(hint, changelog=f"{PROJECT}/releases/tag/{suffix}")), "example/demo",
                )
        for suffix in ("v1.2.3+build", "v1.2.3%252BBuild", "v1.2.3%2FBuild", "v1.2.3%FFBuild"):
            with self.subTest(suffix=suffix):
                self.assertIsNone(github_project(dict(hint, changelog=f"{PROJECT}/releases/tag/{suffix}")))

    def test_rebuild_of_same_version_leaves_approved_bytes_unchanged(self):
        self.new = self.root / "rebuild"
        self.new_sha = snapshot(self.new, pin(self.before["version"], NEW, "1"), 92)
        proposed, report = self.plan(tags=False)
        self.assertEqual(proposed, self.rows)
        self.assertEqual(report["updated"], [])
        self.assertEqual(report["evidence_needed"], {})

    def test_non_descendant_and_prerelease_stay_out_of_proposal(self):
        for condition in ("behind", "prerelease", "published_at"):
            with self.subTest(condition=condition):
                prior = (self.ancestry.copy(), self.latest.copy())
                if condition == "behind":
                    self.ancestry["status"] = "behind"
                elif condition == "prerelease":
                    self.latest["prerelease"] = True
                else:
                    self.latest["published_at"] = "2028-01-01T00:00:00Z"
                proposed, report = self.plan()
                self.assertEqual(proposed, self.rows)
                self.assertEqual(len(report["withheld"]), 1)
                (self.root / "proof" / "sources.jsonl").unlink()
                self.ancestry, self.latest = prior

    def test_digest_mismatch_stops_before_writing_a_proposal(self):
        approved = self.root / "approved.json"
        raw = encode(self.rows)
        approved.write_bytes(raw)
        proof, expected = self.proof()
        dest = self.root / "proposed"
        args = ([(self.old, self.old_sha)], (self.new, self.new_sha), (proof, expected))
        with self.assertRaisesRegex(ValueError, "approved rows digest mismatch"):
            run(dest, approved, "0" * 64, *args)
        with self.assertRaisesRegex(ValueError, "ledger digest mismatch"):
            run(dest, approved, digest(raw), *args[:2], (proof, "0" * 64))
        self.assertFalse(dest.exists())
        run(dest, approved, digest(raw), *args)
        report = json.loads((dest / "report.json").read_bytes())
        self.assertFalse(report["approved"])
        self.assertEqual(report["baseline_sha256"], digest(raw))
        self.assertEqual(json.loads((dest / "proposed.json").read_bytes())[-1]["preferred"], self.after)
