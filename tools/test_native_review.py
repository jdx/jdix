import base64
import http.client
import json
import os
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import Mock, patch
from zipfile import ZipFile

from tools import native_review as review


class Identity(unittest.TestCase):
    def setUp(self):
        self.recipe = """{
  fetchFromGitHub,
}:
buildGoModule (finalAttrs: {
  pname = "sample";
  version = "1.2";

  src = fetchFromGitHub {
    owner = "one";
    repo = "two";
    tag = "v${finalAttrs.version}";
    hash = "sha256-""" + base64.b64encode(b"x" * 32).decode() + """";
  };
})
"""

    def test_literal_pins(self):
        for field, tag in [('tag = "v${finalAttrs.version}"', "v1.2"),
                           ('rev = "pkg-v1.2"', "pkg-v1.2"), ("tag = finalAttrs.version", "1.2")]:
            text = self.recipe.replace('tag = "v${finalAttrs.version}"', field)
            self.assertEqual(review.source(text, "sample", "1.2")[:2], ("one/two", tag))

    def test_hold_ambiguous_pins(self):
        for old, new in [('owner = "one";', 'owner = "one";\n    owner = "two";'),
                         ('tag =', 'rev = "v1.2";\n    tag ='), ("one", "../other"),
                         ('src =', '# src ='), ("finalAttrs.version", "other"),
                         ("v${finalAttrs.version}", "v1.20"), ("1.2", "unrelated"),
                         ("sha256-", "sha512-"), ('repo = "two"', "repo = fetch")]:
            with self.subTest(new=new), self.assertRaises(ValueError):
                review.source(self.recipe.replace(old, new), "sample", "1.2")

    def test_git_chain(self):
        raw = self.recipe.encode()
        oid = review.oid("blob", raw)
        docs = [{"content": base64.b64encode(raw).decode(), "encoding": "base64"}]
        for name in ("package.nix", "sample", "sa", "by-name", "pkgs"):
            mode = "100644" if name == "package.nix" else "040000"
            docs.append(dict(tree=[dict(mode=mode, path=name, sha=oid)], truncated=False))
            oid = review.oid("tree", (mode.lstrip("0") + " " + name).encode() + b"\0" + bytes.fromhex(oid))
        api = Mock()
        api.get.side_effect = reversed(docs)
        self.assertEqual(review.recipe(api, oid, "sample"), raw)
        docs[0]["content"] = "YWJj"
        api.get.side_effect = reversed(docs)
        with self.assertRaisesRegex(ValueError, "recipe digest"):
            review.recipe(api, oid, "sample")
        docs[-1]["tree"][0]["path"] = "other"
        api.get.side_effect = reversed(docs)
        with self.assertRaisesRegex(ValueError, "tree mismatch"):
            review.recipe(api, oid, "sample")

    def test_bound_upstream(self):
        url = "https://github.com/one/two"
        base = "https://api.github.com/repos/one/two/git/"
        commit = "c" * 40
        responses = [dict(full_name="one/two", private=False, visibility="public", archived=False, disabled=False, fork=False),
                     dict(ref="refs/tags/v1.2", url=base + "refs/tags/v1.2", object=dict(type="tag", sha="a" * 40)),
                     dict(tag="v1.2", sha="a" * 40, object=dict(type="commit", sha=commit, url=base + "commits/" + commit)),
                     dict(id=1, tag_name="v1.2", html_url=url + "/releases/tag/v1.2", draft=False,
                          prerelease=False, published_at="2026-01-01T00:00:00Z")]
        api = Mock()
        api.get.side_effect = responses
        self.assertEqual(review.corroborate(api, "one/two", "v1.2", [url])["commit"], commit)
        for index, delta in [(0, dict(private=True)), (0, dict(visibility="internal")),
                             (0, dict(archived=True)), (0, dict(fork=True)), (1, dict(ref="refs/tags/v1")),
                             (2, dict(sha="b" * 40)), (3, dict(prerelease=True)), (3, dict(html_url=url))]:
            altered = responses.copy()
            altered[index] = dict(altered[index], **delta)
            api.get.side_effect = altered
            with self.subTest(delta=delta), self.assertRaises(ValueError):
                review.corroborate(api, "one/two", "v1.2", [url])

    @patch.object(review.discover, "fetch", side_effect=http.client.IncompleteRead(b'{"partial":'))
    def test_truncated_response_stops_online_work_without_caching_partial_data(self, fetch):
        with TemporaryDirectory() as directory:
            api = review.Evidence(Path(directory), 2)
            with self.assertRaisesRegex(ValueError, "unavailable"):
                api.get("one/two")
            with self.assertRaisesRegex(ValueError, "missing"):
                api.get("two/three")
            fetch.assert_called_once()
            self.assertEqual(list(Path(directory).iterdir()), [])

    @patch.dict(os.environ, {"GH_TOKEN": "test-token"})
    @patch.object(http.client, "HTTPSConnection")
    def test_recipe_requests_are_always_anonymous(self, connection):
        conn = connection.return_value
        response = conn.getresponse.return_value
        response.status, response.length = 404, 0
        with TemporaryDirectory() as directory:
            api = review.Evidence(Path(directory), 2)
            with self.assertRaisesRegex(ValueError, "unavailable"):
                api.get("one/two")
            self.assertNotIn("Authorization", conn.request.call_args.kwargs["headers"])
            self.assertEqual(list(Path(directory).iterdir()), [])
            # The separate fixed-source discovery path retains its token.
            with self.assertRaisesRegex(ValueError, "HTTP 404"):
                review.discover.fetch(review.discover.GITHUB, "/repos/NixOS/nixpkgs")
            self.assertIn("Authorization", conn.request.call_args.kwargs["headers"])

    @patch.object(review.discover, "fetch", return_value={"a": 1})
    def test_request_budget_and_replay(self, fetch):
        with TemporaryDirectory() as directory:
            api = review.Evidence(Path(directory), 1)
            self.assertEqual(api.get("one/two"), {"a": 1})
            with self.assertRaisesRegex(ValueError, "missing"):
                api.get("two/three")
            self.assertEqual(review.Evidence(Path(directory), 0).get("one/two"), {"a": 1})
            fetch.assert_called_once()


