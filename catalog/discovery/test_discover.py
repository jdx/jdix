"""Offline fixtures for discovery. Run with unittest discover -s catalog/discovery."""

import contextlib
import io
import json
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

if __package__:
    from . import discover as d
else:
    import discover as d


OLD = "a" * 40
NEW = "b" * 40


def output(digit, name):
    return "/nix/store/" + digit * 32 + "-" + name


def release(tag, year):
    return dict(tag_name=tag, draft=False, prerelease=False, published_at=f"{year}-01-01T00:00:00Z")


class Discovery(unittest.TestCase):
    def setUp(self):
        stack = contextlib.ExitStack()
        self.addCleanup(stack.close)
        self.key = Ed25519PrivateKey.generate()
        self.old = dict(
            tool="jq",
            version="1.8.2",
            attr="jq",
            system="x86_64-linux",
            output="bin",
            flake=dict(d.NIXPKGS, rev=OLD),
            store_path=output("0", "jq-1.8.2-bin"),
        )
        self.build = dict(
            id=91,
            job="jq.x86_64-linux",
            jobset="unstable",
            project="nixpkgs",
            system=self.old["system"],
            finished=1,
            buildstatus=0,
            jobsetevals=[42, 43],
        )
        self.source = dict(type="git", uri="https://github.com/NixOS/nixpkgs.git", revision=NEW)
        self.evaluation = dict(id=43, builds=[91], jobsetevalinputs={"nixpkgs": self.source})
        self.compare = dict(status="ahead", base_commit={"sha": OLD}, merge_base_commit={"sha": OLD})
        self.responses = {
            (d.HYDRA, "/job/nixpkgs/unstable/jq.x86_64-linux/latest"): 91,
            (d.HYDRA, "/build/91"): self.build,
            (d.HYDRA, "/eval/43"): self.evaluation,
            (d.GITHUB, "/repos/jqlang/jq/releases/tags/jq-1.8.2"): release("jq-1.8.2", 2025),
            (
                d.GITHUB,
                f"/repos/NixOS/nixpkgs/compare/{OLD}...{NEW}?page=2&per_page=1",
            ): self.compare,
        }
        self.dep = output("3", "dep")
        self.cache(self.old["store_path"])
        self.cache(self.dep)
        self.offer("1.10.0")
        stack.enter_context(patch.object(d, "CACHE_KEY", self.key.public_key()))
        self.fetch = stack.enter_context(
            patch.object(
                d, "fetch", side_effect=lambda host, path, *args: self.responses[host, path]
            )
        )
        stack.enter_context(contextlib.redirect_stderr(io.StringIO()))

    def cache(self, path, refs=()):
        digest = "sha256:" + "0" * 52
        msg = ";".join(["1", path, digest, "12", ",".join(sorted(refs))])
        sig = d.base64.b64encode(self.key.sign(msg.encode())).decode()
        key = ("cache.nixos.org", f"/{d.STORE.fullmatch(path)[1]}.narinfo")
        self.responses[key] = (
            f"StorePath: {path}\nNarHash: {digest}\nNarSize: 12\n"
            f"References: {' '.join(p.split('/')[-1] for p in refs)}\n"
            f"FileHash: {digest}\nFileSize: 9\nCompression: zstd\nURL: nar/{'0' * 52}.nar.zst\n"
            f"Sig: cache.nixos.org-1:{sig}\n"
        )
        return key

    def offer(self, version, year=2026):
        self.new = output("1", f"jq-{version}-bin")
        self.build.update(nixname=f"jq-{version}", buildoutputs={"bin": {"path": self.new}})
        self.responses[d.GITHUB, "/repos/jqlang/jq/releases/latest"] = release(
            "jq-" + version, year
        )
        self.cache(self.new, [self.dep, self.new])

    def test_cli_preserves_order_and_format(self):
        mac = dict(self.old, system="aarch64-darwin", store_path=output("2", "jq-1.8.2-bin"))
        self.cache(mac["store_path"])
        job = "jq.aarch64-darwin"
        self.responses[d.HYDRA, f"/job/nixpkgs/unstable/{job}/latest"] = 92
        self.responses[d.HYDRA, "/build/92"] = dict(
            self.build,
            id=92,
            system=mac["system"],
            job=job,
            nixname="jq-1.8.2",
            buildoutputs={"bin": {"path": mac["store_path"]}},
            jobsetevals=[43, 44],
        )
        self.evaluation["builds"].append(92)
        expected = [
            mac,
            self.old,
            dict(preferred=dict(self.old, version="1.10.0", store_path=self.new, flake=dict(d.NIXPKGS, rev=NEW))),
        ]
        with tempfile.TemporaryDirectory() as tmp:
            approved, out = Path(tmp) / "approved", Path(tmp) / "out"
            approved.write_text(json.dumps([mac, self.old]))
            d.propose(approved, out)
            self.assertEqual(out.read_text(), json.dumps(expected, indent=2) + "\n")
            self.assertEqual(json.loads(approved.read_text()), [mac, self.old])

    def test_no_rebuild_churn_or_release_rollback(self):
        self.offer("1.8.2")
        self.assertEqual(d.discover([self.old]), [self.old])
        self.offer("1.7.1", 2024)
        self.assertEqual(d.discover([self.old]), [self.old])
        self.offer("1.9.0")
        self.responses[d.GITHUB, "/repos/jqlang/jq/releases/latest"]["tag_name"] = "jq-1.10.0"
        self.assertEqual(d.discover([self.old]), [self.old])

    def test_preferred_pin_keeps_advancing_without_losing_history(self):
        first = d.discover([self.old])
        active = first[-1]["preferred"]
        self.assertEqual(first, [self.old, dict(preferred=active)])
        self.assertEqual(d.discover(first), first)
        self.responses[d.GITHUB, "/repos/jqlang/jq/releases/tags/jq-1.10.0"] = release("jq-1.10.0", 2026)
        self.offer("1.11.0", year=2027)
        self.new = output("5", "jq-1.11.0-bin")
        self.build["buildoutputs"]["bin"]["path"] = self.new
        self.cache(active["store_path"])
        self.cache(self.new)
        self.source["revision"] = "c" * 40
        self.responses[d.GITHUB, f"/repos/NixOS/nixpkgs/compare/{NEW}...{'c' * 40}?page=2&per_page=1"] = dict(
            status="ahead", base_commit={"sha": NEW}, merge_base_commit={"sha": NEW}
        )
        second = d.discover(first)
        self.assertEqual(second[:2], [self.old, active])
        self.assertEqual(second[2]["preferred"]["version"], "1.11.0")
        self.offer("1.8.2", year=2028)
        self.assertEqual(d.discover(second), second)

    def test_unavailable_failed_or_disjoint_job_does_not_block_other_updates(self):
        mac = dict(self.old, system="aarch64-darwin", store_path=output("2", "jq-1.8.2-bin"))
        # No cache metadata for the unchanged Mac pin.
        job = "jq.aarch64-darwin"
        self.responses[d.HYDRA, f"/job/nixpkgs/unstable/{job}/latest"] = 92
        for change in (None, dict(buildstatus=1), dict(jobsetevals=[41, 41, 41])):
            with self.subTest(change=change):
                if change:
                    self.responses[d.HYDRA, "/build/92"] = dict(
                        self.build, id=92, system=mac["system"], job=job, **change,
                    )
                proposed = d.discover([mac, self.old])
                self.assertEqual(proposed[:2], [mac, self.old])
                self.assertEqual(len(proposed), 3)
                self.assertEqual(proposed[2]["preferred"]["system"], self.old["system"])

    def test_inconsistent_member_or_incomplete_closure_holds_only_that_update(self):
        mac = dict(self.old, system="aarch64-darwin", store_path=output("2", "jq-1.8.2-bin"))
        job = "jq.aarch64-darwin"
        root = output("4", "jq-1.10.0-bin")
        self.responses[d.HYDRA, f"/job/nixpkgs/unstable/{job}/latest"] = 92
        self.responses[d.HYDRA, "/build/92"] = dict(
            self.build, id=92, system=mac["system"], job=job, buildoutputs={"bin": {"path": root}}
        )
        rows = [dict(preferred=mac), self.old]
        expected = [rows[0], *d.discover([self.old])]
        self.cache(root)
        self.assertEqual(d.discover(rows), expected)
        self.evaluation["builds"].append(92)
        self.cache(root, [output("5", "missing")])
        self.assertEqual(d.discover(rows), expected)
        paths = [f"/nix/store/{i:032d}-dep" for i in range(16, 271)]
        for path in paths:
            self.cache(path)
        self.cache(root, paths)
        self.fetch.reset_mock()
        self.assertEqual(d.discover(rows), expected)
        self.assertEqual(sum(args[0] == "cache.nixos.org" for args, _ in self.fetch.call_args_list), 256)

    def test_shared_unverified_dependency_disqualifies_both_roots(self):
        other = output("5", "other")
        self.cache(other, [self.dep])
        key = self.cache(self.dep)
        del self.responses[key]
        with self.assertRaisesRegex(ValueError, "unverified cache dependency"):
            d.verified_roots([self.new, other])
        self.assertEqual(sum(args[:2] == key for args, _ in self.fetch.call_args_list), 1)

    def test_unproven_ancestry_holds_only_that_transition(self):
        old = "d" * 40
        mac = dict(self.old, system="aarch64-darwin", flake=dict(d.NIXPKGS, rev=old),
                   store_path=output("2", "jq-1.8.2-bin"))
        job = "jq.aarch64-darwin"
        self.responses[d.HYDRA, f"/job/nixpkgs/unstable/{job}/latest"] = 92
        self.responses[d.HYDRA, "/build/92"] = dict(self.build, id=92, system=mac["system"], job=job)
        self.evaluation["builds"].append(92)
        key = d.GITHUB, f"/repos/NixOS/nixpkgs/compare/{old}...{NEW}?page=2&per_page=1"
        for comparison in (None, dict(self.compare, status="behind"),
                           dict(self.compare, base_commit={"sha": old})):
            with self.subTest(comparison=comparison):
                if comparison:
                    self.responses[key] = comparison
                proposed = d.discover([dict(preferred=mac), self.old])
                self.assertEqual(proposed[:2], [dict(preferred=mac), self.old])
                self.assertEqual([r["preferred"]["system"] for r in proposed[2:]], [self.old["system"]])

    def test_release_failure_keeps_that_tool_and_proposes_other_updates(self):
        age = dict(self.old, tool="age", attr="age", output="out", version="1.4.0",
                   store_path=output("4", "age-1.4.0"))
        self.cache(age["store_path"])
        self.responses[d.HYDRA, "/job/nixpkgs/unstable/age.x86_64-linux/latest"] = 92
        self.responses[d.HYDRA, "/build/92"] = dict(
            self.build, id=92, job="age.x86_64-linux", nixname="age-1.5.0",
            buildoutputs={"out": {"path": output("5", "age-1.5.0")}},
        )
        self.evaluation["builds"].append(92)
        fetch = self.fetch.side_effect

        def unavailable(host, path, *args):
            if path == "/repos/FiloSottile/age/releases/latest":
                raise TimeoutError()
            return fetch(host, path, *args)

        self.fetch.side_effect = unavailable
        with contextlib.redirect_stderr(io.StringIO()) as log:
            proposed = d.discover([dict(preferred=age), self.old])
        self.assertIn("Keeping age x86_64-linux", log.getvalue())
        self.assertEqual(proposed[:2], [dict(preferred=age), self.old])
        self.assertEqual(proposed[2]["preferred"]["store_path"], self.new)

    def test_ambiguous_preferences_are_rejected_before_fetch(self):
        other = dict(self.old, version="1.7.1", store_path=output("3", "jq-1.7.1-bin"))
        for group in [[self.old, other], [dict(preferred=self.old), dict(preferred=other)]]:
            with self.assertRaisesRegex(ValueError, "one preferred"):
                d.discover(group)
        self.fetch.assert_not_called()

    def test_no_mapping_or_revision_switch(self):
        for obj, change in [
            (self.build, {"jobset": "stable"}),
            (self.build, {"buildstatus": 1}),
            (self.build, {"buildstatus": False}),
            (self.build, {"finished": True}),
            (self.build, {"id": 91.0}),
            (self.evaluation, {"id": 43.0}),
            (self.evaluation, {"builds": [91.0]}),
            (self.evaluation, {"builds": [91, False]}),
            (self.build, {"system": "aarch64-darwin"}),
            (self.build, {"jobsetevals": []}),
            (self.evaluation, {"builds": []}),
            (self.source, {"uri": "https://example.org"}),
            (self.compare, {"status": "behind"}),
            (self.build, {"nixname": "other-1.10.0"}),
        ]:
            with (
                self.subTest(change=change),
                patch.dict(obj, change),
                self.assertRaises(ValueError),
            ):
                d.discover([self.old])
        with self.assertRaisesRegex(ValueError, "duplicate"):
            d.discover([self.old, self.old])

    def test_large_manual_catalog_preserves_rows_around_daily_updates(self):
        # Manual pins never enter Hydra or narinfo discovery.
        manual = [
            dict(
                self.old,
                tool=name,
                attr=name,
                version="1",
                output="out",
                store_path=output("4", f"{name}-1"),
            )
            for name in (f"manual-{i}" for i in range(449))
        ]
        darwin = dict(self.old, system="aarch64-darwin", attr="manual")
        history = dict(darwin, version="1.8.1", store_path=output("3", "jq-1.8.1-bin"))
        rows = [dict(preferred=darwin), *manual[:200], self.old, *manual[200:], history]
        proposed = d.discover(rows)
        updated = dict(
            self.old, version="1.10.0", store_path=self.new, flake=dict(d.NIXPKGS, rev=NEW)
        )
        self.assertEqual(proposed, [*rows, dict(preferred=updated)])
        jobs = [
            args[1]
            for args, _ in self.fetch.call_args_list
            if args[0] == d.HYDRA and args[1].endswith("/latest")
        ]
        self.assertEqual(jobs, ["/job/nixpkgs/unstable/jq.x86_64-linux/latest"])

    def test_unmapped_system_attribute_and_output_remain_unchanged(self):
        for row in (
            dict(self.old, attr="jq-custom"),
            dict(self.old, output="out", store_path=output("0", "jq-1.8.2")),
            dict(self.old, system="aarch64-linux"),
        ):
            with self.subTest(row=row):
                self.assertEqual(d.discover([row]), [row])
        self.fetch.assert_not_called()

    def test_preferred_third_party_flake_cannot_switch_to_the_official_job(self):
        manual = dict(self.old, flake=dict(self.old["flake"], owner="example"))
        rows = [dict(preferred=manual)]
        self.assertEqual(d.discover(rows), rows)
        self.fetch.assert_not_called()

    def test_malformed_manual_row_does_not_escape_validation(self):
        row = dict(self.old, tool="manual")
        del row["store_path"]
        with self.assertRaisesRegex(ValueError, "unexpected resolution fields"):
            d.discover([self.old, row])
        self.fetch.assert_not_called()

    def test_new_preference_gets_the_full_cache_budget(self):
        # The new closure fits exactly. Walking the newly historical pin
        # as well would cross the 256-object limit.
        paths = [f"/nix/store/{i:032d}-dep" for i in range(16, 271)]
        for path in paths:
            self.cache(path)
        self.cache(self.new, paths)
        proposed = d.discover([self.old])
        self.assertEqual(proposed[0], self.old)
        self.assertEqual(proposed[1]["preferred"]["store_path"], self.new)
        self.cache(self.new, paths + [self.dep])
        with self.assertRaisesRegex(ValueError, "metadata budget"):
            d.discover([self.old])

    def test_checks_signed_dependencies_and_new_roots(self):
        key = self.cache(self.dep)
        self.responses[key] = self.responses[key].replace("NarSize: 12", "NarSize: 13")
        with self.assertRaisesRegex(ValueError, "signature"):
            d.discover([self.old])
        key = self.cache(self.new)
        self.responses[key] = self.responses[key].replace("URL: nar/", "URL: ../")
        with self.assertRaisesRegex(ValueError, "transport"):
            d.discover([self.old])

    def test_verification_failure_leaves_output_untouched(self):
        self.responses[self.cache(self.dep)] = "StorePath: wrong\n"
        with tempfile.TemporaryDirectory() as tmp:
            approved, out = Path(tmp) / "approved", Path(tmp) / "out"
            approved.write_text(json.dumps([self.old]))
            out.write_text("previous")
            with self.assertRaises(ValueError):
                d.propose(approved, out)
            self.assertEqual(out.read_text(), "previous")


