import contextlib
import io
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

from tools import source_policy as policy


class Refusal(unittest.TestCase):
    def check(self, tool, field, refused, allowed):
        for value in refused:
            self.assertIsNotNone(policy.refusal(tool, {field: value}), value)
        for value in allowed:
            self.assertIsNone(policy.refusal(tool, {field: value}), value)

    def test_shell(self):
        self.check("Bash", "command", [
            "curl -s https://raw.githubusercontent.com/NixOS/nix/master/README.md",
            "gh api repos/nixos/nix/contents/src",
            "gh pr diff 1 --repo NixOS/nix",
            "git clone --depth 1 git@github.com:NixOS/nix.git /tmp/n",
            "git -C /tmp/n remote add up https://github.com/lix-project/lix",
            "cd /tmp && wget https://git.lix.systems/lix-project/lix/archive/main.tar.gz",
            "U=https://github.com/cachix/devenv; curl $U",
            "nix build nixpkgs#nix.src",
            "nix build nixpkgs#nixVersions.latest.src",
            "nix flake metadata github:NixOS/nix/2.36.0",
            "python3 -c 'urlopen(\"https://code.tvl.fyi/tvix\")'",
            "gh search code 'parseDrv language:rust nix'",
            "gh api '/search/code?q=nix+derivation'",
        ], [
            "curl -LO https://github.com/NixOS/nix/releases/download/2.36.0/nix.tar.xz",
            "curl https://nix.dev/manual/nix/2.36/language/builtins.html",
            "gh api repos/NixOS/nixpkgs/contents/default.nix",
            "gh api repos/NixOS/nix.dev/contents",
            "grep -rn 'NixOS/nix' crates",
            "git commit -m 'docs: link NixOS/nix'",
            "gh search code nix --repo jdx/jdix",
            "gh search code 'fn main' --owner rust-lang",
            "cargo test -p jdix-nix-build",
        ])

    def test_web(self):
        self.check("WebFetch", "url", [
            "https://github.com/NixOS/nix",
            "https://github.com/NixOS/nix/blob/master/flake.nix",
            "https://git.snix.dev/snix/snix",
            "https://docs.rs/nix-compat/latest/src",
        ], [
            "https://nix.dev/manual/nix/2.36",
            "https://github.com/NixOS/nix/releases",
            "https://github.com/nix-rust/nix",
            "https://docs.rs/nix/latest/nix/",
        ])
        self.check("WebSearch", "query", ["nix output checks", "How does Lix read flakes"], [
            "rust unix signals", "seatbelt profile syntax",
        ])
        self.check("mcp__browser__navigate", "url", ["https://github.com/NixOS/nix"], ["https://example.org"])
        self.assertIsNotNone(policy.refusal("mcp__github__get_file", {"owner": "NixOS", "repo": "nix", "path": "a"}))

    def test_text_that_is_not_fetched(self):
        for tool in ("Write", "Edit", "Agent", "mcp__sessions__start"):
            self.assertIsNone(policy.refusal(tool, {"prompt": "Never read github.com/NixOS/nix"}))

    def test_hook_answers_in_the_format_of_the_agents(self):
        def run(url):
            call = json.dumps({"tool_name": "WebFetch", "tool_input": {"url": url}})
            result = subprocess.run([sys.executable, policy.__file__, "hook"], input=call, capture_output=True, text=True)
            self.assertEqual((result.returncode, result.stderr), (0, ""))
            return result.stdout

        self.assertEqual(run("https://example.org"), "")
        answer = json.loads(run("https://github.com/NixOS/nix"))["hookSpecificOutput"]
        self.assertEqual((answer["hookEventName"], answer["permissionDecision"]), ("PreToolUse", "deny"))


class Scan(unittest.TestCase):
    LINES = [f"static int synthetic_function_{n}(struct sample *value) {{" for n in range(5)]

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        tree = self.root / "sample"
        tree.mkdir()
        (tree / "a.c").write_text("\n".join(["int x;", *self.LINES]))
        (self.root / "manual").mkdir()
        (self.root / "manual/index.html").write_text(f"<p>{self.LINES[4]}</p>")
        patch = mock.patch.object(policy, "FINGERPRINTS", self.root / "prints.json")
        patch.start()
        self.addCleanup(patch.stop)
        with contextlib.redirect_stdout(io.StringIO()):
            policy.fingerprint([tree], [self.root / "manual"], policy.FINGERPRINTS)

    def scan(self, *records):
        path = self.root / "session.jsonl"
        path.write_text("\n".join(map(json.dumps, records)))
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            return policy.scan([path]), output.getvalue()

    def result(self, text):
        return {"type": "user", "message": {"content": [{"type": "tool_result", "content": text}]}}

    def test_fingerprints_hold_no_text(self):
        self.assertNotIn("synthetic", policy.FINGERPRINTS.read_text())

    def test_known_lines(self):
        plain = "\n".join(self.LINES[:3])
        numbered = "\n".join(f"src/a.c:{n}:   {line}" for n, line in enumerate(self.LINES[:3]))
        for text in (plain, numbered, json.dumps({"output": f"\n{plain}\n"})):
            code, output = self.scan(self.result("nothing"), self.result(text))
            self.assertTrue(code)
            self.assertIn("session.jsonl:2: content: 3 lines known from sample:a.c", output)
            self.assertNotIn("synthetic", output)

    def test_few_lines_or_published_ones_pass(self):
        code, _ = self.scan(self.result("\n".join([*self.LINES[:2], self.LINES[4]])))
        self.assertFalse(code)

    def test_calls_of_both_agents(self):
        url = "https://github.com/NixOS/nix"
        for record in (
            {"message": {"content": [{"type": "tool_use", "name": "WebFetch", "input": {"url": url}}]}},
            {"payload": {"type": "function_call", "name": "exec_command", "arguments": json.dumps({"cmd": f"curl {url}"})}},
            {"payload": {"type": "web_search_call", "action": {"query": "nix store format"}}},
        ):
            code, output = self.scan(record)
            self.assertTrue(code, record)
            self.assertIn(":1: call: ", output)

    def test_sessions_are_found_by_branch_or_worktree(self):
        home, answers = self.root / "home", {
            "--show-toplevel": "/src/worktree", "--show-current": "codex/sample", "--git-common-dir": "/src/main/.git",
        }
        texts = {"branch": "push codex/sample", "worktree": "cd /src/worktree/crates",
                 "longer": "codex/sample-2 /src/worktree-2", "main": "/src/main"}
        for name, text in texts.items():
            path = home / "projects/any" / f"{name}.jsonl"
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(json.dumps({"text": text}))
        environment = {"CLAUDE_CONFIG_DIR": str(home), "CODEX_HOME": str(home)}
        with mock.patch.dict("os.environ", environment), mock.patch.object(policy, "git", lambda *args: answers[args[-1]]):
            self.assertEqual({path.stem for path in policy.transcripts()}, {"branch", "worktree"})
            answers["--show-current"] = "main"
            self.assertEqual(list(policy.transcripts()), [])
            output = io.StringIO()
            with contextlib.redirect_stdout(output):
                self.assertEqual(policy.scan([]), 1)
            self.assertIn("nothing was checked", output.getvalue())


if __name__ == "__main__":
    unittest.main()
