"""Offline replay fixtures for a release, Hydra builds and signed narinfos."""

import base64
import contextlib
import errno
import hashlib
import io
import json
import lzma
import shutil
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

from catalog.discovery import acquire_updates, candidates, collect, daily_scan, discover, native_pages, native_plan, plan_jobs, release, scheduled
from catalog.discovery.capture import digest
from catalog.discovery.release import package_hint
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
        self.capture.mkdir(mode=0o700)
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

    def native_checkpoint(self):
        self.narinfo(self.new, [])
        manifest = (self.run_tree() / "manifest.json").read_bytes()
        workspace = self.root / "workspace"
        shutil.copytree(self.capture, workspace / self.release / "capture")
        (workspace / "baselines").mkdir()
        shutil.copy(self.approved, workspace / "baselines" / f"{self.approved_hash}.json")
        (self.root / "origin.json").write_bytes(encode({"run": 123}))
        result = dict(source=json.loads(manifest)["source"], approved=False,
                      candidate_manifest_sha256=digest(manifest), approval_sha256=self.approved_hash)
        return self.root / "checkpoint.json", result

    def test_scheduled_overflow_replays_names_under_the_current_approval(self):
        self.approved.write_bytes(encode([dict(self.demo_row, tool="old", attr="old")]))
        self.approved_hash = digest(self.approved.read_bytes())
        checkpoint, result = self.native_checkpoint()
        workspace = self.root / "workspace"
        workspace.chmod(0o700)
        queue = workspace / "native-queue.json"
        marker = workspace / f"current-{self.approved_hash}-all.json"
        marker.write_bytes(b"untouched")
        demo, new = "demo." + self.system, "new." + self.system
        report = self.root / "report"
        report.mkdir()
        (self.root / "tree").rename(report / "candidates")
        self.stack.enter_context(patch.dict(native_plan.BUDGET, jobs=1))
        self.stack.enter_context(patch.object(native_pages, "AUTO_PAGES", 1))
        baseline = self.stack.enter_context(patch.object(daily_scan, "reviewed_baseline",
                                                       return_value=(self.approved, self.approved_hash)))
        collect = self.stack.enter_context(patch.object(scheduled, "collect_pages",
                                                       return_value=(result, {demo, new})))
        scheduled.scan(self.root, None, native=True)
        raw = queue.read_bytes()
        self.assertEqual(json.loads(raw), dict(source=result["source"], jobs=[new]))
        self.assertEqual(json.loads(checkpoint.read_bytes())["files"]["workspace/native-queue.json"], digest(raw))
        collect.assert_called_once()
        collect.side_effect = AssertionError("must not collect while draining")

        with patch.object(native_plan, "approval_digest", return_value=self.approved_hash):
            queue.write_bytes(encode(dict(source=result["source"], jobs=[demo])))
            with self.assertRaisesRegex(ValueError, "native queue differs"):
                native_plan.prepare(self.root, self.root / "tampered", None)
            queue.write_bytes(raw)
            for directory, attr in [("first", "demo"), ("second", "new")]:
                if attr == "new":
                    shutil.rmtree(report)
                    scheduled.scan(self.root, None, native=True)
                    self.assertFalse(queue.exists())
                    self.assertEqual(json.loads(checkpoint.read_bytes())["signed_jobs"], [new])
                out = self.root / directory
                matrix = native_plan.prepare(self.root, out, None)
                self.assertEqual(len(matrix), 1)
                row, = json.loads((out / f"{self.system}-0.json").read_bytes())["records"]
                self.assertEqual(row["resolution"]["attr"], attr)

        # An approval change can make a queued name ineligible. The old
        # capture cannot confer a new pass or release a different pin.
        queue.write_bytes(raw)
        shutil.rmtree(report)
        self.approved.write_bytes(encode([pin("new", self.system, self.revision, self.new)]))
        baseline.return_value = self.approved, digest(self.approved.read_bytes())
        scheduled.scan(self.root, None, native=True)
        self.assertEqual(json.loads(checkpoint.read_bytes())["signed_jobs"], [])
        self.assertEqual(marker.read_bytes(), b"untouched")
        self.assertFalse(queue.exists())

        shutil.rmtree(report)
        queue.write_bytes(encode(dict(source=dict(result["source"], evaluation=99), jobs=[new])))
        with self.assertRaisesRegex(ValueError, "deferred native source"):
            scheduled.scan(self.root, None, native=True)

    def test_recovery_reoffers_rejected_jobs_under_fresh_approval(self):
        checkpoint, result = self.native_checkpoint()
        job = "new." + self.system
        checkpoint.write_bytes(encode(dict(result=result, signed_jobs=[job])))
        workspace = self.root / "workspace"
        workspace.chmod(0o700)
        self.approved.write_bytes(encode([dict(self.demo_row, tool="other", attr="other")]))
        current = digest(self.approved.read_bytes())
        self.assertNotEqual(current, self.approved_hash)
        path = workspace / "baselines" / f"{current}.json"
        shutil.copy(self.approved, path)
        with (
            patch.object(native_plan, "approval_digest", return_value=current),
            patch.object(scheduled, "approval_digest", return_value=current),
            patch.object(scheduled, "collect_pages", side_effect=AssertionError("must replay")),
            patch.object(daily_scan, "reviewed_baseline", return_value=(path, current)),
        ):
            with self.assertRaisesRegex(ValueError, "baseline has changed"):
                native_plan.prepare(self.root, self.root / "stale", None)
            scheduled.scan(self.root, None, native=True, recovering=True)
            replay = json.loads(checkpoint.read_bytes())
            self.assertEqual(replay["result"]["approval_sha256"], current)
            self.assertEqual(replay["signed_jobs"], [job])
            self.assertFalse((workspace / "native-queue.json").exists())
            matrix = native_plan.prepare(self.root, self.root / "fresh", None)
            self.assertEqual([worker["system"] for worker in matrix], [self.system])

    def test_paired_retry_keeps_one_origin_even_when_pages_differ(self):
        checkpoint, result = self.native_checkpoint()
        checkpoint.write_bytes(encode(dict(result=result, signed_jobs=["new." + self.system])))
        self.stack.enter_context(patch.object(native_plan, "approval_digest", return_value=self.approved_hash))
        with self.assertRaisesRegex(ValueError, "all platforms"):
            native_plan.prepare(self.root, self.root / "single", 0, retry_job="new.both")
        with self.assertRaisesRegex(ValueError, "page zero"):
            native_plan.prepare(self.root, self.root / "bad-page", 1, retry_job="new.both")
        original = native_pages.eligible_pages

        def split(tree, manifest, selected):
            _, _, linux = sorted(original(tree, manifest, selected))
            row, = linux[2][0]
            apple = dict(row, resolution=dict(row["resolution"], system="aarch64-darwin"))
            arm64 = dict(row, resolution=dict(row["resolution"], system="aarch64-linux"))
            other = dict(apple, resolution=dict(apple["resolution"], attr="first"))
            yield linux
            yield "aarch64-linux", 1, [[arm64]], dict(pages=1, oversized=[])
            yield "aarch64-darwin", 2, [[other], [apple]], dict(pages=2, oversized=[])

        out = self.root / "paired"
        with patch.object(native_pages, "eligible_pages", split):
            matrix = native_plan.prepare(self.root, out, 0, retry_job="new.both")
        self.assertEqual({w["system"]: w["page"] for w in matrix},
                         {self.system: 0, "aarch64-linux": 0, "aarch64-darwin": 1})
        self.assertEqual({w["system"]: w["runner"] for w in matrix},
                         {self.system: "ubuntu-latest", "aarch64-linux": "ubuntu-26.04-arm", "aarch64-darwin": "xcode-27"})
        for worker in matrix:
            work = json.loads((out / f"{worker['system']}-{worker['page']}.json").read_bytes())
            self.assertEqual(work["origin"], {"run": 123})
            self.assertEqual([r["resolution"]["attr"] for r in work["records"]], ["new"])

    def test_native_retry_isolates_exact_closure_after_selection_and_pagination(self):
        self.approved.write_bytes(encode([dict(self.demo_row, tool="old", attr="old")]))
        self.approved_hash = digest(self.approved.read_bytes())
        checkpoint, result = self.native_checkpoint()
        retry = "new." + self.system
        checkpoint.write_bytes(encode(dict(result=result, signed_jobs=["demo." + self.system, retry])))
        with patch.object(native_plan, "approval_digest", return_value=self.approved_hash):
            def prepare(name, page, job):
                output = self.root / name
                matrix = native_plan.prepare(self.root, output, page, retry_job=job)
                self.assertEqual(len(matrix), 1)
                return json.loads((output / f"{self.system}-{page}.json").read_bytes())

            full = prepare("full", 0, "")
            self.assertEqual(len(full["records"]), 2)
            isolated = prepare("retry", 0, retry)
            self.assertEqual(isolated["records"], [full["records"][1]])
            self.assertEqual(isolated["metadata"], {self.new: full["metadata"][self.new]})
            self.assertEqual(isolated["costs"]["jobs"], 1)
            with self.assertRaisesRegex(ValueError, "not found"):
                prepare("wrong-system", 0, "new.aarch64-darwin")
            with patch.dict(native_plan.BUDGET, jobs=1):
                with self.assertRaisesRegex(ValueError, "not found"):
                    prepare("wrong-page", 0, retry)
                self.assertEqual(prepare("second", 1, retry)["records"], isolated["records"])
            checkpoint.write_bytes(encode(dict(result=result, signed_jobs=["demo." + self.system])))
            with self.assertRaisesRegex(ValueError, "not found"):
                prepare("unselected", 0, retry)

    def test_native_plan_replays_against_current_review_and_selects_new_pins(self):
        checkpoint, result = self.native_checkpoint()
        checkpoint.write_bytes(encode(dict(result=result)))
        with patch.object(native_plan, "approval_digest", return_value=self.approved_hash):
            with self.assertRaisesRegex(ValueError, "all_rows"):
                native_plan.prepare(self.root, self.root / "legacy", None)
            checkpoint.write_bytes(encode(dict(result=result, signed_jobs=["demo." + self.system])))
            self.assertEqual(native_plan.prepare(self.root, self.root / "existing", None), [])
            checkpoint.write_bytes(encode(dict(result=result, signed_jobs=["new." + self.system])))
            output = self.root / "plans"
            matrix = native_plan.prepare(self.root, output, None)
            raw = (output / f"{self.system}-0.json").read_bytes()
            self.assertEqual(matrix, [dict(system=self.system, runner="ubuntu-latest", page=0, digest=digest(raw))])
            self.assertEqual(list(json.loads(raw)["metadata"]), [self.new])
            self.assertEqual(native_plan.prepare(self.root, self.root / "past", 1, all_rows=True), [])
            result["candidate_manifest_sha256"] = "0" * 64
            checkpoint.write_bytes(encode(dict(result=result)))
            with self.assertRaisesRegex(ValueError, "independent discovery replay"):
                native_plan.prepare(self.root, self.root / "stale", 0, all_rows=True)
        with patch.object(native_plan, "approval_digest", return_value="0" * 64):
            with self.assertRaisesRegex(ValueError, "baseline"):
                native_plan.prepare(self.root, self.root / "changed", 0, all_rows=True)

    def test_release_package_decoder_prunes_unused_metadata_without_skipping_validation(self):
        data = encode({"version": "2", "packages": {"example": {"outputName": "out", "meta": {
            "description": "unused", "homepage": "https://github.com/example/example",
            "changelog": "https://github.com/example/example/releases/tag/v1.2",
            "platforms": ["i686-linux", "x86_64-linux", "aarch64-darwin", {"arch": "arm64"}],
            "badPlatforms": ["x86_64-linux", "armv7l-linux"],
        }}}})
        with patch("catalog.discovery.release.subprocess.check_output", return_value=data):
            meta = candidates.packages(b"")["example"]["meta"]
        self.assertEqual(meta, dict(
            homepage="https://github.com/example/example", changelog="https://github.com/example/example/releases/tag/v1.2",
            platforms=["x86_64-linux", "aarch64-darwin"], badPlatforms=["x86_64-linux"],
        ))
        # Both names are legitimate attributes in the enclosing package map.
        package = {"name": "meta", "outputName": "out", "meta": {"available": True}}
        for sibling in ({}, "out"):
            collision = encode({"version": "2", "packages": {"outputName": sibling, "meta": package}})
            with patch("catalog.discovery.release.subprocess.check_output", return_value=collision):
                self.assertEqual(candidates.packages(b"")["meta"], package)
        duplicate = data.replace(b'"description": "unused"', b'"description": "unused", "description": "duplicate"')
        with patch("catalog.discovery.release.subprocess.check_output", return_value=duplicate):
            with self.assertRaisesRegex(ValueError, "duplicate metadata key"):
                candidates.packages(b"")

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

    def update_report(self, jobs, requests):
        source, _, _, _ = collect.release_inputs(self.capture / "inputs")
        old = "0" * 40
        return dict(approved=False, candidate_release=source, jobs_needed=jobs,
                    previous_manifests={old: ["0" * 64]}, evidence_needed=requests)

    def run_acquisition(self, report, *, jobs_limit=1, job_offset=0, github_requests=12):
        path = self.root / "report.json"
        raw = encode(report)
        path.write_bytes(raw)
        acquire_updates.acquire(path, digest(raw), self.capture, self.root / "upstream",
                                jobs_limit=jobs_limit, job_offset=job_offset, narinfos=0,
                                github_requests=github_requests)

    def advance_daily(self, name, *, jobs=2, receipts=None):
        source, _, _, _ = collect.release_inputs(self.capture / "inputs")
        progress = self.root / "daily-progress"
        progress.mkdir(mode=0o700, exist_ok=True)
        return daily_scan.advance(
            self.capture, progress, self.root / name, self.approved, self.approved_hash,
            source=source, shard=plan_jobs.bucket_for("new"), jobs=jobs, narinfos=0,
            checks=[(self.system, "a" * 64, "b" * 64)], receipts=receipts or {},
        )

    def test_current_release_follows_channel_only_between_verified_sweeps(self):
        workspace = self.root / "worker"
        release = workspace / self.release
        workspace.mkdir(mode=0o700)
        release.mkdir(mode=0o700)
        self.capture.rename(release / "capture")
        self.stack.enter_context(patch.object(daily_scan, "reviewed_baseline",
                                             return_value=(self.approved, self.approved_hash)))
        channel = self.stack.enter_context(patch.object(daily_scan.release_locations, "current_release",
                                                       return_value=self.release))
        revision = self.stack.enter_context(patch.object(daily_scan.release_locations, "revision_at",
                                                        return_value="0" * 40))

        def scan(name):
            return daily_scan.run("current", workspace, self.root / name, None, shard=plan_jobs.bucket_for("new"),
                                  jobs=2, narinfos=0, checks=[], receipts={})

        with self.assertRaisesRegex(ValueError, "channel revision differs"):
            scan("wrong")
        self.assertFalse(list(workspace.glob("current-*.json")))
        revision.return_value = self.revision
        prepared = daily_scan.run("current", workspace, self.root / "prepared", None,
                                  shard=plan_jobs.bucket_for("new"), jobs=2, narinfos=0, checks=[],
                                  receipts={}, defer_new=True)
        self.assertTrue(prepared["prepared"])
        self.assertFalse((self.root / "prepared").exists())
        self.assertEqual(len(list(workspace.glob("current-*.json"))), 1)
        with patch.object(daily_scan, "collect", side_effect=OSError("interrupted")):
            with self.assertRaisesRegex(OSError, "interrupted"):
                scan("first")
        workspace = shutil.copytree(workspace, self.root / "restored")
        channel.reset_mock()
        channel.side_effect = OSError("channel unavailable")
        marker = workspace / self.release / "capture" / ".generation"
        generation = marker.read_bytes()
        marker.write_bytes(b"0" * 32)
        with self.assertRaisesRegex(ValueError, "pinned sweep identity changed"):
            scan("changed")
        marker.write_bytes(generation)
        ledger = marker.parent / "inputs" / "sources.jsonl"
        original = ledger.read_bytes()
        ledger.write_bytes(original.replace(b"{", b"{ ", 1))
        with self.assertRaisesRegex(ValueError, "pinned sweep identity changed"):
            scan("changed-inputs")
        ledger.write_bytes(original)
        outcomes = {"new.aarch64-darwin": "http_404", "new.x86_64-linux": "http_404"}
        with patch.object(daily_scan, "collect", return_value=outcomes):
            self.assertTrue(scan("resumed")["complete"])
        channel.assert_not_called()
        with self.assertRaisesRegex(OSError, "channel unavailable"):
            scan("next")
        channel.assert_called_once_with()

    def test_optional_registry_failure_freezes_order_but_invalid_checkpoint_stops(self):
        root = self.root / "ordinary"
        root.mkdir()
        workspace = root / "workspace"
        upstream = self.upstream()
        warnings = io.StringIO()
        with (
            patch.object(daily_scan, "reviewed_baseline", return_value=(self.approved, self.approved_hash)),
            patch.object(daily_scan.release_locations, "current_release", return_value=self.release),
            patch.object(daily_scan.release_locations, "revision_at", return_value=self.revision),
            patch.object(collect.Transport, "get", side_effect=lambda url, limit: upstream[url]),
            patch("catalog.discovery.registry_hints.fetch", side_effect=TimeoutError("remote data")) as fetch,
            patch.object(daily_scan, "collect", return_value={}) as collect_page,
            patch.object(scheduled, "PAGES", 1),
            contextlib.redirect_stderr(warnings),
        ):
            with patch.object(daily_scan, "release_inputs", side_effect=ValueError("bad release")):
                with self.assertRaisesRegex(ValueError, "bad release"):
                    scheduled.scan(root, None, prioritize=True)
            fetch.assert_not_called()
            # As on a hosted preparation failure, discard the unpublished workspace.
            shutil.rmtree(workspace)
            scheduled.scan(root, None, prioritize=True)
            self.assertIn("using ordinary order for this sweep", warnings.getvalue())
            self.assertNotIn("remote data", warnings.getvalue())
            order, = (workspace / self.release).glob("order-*.json")
            raw = order.read_bytes()
            self.assertEqual(json.loads(raw)["anchors"], {})
            order.write_bytes(raw + b" ")
            with self.assertRaisesRegex(ValueError, "pinned discovery order changed"):
                scheduled.scan(root, None, prioritize=True)
            collect_page.assert_not_called()
            order.write_bytes(raw)
            fetch.side_effect = AssertionError("resume fetched hints again")
            scheduled.scan(root, None, prioritize=True)
            collect_page.assert_called_once()
            fetch.assert_called_once_with()
            self.assertEqual(order.read_bytes(), raw)

    def test_scheduled_finished_failure_retries_and_replays_signed_job(self):
        self.check_scheduled_retry(initial=dict(buildstatus=1), recover=True)

    def test_scheduled_finished_failure_stops_after_second_attempt(self):
        self.check_scheduled_retry(initial=dict(buildstatus=1), recover=False)

    def test_scheduled_unfinished_build_keeps_backoff(self):
        self.check_scheduled_retry(initial=dict(finished=0), recover=True, delayed=True)

    def test_noninteger_failure_keeps_delayed_retry(self):
        self.check_scheduled_retry(initial=dict(buildstatus=True), recover=True, delayed=True)

    def test_scheduled_last_page_retains_exact_retry(self):
        self.check_scheduled_retry(initial=dict(buildstatus=1), recover=True, last_page=True)

    def check_scheduled_retry(self, initial, recover, delayed=False, last_page=False):
        self.narinfo(self.new, [])
        upstream = self.upstream()
        build = "https://hydra.nixos.org/build/92"
        job = "new." + self.system
        attempts = []

        def request(url, limit):
            if url == build:
                attempts.append(url)
                if not recover or len(attempts) == 1:
                    return encode(dict(json.loads(upstream[url]), **initial))
            if url.endswith(".aarch64-darwin"):
                raise collect.Missing("http_404")
            return upstream[url]

        root = self.root / "scheduled"
        root.mkdir()
        checkpoint = root / "checkpoint.json"
        with (
            patch("catalog.discovery.registry_hints.fetch", return_value={}) as fetch,
            patch.object(daily_scan, "reviewed_baseline", return_value=(self.approved, self.approved_hash)),
            patch.object(daily_scan.release_locations, "current_release", return_value=self.release) as channel,
            patch.object(daily_scan.release_locations, "revision_at", return_value=self.revision),
            patch.object(collect.Transport, "get", side_effect=request),
        ):
            scheduled.scan(root, None, native=True, prioritize=True)
            prepared = json.loads(checkpoint.read_bytes())
            self.assertTrue(prepared["result"]["prepared"])
            workspace = root / "workspace"
            pin = json.loads(next(workspace.glob("current-*.json")).read_bytes())
            name = f"workspace/{self.release}/order-{pin['order_sha256']}.json"
            self.assertEqual(prepared["files"][name], pin["order_sha256"])
            with patch.object(scheduled, "PAGES", 1 if last_page else 3):
                scheduled.scan(root, None, native=True, prioritize=True)
            if delayed or last_page:
                saved = json.loads(checkpoint.read_bytes())
                self.assertEqual(saved["result"]["retry_jobs"], [job])
                self.assertEqual(saved["signed_jobs"], [])
                self.assertEqual(len(attempts), 1)
                shutil.rmtree(root / "report")
                scheduled.scan(root, None, native=True, prioritize=True)
            self.assertEqual(len(attempts), 2)
            channel.assert_called_once_with()
            fetch.assert_called_once_with()
        final = json.loads(checkpoint.read_bytes())
        self.assertEqual(final["files"], scheduled.inventory(root))
        self.assertTrue(final["result"]["complete"])
        self.assertEqual(final["result"]["pending_jobs"], [])
        self.assertEqual(final["signed_jobs"], [job] if recover else [])
        self.assertEqual(final["result"]["attempted"], {job: "signed_closure" if recover else "finished_build_failure"})

    def test_scheduled_baseline_changes_keep_order_but_rebuild_proof(self):
        workspace = self.root / "worker"
        release = workspace / self.release
        workspace.mkdir(mode=0o700)
        release.mkdir(mode=0o700)
        self.capture.rename(release / "capture")
        baseline = self.stack.enter_context(patch.object(daily_scan, "reviewed_baseline"))
        channel = self.stack.enter_context(patch.object(daily_scan.release_locations, "current_release",
                                                       return_value=self.release))
        self.stack.enter_context(patch.object(daily_scan.release_locations, "revision_at", return_value=self.revision))
        collect_page = self.stack.enter_context(patch.object(daily_scan, "collect"))

        self.stack.enter_context(patch("catalog.discovery.registry_hints.fetch", side_effect=AssertionError))

        def scan(name):
            # Distinct verified bytes with the same eligible jobs.
            path = self.root / f"{name}.json"
            data = self.approved.read_bytes() + b" " * len(name)
            path.write_bytes(data)
            baseline.return_value = path, digest(data)
            result = daily_scan.run("current", workspace, self.root / name, None, shard=None,
                                    jobs=1, narinfos=0, checks=[], receipts={}, defer_new=True, follow_pin=True,
                                    prioritize=name != "a")
            self.assertEqual(result["approval_sha256"], digest(data))
            if not result.get("prepared"):
                manifest = (self.root / name / "candidates/manifest.json").read_bytes()
                self.assertEqual(digest(manifest), result["candidate_manifest_sha256"])
                self.assertEqual(json.loads(manifest)["inputs"]["approved_sha256"], digest(data))
            return result

        self.assertTrue(scan("a")["prepared"])
        channel.side_effect = OSError("channel moved")
        pin, = workspace.glob("current-*-all.json")
        duplicate = workspace / f"current-{'0' * 64}-all.json"
        shutil.copy(pin, duplicate)
        with self.assertRaisesRegex(ValueError, "ambiguous scheduled"):
            scan("ambiguous")
        duplicate.unlink()
        marker = release / "capture" / ".generation"
        generation = marker.read_bytes()
        marker.write_bytes(b"0" * 32)
        with self.assertRaisesRegex(ValueError, "pinned sweep identity changed"):
            scan("changed")
        marker.write_bytes(generation)
        collect_page.assert_not_called()
        darwin, linux = "new.aarch64-darwin", "new.x86_64-linux"
        collect_page.return_value = {darwin: "http_404"}
        self.assertEqual(scan("bb")["held"], 1)
        journal, = release.glob("scan-*/state.json")
        state = json.loads(journal.read_bytes())
        cursor = state["after"]
        state["after"] = cursor.replace(state["approval_sha256"], "0" * 64)
        journal.write_bytes(encode(state))
        with self.assertRaisesRegex(ValueError, "different release or approval"):
            scan("tamper")
        state["after"] = cursor
        journal.write_bytes(encode(state))
        collect_page.return_value = {linux: "request_budget_cache.nixos.org"}
        blocked = scan("ccc")
        self.assertEqual(blocked["pending_jobs"], [linux])
        self.assertEqual(blocked["held"], 0)
        collect_page.return_value = {linux: "http_503"}
        self.assertEqual(scan("dddd")["retry_jobs"], [linux])
        collect_page.return_value = {"demo.aarch64-darwin": "http_404"}
        last = scan("eeeee")
        self.assertTrue(last["complete"])
        self.assertTrue(last["start_after"])
        saved, = release.glob(f"scan-{last['approval_sha256']}-all-*/state.json")
        cursor = json.loads(saved.read_bytes())
        self.assertFalse(cursor["complete"])
        self.assertIsNone(cursor["after"])
        self.assertNotIn("start_after", cursor)
        self.assertEqual(last["retry_jobs"], [])
        self.assertEqual([call.args[1] for call in collect_page.call_args_list],
                         [[darwin], [linux], [linux], ["demo.aarch64-darwin"]])
        self.assertEqual(channel.call_count, 1)
        with self.assertRaisesRegex(OSError, "channel moved"):
            scan("ffffff")
        channel.side_effect = None
        self.assertTrue(scan("ggggg")["prepared"])
        collect_page.return_value = {darwin: "http_404"}
        self.assertFalse(scan("hhhhh")["complete"])
        self.assertEqual(collect_page.call_args.args[1], [darwin])

    def test_daily_checkpoint_resumes_exact_jobs_after_interruption(self):
        self.narinfo(self.new, [])
        with patch.object(daily_scan, "collect", side_effect=OSError("interrupted")):
            with self.assertRaisesRegex(OSError, "interrupted"):
                self.advance_daily("attempt")
        journal = self.root / "daily-progress" / "state.json"
        checkpoint = candidates.decode(journal.read_bytes())
        self.assertEqual(checkpoint["pending"]["jobs"], ["new.aarch64-darwin"])
        self.assertEqual(checkpoint["pending"]["retries"], [])

        with patch.object(collect.Transport, "get", side_effect=candidates.Missing("http_404")) as fetch:
            summary = self.advance_daily("retry")
        fetch.assert_called_once()
        self.assertEqual(summary["attempted"], {"new.aarch64-darwin": "http_404"})
        self.assertTrue(summary["complete"])
        self.assertFalse(summary["approved"])
        native_name = "native-x86_64-linux.json"
        plan = candidates.decode((self.root / "retry" / native_name).read_bytes())
        job = plan["batches"][0][0]
        self.assertEqual(job["resolution"]["tool"], "new")
        self.assertEqual(plan["remaining_jobs"], 0)
        obj, = job["closure"].values()
        self.assertEqual(plan["closure"], dict(objects=1, archive_bytes=obj["file_bytes"], nar_bytes=obj["nar_bytes"]))
        failing = self.root / "failure.json"
        passing = self.root / "success.json"
        expired = self.root / "expired.json"
        for path, passed, expiry in ((failing, False, 4_000_000_000), (passing, True, 4_000_000_000), (expired, False, 1)):
            path.write_bytes(encode([dict(test_sha256=job["test_sha256"], expires_at=expiry, passed=passed)]))
        sources = [(path, digest(path.read_bytes())) for path in (passing, failing, expired)]
        with patch.object(collect.Transport, "get") as fetch:
            summary = self.advance_daily("finished", receipts={self.system: sources})
        fetch.assert_not_called()
        self.assertFalse(summary["attempted"])
        plan = candidates.decode((self.root / "finished" / native_name).read_bytes())
        self.assertEqual(plan["batches"], [])
        self.assertEqual(plan["held_receipts"], 1)
        self.assertEqual(plan["reused_passing_receipts"], 0)
        self.advance_daily("reuse", receipts={self.system: [sources[0], sources[2]]})
        plan = candidates.decode((self.root / "reuse" / native_name).read_bytes())
        self.assertEqual(plan["batches"], [])
        self.assertEqual(plan["held_receipts"], 0)
        self.assertEqual(plan["reused_passing_receipts"], 1)
        with self.assertRaisesRegex(ValueError, "digest mismatch"):
            self.advance_daily("unverified", receipts={self.system: [(passing, "0" * 64)]})

    def test_a_saved_job_that_became_ineligible_is_dropped_alone(self):
        darwin, linux = "new.aarch64-darwin", "new.x86_64-linux"
        with patch.object(daily_scan, "collect", side_effect=OSError("interrupted")), self.assertRaises(OSError):
            self.advance_daily("interrupted")
        journal = self.root / "daily-progress" / "state.json"
        self.assertEqual(candidates.decode(journal.read_bytes())["pending"]["jobs"], [darwin, linux])
        with (patch.dict(release.HELD, new="another project"),
              patch.object(collect.Transport, "get", side_effect=candidates.Missing("http_404")) as fetch):
            # The rest of the batch still gets its turn.
            results = collect.collect(self.capture, [linux, "demo.aarch64-darwin"], 2)
            self.assertEqual(results, {linux: "held_name", "demo.aarch64-darwin": "http_404"})
            fetch.assert_called_once()
            summary = self.advance_daily("resumed")
            fetch.assert_called_once()
            self.assertEqual(summary["attempted"], {darwin: "held_name", linux: "held_name"})
            self.assertEqual((summary["pending_jobs"], summary["held"], summary["complete"]), ([], 2, True))
            self.assertFalse(self.advance_daily("later")["attempted"])

    def test_daily_retry_budget_preserves_unattempted_jobs(self):
        darwin, linux = "new.aarch64-darwin", "new.x86_64-linux"
        budget = "request_budget_cache.nixos.org"
        outcomes = [
            {darwin: "http_503", linux: budget},
            {darwin: budget, linux: budget},
            {darwin: "http_503", linux: "http_503"},
            {linux: "signed_closure"},
        ]
        with patch.object(daily_scan, "collect", side_effect=outcomes) as collect_batch:
            for step in ("first", "second"):
                summary = self.advance_daily(step)
                self.assertEqual(summary["pending_jobs"], [darwin, linux])
                self.assertEqual(summary["retry_jobs"], [darwin])
                self.assertEqual(summary["held"], 0)
                self.assertFalse(summary["complete"])
            third = self.advance_daily("third")
            self.assertEqual(third["pending_jobs"], [linux])
            self.assertEqual(third["retry_jobs"], [linux])
            self.assertEqual(third["held"], 1)
            self.assertFalse(third["complete"])
            fourth = self.advance_daily("fourth")
        self.assertEqual([call.args[1] for call in collect_batch.call_args_list], [[darwin, linux]] * 3 + [[linux]])
        self.assertTrue(fourth["complete"])
        self.assertEqual(fourth["held"], 1)

    def test_daily_scan_clears_holds_when_later_observations_repair_a_closure(self):
        darwin, linux = "new.aarch64-darwin", "new.x86_64-linux"
        with patch.object(daily_scan, "collect", return_value={darwin: "http_404", linux: "http_404"}):
            self.assertEqual(self.advance_daily("held")["held"], 2)
        self.narinfo(self.new, [self.dependency])
        with patch.object(daily_scan, "collect") as collect_batch:
            with patch.object(daily_scan, "sync_snapshot", side_effect=OSError("sync failed")):
                with self.assertRaisesRegex(OSError, "sync failed"):
                    self.advance_daily("interrupted-repair")
            state = candidates.decode((self.root / "daily-progress" / "state.json").read_bytes())
            self.assertEqual(len(state["held"]), 2)
            result = self.advance_daily("repaired")
        collect_batch.assert_not_called()
        self.assertTrue(result["complete"])
        self.assertEqual(result["held"], 1)
        self.assertEqual(result["repaired"], [linux])
        state = candidates.decode((self.root / "daily-progress" / "state.json").read_bytes())
        self.assertEqual(state["held"], {darwin: "http_404"})

    def test_daily_scan_replays_recorded_retry_if_output_ancestry_sync_fails(self):
        sync = daily_scan.sync_directory
        ancestor = self.root / "new-parent"
        (ancestor / "output").mkdir(parents=True)

        def unavailable(path):
            if path == ancestor:
                raise OSError("output ancestry sync failed")
            sync(path)

        outcomes = {"new.aarch64-darwin": "http_503", "new.x86_64-linux": "http_503"}
        with patch.object(daily_scan, "collect", return_value=outcomes) as collect_batch:
            self.assertEqual(self.advance_daily("first-attempt")["retry_jobs"], list(outcomes))
            with patch.object(daily_scan, "sync_directory", side_effect=unavailable):
                with self.assertRaisesRegex(OSError, "output ancestry sync failed"):
                    self.advance_daily("new-parent/output/interrupted-sync")
            state = candidates.decode((self.root / "daily-progress" / "state.json").read_bytes())
            self.assertFalse(state["complete"])
            self.assertEqual(state["pending"]["attempted"], outcomes)
            result = self.advance_daily("new-parent/output/finished-sync", jobs=1)
        self.assertEqual(collect_batch.call_count, 2)
        self.assertEqual(result["attempted"], outcomes)
        self.assertEqual(result["held"], 2)
        self.assertTrue(result["complete"])

    def test_daily_scan_retains_complete_output_when_an_ancestor_denies_sync(self):
        self.check_retained_output(shared=True)

    def test_daily_scan_retains_complete_output_without_hard_links(self):
        with patch.object(daily_scan.os, "link", side_effect=OSError(errno.ENOTSUP, "unsupported")):
            self.check_retained_output(shared=False)

    def check_retained_output(self, shared):
        ancestor = self.root / "traverse-only"
        ancestor.mkdir(mode=0o300)
        self.addCleanup(ancestor.chmod, 0o700)
        sync = daily_scan.sync_directory
        document = daily_scan.document

        def denied(path):
            if path == ancestor:
                raise PermissionError("ancestor is traverse-only")
            sync(path)

        def interrupted(path, value):
            if path.name == "state.json" and value["complete"]:
                raise OSError("checkpoint commit interrupted")
            document(path, value)

        outcomes = [{"new.aarch64-darwin": "http_404"}, {"new.x86_64-linux": "http_404"}]
        with patch.object(daily_scan, "sync_directory", side_effect=denied), patch.object(
            daily_scan, "collect", side_effect=outcomes,
        ) as collect_batch:
            first = self.advance_daily("traverse-only/first", jobs=1)
            with patch.object(daily_scan, "document", side_effect=interrupted):
                with self.assertRaisesRegex(OSError, "checkpoint commit interrupted"):
                    self.advance_daily("traverse-only/interrupted")
            saved = candidates.decode((ancestor / "interrupted" / "result.json").read_bytes())
            result = self.advance_daily("traverse-only/report")
            completed = self.advance_daily("traverse-only/completed")
        self.assertEqual(collect_batch.call_count, 2)
        self.assertTrue(result["complete"])
        self.assertEqual(saved, result)
        self.assertNotIn("retained_output", completed)
        public = ancestor / "report"
        retained = Path(result["retained_output"])
        earlier = Path(first["retained_output"])
        self.assertNotEqual(retained, earlier)
        self.assertEqual((retained / "candidates/inventory.json").samefile(earlier / "candidates/inventory.json"), shared)
        self.assertEqual(set(retained.parent.glob("output-*")), {earlier, retained})
        self.assertEqual(retained.parent, self.root / "daily-progress")
        files = {path.relative_to(public): path.read_bytes() for path in public.rglob("*") if path.is_file()}
        retained_files = {path.relative_to(retained): path.read_bytes() for path in retained.rglob("*") if path.is_file()}
        self.assertEqual(files, retained_files)
        self.assertIn(Path("native-x86_64-linux.json"), files)
        self.assertIn(Path("candidates/manifest.json"), files)
        self.assertEqual(candidates.decode(files[Path("result.json")]), result)

    def test_recreated_capture_gets_its_own_daily_progress(self):
        generation = daily_scan.capture_generation(self.capture)
        self.assertEqual(daily_scan.capture_generation(self.capture), generation)
        fresh = self.root / "recreated"
        fresh.mkdir(mode=0o700)
        self.assertNotEqual(daily_scan.capture_generation(fresh), generation)

    def test_acquires_update_evidence_with_a_resumable_budget(self):
        old = "0" * 40
        pair = f"{old}...{self.revision}"
        ancestry = f"ancestry/{pair}.json"
        latest = "releases/tags/tags/latest.json"
        origin = "https://api.github.com/repos"
        requests = {
            ancestry: f"{origin}/NixOS/nixpkgs/compare/{pair}?page=2&per_page=1",
            latest: f"{origin}/tags/tags/releases/latest",
        }
        report = self.update_report([], requests)

        def response(document):
            data = encode(document)
            stream = io.BytesIO(data)
            stream.status, stream.length = 200, len(data)
            return stream

        with patch.object(collect.http.client, "HTTPSConnection") as connect, patch.object(collect.time, "sleep"):
            fetch = connect.return_value.getresponse
            fetch.side_effect = [
                response(dict(status="ahead", base_commit={"sha": old}, merge_base_commit={"sha": old})),
                response(dict(tag_name="v2", draft=False, prerelease=False)),
                response(dict(tag_name="v2", draft=False, prerelease=False, published_at="2026-01-01T00:00:00Z")),
            ]
            self.run_acquisition(report, github_requests=1)
            capture = self.root / "upstream"
            first = candidates.Capture(capture, required=True)
            self.assertEqual(list(first.records), [ancestry])
            self.run_acquisition(report, github_requests=1)
            self.assertEqual(candidates.Capture(capture, required=True).ledger, first.ledger)
            self.run_acquisition(report, github_requests=1)
            verified = candidates.Capture(capture, required=True)
            self.assertEqual(list(verified.records), [ancestry, latest])
            self.run_acquisition(report, github_requests=1)
            self.run_acquisition(self.update_report([], {}))
            self.assertEqual(candidates.Capture(capture, required=True).ledger, verified.ledger)
            self.assertEqual(connect.call_count, 3)

    def test_acquisition_binds_job_batches_to_the_report_release(self):
        jobs = [f"{attr}.{self.system}" for attr in ("new", "demo")]
        report = self.update_report(jobs, {})
        other = dict(report, candidate_release=dict(report["candidate_release"], evaluation=9))
        with patch.object(collect.Transport, "get") as fetch:
            with self.assertRaisesRegex(ValueError, "update report does not match release capture"):
                self.run_acquisition(other, job_offset=1)
            self.run_acquisition(report, job_offset=1)
        fetch.assert_not_called()
        self.assertFalse((self.root / "upstream").exists())

    def test_job_offset_retries_a_job_that_exhausted_the_cache_budget(self):
        demo, new = (f"{attr}.{self.system}" for attr in ("demo", "new"))
        report = self.update_report([demo, new], {})
        with contextlib.redirect_stdout(io.StringIO()) as output:
            self.run_acquisition(report, jobs_limit=2)
        summary = json.loads(output.getvalue().splitlines()[-1])
        self.assertEqual(summary["incomplete_jobs"], [new])
        self.assertEqual(summary["next_job_offset"], 1)
        self.narinfo(self.new, [])
        with contextlib.redirect_stdout(io.StringIO()) as output:
            self.run_acquisition(report, job_offset=summary["next_job_offset"])
        summary = json.loads(output.getvalue().splitlines()[-1])
        self.assertEqual(summary["incomplete_jobs"], [])
        self.assertEqual(summary["next_job_offset"], 2)

    def test_acquisition_rejects_unbound_and_unexpected_requests(self):
        old = "0" * 40
        pair = f"{old}...{'a' * 40}"
        ancestry = f"ancestry/{pair}.json"
        url = f"https://api.github.com/repos/NixOS/nixpkgs/compare/{pair}?page=2&per_page=1"
        report = self.update_report([], {ancestry: url})
        with self.assertRaisesRegex(ValueError, "ancestry request does not match release comparison"):
            self.run_acquisition(report)
        report["evidence_needed"] = {"unrelated.json": "https://api.github.com/repos/example/demo/releases/latest"}
        with self.assertRaisesRegex(ValueError, "invalid upstream evidence request"):
            self.run_acquisition(report)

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

    def test_failed_build_with_another_name_is_not_retried(self):
        hint = dict(attr="demo", version="1.2", name="demo-1.2", output="out", paths=[self.demo])
        build = dict(job="demo." + self.system, system=self.system, project="nixpkgs", jobset="unstable",
                     id=92, jobsetevals=[8], finished=1, buildstatus=1, nixname="other-1.2", buildoutputs={})
        source = {"revision": self.revision, "evaluation": 8}
        with self.assertRaisesRegex(ValueError, "^wrong_build_name$") as caught:
            candidates.resolve(hint, self.system, build, source, {92})
        self.assertNotIsInstance(caught.exception, candidates.FailedBuild)
        build["nixname"] = hint["name"]
        with self.assertRaisesRegex(candidates.FailedBuild, "^unsuccessful_build$"):
            candidates.resolve(hint, self.system, build, source, {92})
        # An unfinished build keeps its delayed retry whatever its name.
        build.update(finished=0, nixname="other-1.2")
        with self.assertRaisesRegex(ValueError, "^unsuccessful_build$") as caught:
            candidates.resolve(hint, self.system, build, source, {92})
        self.assertNotIsInstance(caught.exception, candidates.FailedBuild)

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