class Transport(unittest.TestCase):
    def setUp(self):
        stack = contextlib.ExitStack()
        self.addCleanup(stack.close)
        connection = stack.enter_context(patch.object(d.http.client, "HTTPSConnection"))
        self.response = connection.return_value.getresponse.return_value
        self.response.length = None

    def test_only_expected_hydra_build_redirect(self):
        self.response.status = 302
        self.response.getheader.return_value = "https://hydra.nixos.org/build/123"
        self.assertEqual(d.fetch(d.HYDRA, "/job/latest"), 123)
        self.response.getheader.return_value = "https://hydra.nixos.org.example/build/123"
        with self.assertRaisesRegex(ValueError, "redirect"):
            d.fetch(d.HYDRA, "/job/latest")
        with self.assertRaisesRegex(ValueError, "HTTP 302"):
            d.fetch(d.GITHUB, "/releases/latest")

    def test_unusable_metadata(self):
        self.response.status = 200
        self.response.read.return_value = b'{"id":1,"id":2}'
        with self.assertRaisesRegex(ValueError, "duplicate"):
            d.fetch(d.HYDRA, "/build/123")
        with self.assertRaisesRegex(ValueError, "oversized"):
            d.fetch(d.HYDRA, "/build/123", 5)
        self.response.read.assert_called_with(6)
        self.response.length = 100
        with self.assertRaisesRegex(ValueError, "incomplete"):
            d.fetch(d.HYDRA, "/build/123")


if __name__ == "__main__":
    unittest.main()
