"""Offline replay fixtures for a release, Hydra builds and signed narinfos."""

import base64
import contextlib
import hashlib
import io
import json
import lzma
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

from catalog.discovery import candidates, collect, discover
from catalog.discovery.capture import digest
from tools import native_batches


def observe(root, name, url, data):
    path = root / name
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data)
    with (root / "sources.jsonl").open("a") as ledger:
        print(json.dumps(dict(file=name, url=url, size=len(data), sha256=digest(data))), file=ledger)


def encode(document):
    return json.dumps(document).encode()


def pin(attr, system, revision, path):
    return dict(
        tool=attr, attr=attr, system=system, version="1.2", output="out",
        flake=dict(discover.NIXPKGS, rev=revision), store_path=path,
    )


class Replay(unittest.TestCase):
    def setUp(self):
        self.stack = contextlib.ExitStack()
        self.addCleanup(self.stack.close)
        self.root = Path(self.stack.enter_context(tempfile.TemporaryDirectory())).resolve()
        self.capture = self.root / "capture"
        self.key = Ed25519PrivateKey.generate()
        self.dependency = "/nix/store/" + "0" * 32 + "-some-dep"
        self.tree = "a" * 40
        header = f"tree {self.tree}\nauthor fixture\ncommitter fixture"
        message = "fixture commit\n"
        signature = "-----BEGIN TEST-----\nfixture\n-----END TEST-----"
        signed = (header + "\ngpgsig " + signature.replace("\n", "\n ") + "\n\n" + message).encode()
        self.revision = hashlib.sha1(f"commit {len(signed)}\0".encode() + signed).hexdigest()
        self.release = f"nixpkgs-1.0pre123.{self.revision[:12]}"
        self.url = "https://releases.nixos.org/nixpkgs/" + self.release
        self.demo = "/nix/store/" + "1" * 32 + "-demo-1.2"
        self.new = "/nix/store/" + "2" * 32 + "-new-1.2"
        self.system = "x86_64-linux"
        self.demo_row = pin("demo", self.system, self.revision, self.demo)
        self.approved = self.root / "approved.json"
        self.approved.write_bytes(encode([self.demo_row]))
        self.approved_hash = digest(self.approved.read_bytes())
        blobs = {
            "git-revision": self.revision.encode(),
            "packages.json.br": b"placeholder for the mocked decoder",
            "store-paths.xz": lzma.compress(f"{self.demo}\n{self.new}\n".encode()),
        }
        html = f"<title>nixpkgs-unstable release {self.release}</title>\n<a href='https://hydra.nixos.org/eval/8'>eval</a>\n"
        for file, data in blobs.items():
            self.observe("inputs", file, f"{self.url}/{file}", data)
            html += f"<a href='/nixpkgs/{self.release}/{file}'>{file}</a> <tt>{digest(data)}</tt>\n"
        self.observe("inputs", "release.html", self.url, html.encode())
        self.observe("inputs", "eval-8", "https://hydra.nixos.org/eval/8", encode(dict(
            id=8, builds=[91, 92], jobsetevalinputs={"nixpkgs": dict(
                type="git", uri="https://github.com/NixOS/nixpkgs.git", revision=self.revision,
            )},
        )))
        self.observe("inputs", "commit.json", "https://api.github.com/repos/NixOS/nixpkgs/git/commits/" + self.revision, encode(dict(
            sha=self.revision, tree={"sha": self.tree}, verification=dict(
                verified=True, reason="valid", payload=header + "\n\n" + message, signature=signature,
            ),
        )))
        self.mark_job("demo", 91, self.demo)
        self.mark_job("new", 92, self.new)
        self.narinfo(self.demo, [self.dependency])
        self.narinfo(self.dependency, [])
        def package(attr):
            return dict(
                system=self.system, pname=attr, name=attr + "-1.2", version="1.2",
                outputs=["out"], outputName="out", meta=dict(
                    broken=False, insecure=False, unfree=False, unsupported=False,
                    available=True, mainProgram=attr, platforms=[self.system, "aarch64-darwin"],
                    outputsToInstall=["out"], homepage=f"https://example.org/{attr}",
                    position=f"pkgs/by-name/{attr}/package.nix:7",
                ),
            )
        self.stack.enter_context(patch.object(discover, "CACHE_KEY", self.key.public_key()))
        self.stack.enter_context(patch("catalog.discovery.release.subprocess.check_output", return_value=encode({
            "version": "2", "packages": {"demo": package("demo"), "new": package("new"), "nested.attr": package("demo")},
        })))
        self.stack.enter_context(contextlib.redirect_stdout(io.StringIO()))

    def observe(self, group, name, url, raw):
        observe(self.capture / group, name, url, raw)

    def mark_job(self, attr, bid, root):
        job = f"{attr}.{self.system}"
        url = f"https://hydra.nixos.org/build/{bid}"
        self.observe("hydra", f"evaluation-jobs/{job}", f"https://hydra.nixos.org/eval/8/job/{job}", url.encode())
        self.observe("hydra", f"builds/{bid}.json", url, encode(dict(
            id=bid, job=job, system=self.system, project="nixpkgs", jobset="unstable",
            jobsetevals=[8], finished=1, buildstatus=0, nixname=attr + "-1.2",
            buildoutputs={"out": {"path": root}},
        )))

    def narinfo(self, path, refs, *, signed=True):
        digest_text = "sha256:" + "0" * 52
        signature = base64.b64encode(self.key.sign(";".join([
            "1", path, digest_text, "12" if signed else "99", ",".join(sorted(refs)),
        ]).encode())).decode()
        name = discover.STORE.fullmatch(path)[1] + ".narinfo"
        raw = (
            f"StorePath: {path}\nNarHash: {digest_text}\nNarSize: 12\n"
            f"References: {' '.join(ref.rsplit('/', 1)[1] for ref in refs)}\n"
            f"FileHash: {digest_text}\nFileSize: 9\nCompression: zstd\n"
            f"URL: nar/{'0' * 52}.nar.zst\nSig: cache.nixos.org-1:{signature}\n"
        ).encode()
        self.observe("evidence", f"narinfo/{name}", f"https://cache.nixos.org/{name}", raw)

    def run_tree(self, name="tree"):
        dest = self.root / name
        candidates.run(self.capture, dest, self.approved, self.approved_hash)
        return dest

    def test_collector_retries_inconsistent_release_seed(self):
        original = candidates.Capture(self.capture / "inputs", required=True)
        assets = {entry["url"]: (original.root / name).read_bytes() for name, entry in original.records.items()}
        html = assets[self.url]
        metadata = assets[self.url + "/packages.json.br"]
        inconsistent = {**assets, self.url: html.replace(digest(metadata).encode(), b"0" * 64)}
        target = self.root / "new-capture"
        target.mkdir()

        with patch.object(collect.Transport, "get", side_effect=lambda url, _: inconsistent[url]):
            with self.assertRaisesRegex(ValueError, "bad release digest for packages.json.br"):
                collect.initialize(target, self.release)
        self.assertFalse((target / "inputs" / "sources.jsonl").exists())
        self.assertFalse((target / "inputs" / "release.html").exists())

        with patch.object(collect.Transport, "get", side_effect=lambda url, _: assets[url]) as fetch:
            collect.initialize(target, self.release)
        self.assertEqual(fetch.call_count, 6)
        source, members, _, _ = collect.release_inputs(target / "inputs")
        self.assertEqual(source, dict(release=self.url, revision=self.revision, evaluation=8, tree=self.tree))
        self.assertEqual(members, {91, 92})
        with patch.object(collect.Transport, "get") as fetch:
            collect.initialize(target, self.release)
        fetch.assert_not_called()

    def test_collector_validates_release_payloads_before_recording(self):
        original = candidates.Capture(self.capture / "inputs", required=True)
        assets = {entry["url"]: (original.root / name).read_bytes() for name, entry in original.records.items()}
        target = self.root / "new-capture"
        target.mkdir()
        ledger = target / "inputs" / "sources.jsonl"

        with patch.object(collect.Transport, "get", side_effect=lambda url, _: assets[url]), patch(
            "catalog.discovery.release.subprocess.check_output", return_value=encode(dict(version="unsupported"))
        ):
            with self.assertRaisesRegex(ValueError, "unsupported package metadata"):
                collect.initialize(target, self.release)
        self.assertFalse(ledger.exists())

        paths = self.url + "/store-paths.xz"
        bad = {**assets, paths: b"not an XZ file"}
        bad[self.url] = assets[self.url].replace(digest(assets[paths]).encode(), digest(bad[paths]).encode())
        with patch.object(collect.Transport, "get", side_effect=lambda url, _: bad[url]):
            with self.assertRaisesRegex(ValueError, "invalid release store list"):
                collect.initialize(target, self.release)
        self.assertFalse(ledger.exists())

        with patch.object(collect.Transport, "get", side_effect=lambda url, _: assets[url]):
            collect.initialize(target, self.release)
        self.assertEqual(len(candidates.Capture(target / "inputs", required=True).records), 6)

    def test_replays_signed_candidates_and_separates_approved_rows(self):
        self.narinfo(self.new, [self.dependency])
        dest = self.run_tree()
        summary = json.loads((dest / "metrics.json").read_bytes())
        self.assertEqual(summary["attributes"], 3)
        self.assertEqual(summary["eligible_rows"], 4)
        self.assertEqual(summary["signed_rows"], 2)
        self.assertEqual(summary["signed_comparison"], {"approved_pin": 1, "new_tool": 1})
        self.assertEqual(summary["stops"], {"job/uncaptured": 2})
        self.assertEqual(summary["native_passes"], 0)
        self.assertEqual(json.loads((dest / "inventory.json").read_bytes())[1]["homepage"], "https://example.org/new")
        manifest = (dest / "manifest.json").read_bytes()
        self.assertFalse(json.loads(manifest)["approved"])
        records = list(native_batches.candidates(dest, digest(manifest), self.system))
        self.assertEqual({record["program"] for record in records}, {"demo", "new"})
        self.assertEqual((self.run_tree("replay") / "manifest.json").read_bytes(), manifest)

    def test_unsigned_cache_record_and_wrong_build_are_ineligible(self):
        self.narinfo(self.new, [], signed=False)
        dest = self.run_tree()
        summary = json.loads((dest / "metrics.json").read_bytes())
        self.assertEqual(summary["signed_rows"], 1)
        self.assertFalse((dest / "rows" / "new-x86_64-linux.json").exists())
        build, _ = candidates.build_evidence(candidates.Capture(self.capture / "hydra"), "demo.x86_64-linux", 8)
        hint = dict(attr="demo", version="1.2", name="demo-1.2", output="out", paths=[self.demo])
        with self.assertRaisesRegex(ValueError, "different_evaluation"):
            candidates.resolve(hint, self.system, build, {"revision": self.revision, "evaluation": 8}, {92})

    def test_rejects_job_observation_from_other_eval(self):
        job = "demo.x86_64-linux"
        jobs = candidates.Capture(self.capture / "hydra")
        build, evidence = candidates.build_evidence(jobs, job, 8)
        self.assertEqual(build["id"], 91)
        self.assertEqual(evidence["job_url"], f"https://hydra.nixos.org/eval/8/job/{job}")
        with self.assertRaisesRegex(RuntimeError, "observation origin mismatch"):
            candidates.build_evidence(jobs, job, 9)
        jobs.records[f"evaluation-jobs/{job}"]["url"] = f"https://hydra.nixos.org/job/nixpkgs/unstable/{job}/latest"
        with self.assertRaisesRegex(RuntimeError, "observation origin mismatch"):
            candidates.build_evidence(jobs, job, 8)

    def test_approved_alias_is_matched_by_upstream_attribute(self):
        alias = dict(self.demo_row, tool="public-demo", flake=dict(self.demo_row["flake"], owner="nixos"))
        same_name_other_source = dict(
            self.demo_row, tool="new", attr="new", flake=dict(self.demo_row["flake"], owner="external"),
        )
        self.approved.write_bytes(encode([alias, same_name_other_source]))
        approved, names = candidates.approved_rows(self.approved, digest(self.approved.read_bytes()))
        attrs = {attr for attr, _ in approved}
        cases = [
            (self.demo_row, "approved_pin"),
            (dict(self.demo_row, store_path=self.new), "same_version_change"),
            (dict(self.demo_row, version="other"), "other_pin"),
            (dict(self.demo_row, system="aarch64-darwin"), "new_platform"),
            (dict(self.demo_row, tool="new", attr="new", store_path=self.new), "tool_name_conflict"),
        ]
        for row, result in cases:
            with self.subTest(result=result):
                self.assertEqual(candidates.comparison(row, approved, attrs, names), result)

    def test_observation_and_approval_digests_fail_closed(self):
        self.approved.write_text("[]")
        with self.assertRaisesRegex(ValueError, "approved rows digest mismatch"):
            self.run_tree()
        self.approved.write_bytes(encode([self.demo_row]))
        (self.capture / "inputs" / "git-revision").write_text("1" * 40)
        with self.assertRaisesRegex(RuntimeError, "changed observation"):
            self.run_tree()
        self.assertFalse((self.root / "tree").exists())

    def upstream(self):
        upstream = {}
        for group in ("inputs", "hydra", "evidence"):
            capture = self.capture / group
            for line in (capture / "sources.jsonl").read_bytes().splitlines():
                item = json.loads(line)
                upstream[item["url"]] = (capture / item["file"]).read_bytes()
        return upstream

    def test_collector_capture_replays_and_reuses_cached_observations(self):
        upstream = self.upstream()
        destination = self.root / "collected"
        with collect.private_capture(destination), patch.object(
            collect.Transport, "get", side_effect=lambda url, _limit: upstream[url]
        ) as request:
            collect.initialize(destination, self.release)
            self.assertEqual(request.call_count, 6)
            collect.collect(destination, ["demo.x86_64-linux"], 2)
            self.assertEqual(request.call_count, 10)
            collect.initialize(destination, self.release)
            collect.collect(destination, ["demo.x86_64-linux"], 0)
            self.assertEqual(request.call_count, 10)
        output = self.root / "collected-candidates"
        candidates.run(destination, output, self.approved, self.approved_hash)
        self.assertEqual(json.loads((output / "metrics.json").read_bytes())["signed_rows"], 1)

    def test_collector_rechecks_unfinished_build_and_invalid_narinfo(self):
        self.narinfo(self.new, [])
        valid = self.upstream()
        upstream = valid.copy()
        demo_build = "https://hydra.nixos.org/build/91"
        new_build = "https://hydra.nixos.org/build/92"
        new_narinfo = f"https://cache.nixos.org/{'2' * 32}.narinfo"
        upstream[demo_build] = encode(dict(json.loads(valid[demo_build]), finished=0))
        upstream[new_narinfo] = valid[new_narinfo].replace(b"NarSize: 12", b"NarSize: 13")
        destination = self.root / "collected"
        jobs = ["demo.x86_64-linux", "new.x86_64-linux"]
        with collect.private_capture(destination), patch.object(
            collect.Transport, "get", side_effect=lambda url, _limit: upstream[url]
        ) as request:
            collect.initialize(destination, self.release)
            collect.collect(destination, jobs, 3)
            observed = candidates.Capture(destination / "hydra").records
            self.assertNotIn("builds/91.json", observed)
            self.assertNotIn(f"evaluation-jobs/{jobs[0]}", observed)
            self.assertIn("builds/92.json", observed)
            self.assertEqual(candidates.Capture(destination / "evidence").records, {})

            upstream.update(valid)
            collect.collect(destination, jobs, 3)
            requested = [call.args[0] for call in request.call_args_list]
            self.assertEqual(requested.count(demo_build), 2)
            self.assertEqual(requested.count(new_build), 1)
            self.assertEqual(requested.count(new_narinfo), 2)

        output = self.root / "collected-candidates"
        candidates.run(destination, output, self.approved, self.approved_hash)
        self.assertEqual(json.loads((output / "metrics.json").read_bytes())["signed_rows"], 2)


if __name__ == "__main__":
    unittest.main()
