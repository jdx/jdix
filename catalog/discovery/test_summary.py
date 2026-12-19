"""Markdown summaries escape untrusted text and explain each outcome."""

import json
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest

from catalog.discovery import summary


class Summary(unittest.TestCase):
    def test_discovery_counts_outcomes_and_explains_holds(self):
        result = dict(source=dict(release="https://releases.nixos.org/nixpkgs/nixpkgs-27.05pre1.abc", evaluation=7),
                      held=3, complete=False, retry_jobs=["d.x86_64-linux"])
        outcomes = {"a.x86_64-linux": "signed_closure", "b.x86_64-linux": "closure_limit",
                    "c.aarch64-darwin": "http_404", "d.x86_64-linux": "transport_failure_hydra.nixos.org",
                    "e.x86_64-linux": "http_502"}
        text = summary.discovery(result, {"a.x86_64-linux"}, outcomes, {"a.x86_64-linux"}, set())
        self.assertIn("Signed jobs for native verification: **1** (1 offered now, 0 deferred)", text)
        self.assertIn("| `closure_limit` | 1 | held: closure has more than 48 objects |", text)
        self.assertIn("retry once: transient network error", text)
        for outcome in ("http_403", "http_502", "unsuccessful_build", "finished_build_failure"):
            self.assertTrue(summary.describe(outcome).startswith("retry once"), outcome)
        self.assertTrue(summary.describe("request_budget_hydra.nixos.org").startswith("retry: request budget"))
        self.assertEqual(summary.describe("http_404"), "held: no Hydra job or cache entry")
        self.assertIn("- c.aarch64-darwin: `http_404`\n", text)
        self.assertIn("- d.x86\\_64-linux: `transport_failure_hydra.nixos.org` (retry pending for the next collection pass)", text)
        self.assertIn("- e.x86\\_64-linux: `http_502` (held after its retry)", text)
        self.assertNotIn("- a.x86_64-linux", text)

    def test_native_lists_failures_with_escaped_diagnostics(self):
        with TemporaryDirectory() as temp:
            evidence = Path(temp)
            pins = [dict(tool=name, version="1") for name in ("ok", "bad|tool")]
            plan = dict(batches=[[dict(resolution=pin) for pin in pins]])
            receipts = [dict(passed=True, status=0, seconds=1.5),
                        dict(passed=False, status=1, seconds=2, reason="script_entry_point",
                             diagnostic="Error: <b>found a script</b>\n`x`")]
            documents = dict(summary=dict(system="x86_64-linux", page=0, native_passes=1, blocked=0,
                                          reasons=dict(script_entry_point=1)),
                             plan=plan, receipts=receipts)
            for name, value in documents.items():
                (evidence / f"{name}.json").write_text(json.dumps(value))
            text = summary.native(evidence)
            self.assertIn("**1 of 2 passed**, 0 blocked", text)
            self.assertIn("| bad\\|tool | 1 | `script_entry_point` | 2 |", text)
            self.assertIn("Error: \\<b\\>found a script\\</b\\> \\`x\\`", text)
            # Code spans keep labels literal: no backslashes, pipes escaped
            # for the table, and a longer fence around backticks.
            self.assertEqual(summary.code("a_b"), "`a_b`")
            self.assertEqual(summary.code("a|b"), "`a\\|b`")
            self.assertEqual(summary.code("x`y"), "``x`y``")
            self.assertEqual(summary.code("`y"), "`` `y ``")
            replay = summary.discovery(dict(verification_only=True), {"a"}, {}, {"a"}, set())
            self.assertNotIn("Sweep complete", replay)
            self.assertNotIn("Held in total", replay)
            self.assertNotIn("\n`x`", text)
            self.assertIn("ok@1", text)
            receipts.pop()
            (evidence / "receipts.json").write_text(json.dumps(receipts))
            with self.assertRaisesRegex(ValueError, "do not match"):
                summary.native(evidence)


if __name__ == "__main__":
    unittest.main()