class PackageHints(unittest.TestCase):
    @staticmethod
    def hint(attr, *, pname=None, name=None, program=None, output="out"):
        name = name or attr
        stored = f"{name}-1.2" + ("" if output == "out" else f"-{output}")
        return package_hint(attr, dict(
            system="x86_64-linux", pname=pname or attr, name=f"{name}-1.2", version="1.2",
            outputs={"out": None, output: None}, outputName=output, meta=dict(
                broken=False, insecure=False, unfree=False, unsupported=False, available=True,
                mainProgram=program or attr, platforms=["x86_64-linux", "aarch64-darwin"], outputsToInstall=[output],
            ),
        ), {stored: {"/nix/store/" + "1" * 32 + "-" + stored}})

    def test_a_different_package_name_needs_its_own_entry(self):
        hint = self.hint("shellcheck", pname="ShellCheck", output="bin")
        self.assertEqual((hint["name"], hint["output"], hint["program"]), ("shellcheck-1.2", "bin", "shellcheck"))
        for attr, pname, name in (
            ("shellcheck", "SHELLCHECK", None), ("shellcheck", "ShellCheck", "ShellCheck"),
            ("shellcheck", "ShellCheck", "other"), ("other", "Other", None), ("other", "ShellCheck", "shellcheck"),
        ):
            with self.subTest(attr=attr, pname=pname, name=name), self.assertRaisesRegex(ValueError, "name_mismatch"):
                self.hint(attr, pname=pname, name=name)

    def test_the_synthesizer_helm_is_held(self):
        # Its program is helm too, so every other check would accept it.
        with self.assertRaisesRegex(ValueError, "held_name"):
            self.hint("helm")
        self.assertEqual(self.hint("kubernetes-helm", program="helm")["program"], "helm")


if __name__ == "__main__":
    unittest.main()