class Worker(unittest.TestCase):
    def setUp(self):
        worker = review.native_worker
        sha = review.native.sha
        policy = dict(system="aarch64-darwin", workers=worker.WORKERS, timeout=worker.POLICY_TIMEOUT,
                      budget=worker.BUDGET, runner=sha(Path(worker.__file__).read_bytes()),
                      fetcher=sha(worker.FETCHER.read_bytes()), sandbox=sha(worker.PROFILE.read_bytes()))
        row = dict(resolution=dict(attr="sample"), program="sample")
        self.work = dict(approved=False, records=[row], system=policy["system"], budget=worker.BUDGET)
        summary = dict(approved=False, system=policy["system"], budget=worker.BUDGET,
                       checked=1, blocked=0, native_passes=1, reasons={})
        plan = review.native.plan([row], sha(json.dumps(policy, sort_keys=True).encode()), "b" * 64, set(), 10)
        receipt = dict(passed=True, status=0, expires_at=10, test_sha256=plan["batches"][0][0]["test_sha256"])
        self.docs = [policy, summary, plan, [receipt]]

    def test_expiry(self):
        self.assertTrue(next(review.observed(self.work, self.docs, 9))[1]["passed"])
        self.assertFalse(next(review.observed(self.work, self.docs, 10))[1]["passed"])

    def test_digest_join_survives_independent_reordering(self):
        policy, summary, plan, _ = self.docs
        digest = plan["policy_sha256"]
        rows = [dict(resolution=dict(attr=name), program=name) for name in ("z", "a", "m")]
        summary.update(checked=3, native_passes=1, reasons=dict(other=2))
        plan = review.native.plan(rows, digest, plan["installer_sha256"], set(), 10)
        a, m, z = plan["batches"][0]
        receipts = [dict(test_sha256=j["test_sha256"], passed=j is m, status=0 if j is m else 1, expires_at=10,
                         **({} if j is m else dict(reason="other"))) for j in (m, z, a)]
        for ordered in (rows, rows[::-1]):
            for outcomes in (receipts, receipts[::-1]):
                work = dict(self.work, records=ordered)
                observed = list(review.observed(work, [policy, summary, plan, outcomes], 0))
                self.assertEqual({row["program"]: obs["passed"] for row, obs in observed},
                                 {"a": False, "m": True, "z": False})
                for row, obs in observed:
                    self.assertEqual(row["resolution"], obs["pin"])

    def test_duplicate_input_key(self):
        self.work["records"] *= 2
        plan = self.docs[2]
        self.docs[2] = review.native.plan(self.work["records"], plan["policy_sha256"],
                                          plan["installer_sha256"], set(), 10)
        with self.assertRaisesRegex(ValueError, "duplicate test key"):
            list(review.observed(self.work, self.docs, 0))

    def test_worker_binding(self):
        policy, summary, plan, receipts = self.docs
        for docs in ([dict(policy, timeout=0), summary, plan, receipts],
                     [dict(policy, timeout=dict(policy["timeout"], max=600)), summary, plan, receipts],
                     [policy, dict(summary, reasons=dict(other=1)), plan, receipts],
                     [policy, dict(summary, checked=2), plan, receipts],
                     [policy, summary, dict(plan, batches=[]), receipts],
                     [policy, summary, plan, receipts * 2],
                     [policy, summary, plan, [dict(receipts[0], test_sha256="a" * 64)]],
                     [policy, summary, plan, [dict(receipts[0], status=1)]]):
            with self.assertRaises(ValueError):
                list(review.observed(self.work, docs, 0))

    def test_zip(self):
        with TemporaryDirectory() as directory:
            p = Path(directory) / "archive.zip"
            with ZipFile(p, "w") as z:
                for name, data in zip(("policy", "summary", "plan", "receipts"), self.docs, strict=True):
                    z.writestr(name + ".json", json.dumps(data))
            self.assertEqual(review.artifact(p, review.native.sha(p.read_bytes())), self.docs)
            with self.assertRaisesRegex(ValueError, "digest"):
                review.artifact(p, "a" * 64)
            with ZipFile(p, "a") as z:
                z.writestr("extra", "x")
            with self.assertRaisesRegex(ValueError, "unexpected"):
                review.artifact(p, review.native.sha(p.read_bytes()))

    def test_report_keeps_observations_unapproved(self):
        row = self.work["records"][0]
        system = self.work["system"]
        manifest = "a" * 64
        row["resolution"]["system"] = system
        row["resolution"]["tool"] = "sample"
        row["resolution"]["version"] = "1.2"
        self.work.update(manifest=manifest, page=0, origin=dict(run=1))
        policy, summary, plan, receipts = self.docs
        policy["image"] = "test"
        summary.update(manifest=manifest, page=0, origin=dict(run=1))
        digest = review.native.sha(json.dumps(policy, sort_keys=True).encode())
        self.docs[2] = review.native.plan([row], digest, plan["installer_sha256"], set(), 10)
        receipts[0]["test_sha256"] = self.docs[2]["batches"][0][0]["test_sha256"]
        shard = f"shards/{system}/{review.native.sha(b'sample')[:2]}.json"
        files = {"inventory.json": "", "comparison.json": "", shard: ""}
        data = {"manifest.json": dict(files=files, source=dict(tree="b" * 40)),
                "inventory.json": [dict(attr="sample", version="1.2")],
                "comparison.json": dict(new_tool=[f"rows/sample-{system}.json"]),
                shard: [dict(attr="sample", build_id=42)]}
        workers = [(self.work, self.docs, "d" * 64, "e" * 64)]
        with patch.object(review.native, "checked", side_effect=lambda path, *a, **k: data[str(path)]), \
                patch.object(review.native, "candidates", side_effect=lambda t, m, s: [row] if s == system else []):
            api = review.Evidence(Path("."), 0)
            result = review.report(Path("."), manifest, workers, api, 1)
            self.assertIs(result["approved"], False)
            self.assertEqual(result["counts"], {"missing platform": 1})
            self.assertFalse(api.requests)
            with self.assertRaisesRegex(ValueError, "duplicate worker"):
                review.report(Path("."), manifest, workers * 2, api, 1)
            with self.assertRaisesRegex(ValueError, "mixed discovery"):
                review.report(Path("."), "c" * 64, workers, api, 1)
