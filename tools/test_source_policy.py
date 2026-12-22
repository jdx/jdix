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
            "gh search code nix --repo jdx/jdix --repo example/sample",
            "gh api '/search/code?q=nix+repo:jdx/jdix+repo:example/sample'",
            "gh search code nix --repo jdx/jdix,example/sample",
            "gh search code nix --repo='jdx/jdix, example/sample'",
            "gh search code nix --owner jdx,example",
            "gh search code nix -R jdx/jdix,\"example/sample\"",
            "gh search code nix --repo jdx/jdix --repo $OTHER",
            "gh release download 2.36.0 --repo NixOS/nix --archive=tar.gz",
            "gh release download 2.36.0 -A zip -R NixOS/nix",
            "gh release download 2.36.0 -R NixOS/nix \\\n  --archive=zip",
            "gh release download 2.36.0 -R NixOS/nix -p 'a;b' --archive zip",
            "gh release view 2.36.0 -R NixOS/nix <(curl https://github.com/NixOS/nix/blob/master/a)",
            "gh release view 2.36.0 -R NixOS/nix > >(curl https://github.com/NixOS/nix/blob/master/a)",
            "gh \\\n  search code nix",
            "gh release list -R NixOS/nix &>(curl https://github.com/NixOS/nix/blob/master/a)",
            "gh release list -R NixOS/nix & curl https://github.com/NixOS/nix/blob/master/a",
            "echo \\\\\ncurl https://github.com/NixOS/nix/blob/master/a",
            "gh release view 2.36.0 -R NixOS/nix \"$(curl https://github.com/NixOS/nix/blob/master/a)\"",
            "gh release view 2.36.0 -R NixOS/nix; gh api repos/NixOS/nix/contents/src",
            "gh release download $(echo 2.36.0) -R NixOS/nix --archive zip",
            "bash -c 'gh release list -R NixOS/nix; curl https://github.com/NixOS/nix/blob/master/a'",
            "gh search code nix --owner jdx; gh search code nix",
            "gh search code nix; gh search issues nix --owner jdx",
            "echo \"$(gh search code nix)\" --owner jdx",
            "bash -c 'gh search code nix --owner jdx; gh search code nix'",
            "gh search code nix # it's all\ngh search issues nix --owner jdx",
            "bash -c 'gh search code nix; gh search issues nix --owner jdx'",
            "ssh host \"sh -c 'gh search code nix; gh search issues nix --owner jdx'\"",
            "gh release download 2.36.0 -R NixOS/nix $(echo --archive=zip)",
            "gh release download 2.36.0 -R NixOS/nix `echo -A zip`",
            "F=--archive=zip; gh release download 2.36.0 -R NixOS/nix $F",
            "gh release view 2.36.0 -R NixOS/nix $(gh api repos/NixOS/nix/contents/src)",
            "F='-A zip'; gh release download 2.36.0 -R NixOS/nix $F",
            "F=(-A zip); gh release download 2.36.0 -R NixOS/nix \"${F[@]}\"",
            "T=2.36.0 F=\"-A zip\"; gh release download $T -R NixOS/nix $F",
            "F='-A zip' # it's small\ngh release download 2.36.0 -R NixOS/nix $F",
            "F='-A zip' 2>/dev/null; gh release download 2.36.0 -R NixOS/nix $F",
            "F=$(echo -A zip); gh release download 2.36.0 -R NixOS/nix $F",
            "echo https://github.com/NixOS/nix/blob/master/a | xargs -n1 curl",
            "bash -c 'curl \\\nhttps://github.com/NixOS/nix/blob/master/a'",
            "gh search code 'nix curl repo:example/sample'",
        ], [
            "curl -LO https://github.com/NixOS/nix/releases/download/2.36.0/nix.tar.xz",
            "curl https://nix.dev/manual/nix/2.36/language/builtins.html",
            "gh api repos/NixOS/nixpkgs/contents/default.nix",
            "gh api repos/NixOS/nix.dev/contents",
            "grep -rn 'NixOS/nix' crates",
            "git commit -m 'docs: link NixOS/nix'",
            "cat > a.md <<'EOF'\n`NixOS/nix` runs without `nix` here\nEOF",
            "gh search code nix --repo jdx/jdix",
            "gh search code nix --repo=jdx/jdix --owner jdx",
            "gh search code nix --repo jdx/jdix,jdx/mise",
            "gh api '/search/code?q=user:jdx+nix'",
            "gh release download 2.36.0 --repo NixOS/nix --pattern '*.tar.xz' && ls",
            "gh release download \"$TAG\" \\\n  --repo NixOS/nix > log 2>&1",
            "gh release download $TAG > log 2>&1 -R NixOS/nix && curl https://example.com",
            "gh release list &>> log -R NixOS/nix; curl https://example.com",
            "gh release list <&- >| log -R NixOS/nix; curl https://example.com",
            "gh search code 'fn main' --owner rust-lang",
            "gh release list -R NixOS/nix && curl -A agent https://example.org",
            "bash -c 'gh release list -R NixOS/nix; curl -A agent https://example.org'",
            "gh search code 'nix;a|b' --owner jdx | head; gh search code \"nix (c)\" --owner jdx",
            "gh release download $TAG -R NixOS/nix && curl -A agent https://example.org",
            "gh release download $(cat tag) -R NixOS/nix; grep -A 3 name log",
            "gh release download $TAG -R NixOS/nix; LANG=C grep -A 3 name log",
            "gh release download $TAG -R NixOS/nix; A='b c' D=e curl -A agent https://example.org",
            "gh search code 'nix curl repo:jdx/jdix'",
            "gh search code \"gh release nix user:jdx\" | head",
            "cargo test -p jdix-nix-build",
        ])

    def test_descriptions_do_not_run(self):
        call = {"command": "gh search code nix --owner jdx", "description": "Run gh search code for nix"}
        self.assertIsNone(policy.refusal("Bash", call))
        self.assertIsNotNone(policy.refusal("Bash", {**call, "command": "gh search code nix"}))

    def test_web(self):
        self.check("WebFetch", "url", [
            "https://github.com/NixOS/nix",
            "https://github.com/NixOS/nix/blob/master/flake.nix",
            "https://git.snix.dev/snix/snix",
            "https://docs.rs/nix-compat/latest/src",
            "https://github.com/search?q=parseDrv+nix&type=code",
            "https://github.com/search?type=code&q=path%3Alibstore%20nix",
        ], [
            "https://nix.dev/manual/nix/2.36",
            "https://github.com/NixOS/nix/releases",
            "https://github.com/nix-rust/nix",
            "https://docs.rs/nix/latest/nix/",
            "https://github.com/search?q=repo%3Ajdx%2Fjdix+nix&type=code",
            "https://github.com/search?q=nix&type=issues",
        ])
        self.check("WebSearch", "query", ["nix output checks", "How does Lix read flakes"], [
            "rust unix signals", "seatbelt profile syntax",
        ])
        self.check("mcp__browser__navigate", "url", ["https://github.com/NixOS/nix"], ["https://example.org"])
        self.assertIsNotNone(policy.refusal("mcp__github__get_file", {"owner": "NixOS", "repo": "nix", "path": "a"}))
        self.assertIsNone(policy.refusal("WebFetch", {"url": "https://nix.dev/manual", "prompt": "Not github.com/NixOS/nix"}))
        self.check("mcp__github__search_code", "query", [
            "parse a derivation language:rust", "nix store repo:jdx/jdix org:example",
        ], [
            "nix store repo:jdx/jdix", "seatbelt profile language:rust",
        ])

    def test_text_that_is_not_fetched(self):
        for tool in ("Write", "Edit", "Agent", "mcp__sessions__start"):
            self.assertIsNone(policy.refusal(tool, {"prompt": "Never read github.com/NixOS/nix"}))

    def test_hook_answers_in_the_format_of_the_agents(self):
        def run(url=None, call=None):
            call = call or json.dumps({"tool_name": "WebFetch", "tool_input": {"url": url}})
            result = subprocess.run([sys.executable, policy.__file__, "hook"], input=call, capture_output=True, text=True)
            self.assertEqual((result.returncode, result.stderr), (0, ""))
            return result.stdout

        self.assertEqual(run("https://example.org"), "")
        answer = json.loads(run("https://github.com/NixOS/nix"))["hookSpecificOutput"]
        self.assertEqual((answer["hookEventName"], answer["permissionDecision"]), ("PreToolUse", "deny"))
        for call in ("{", "[]", "{}"):
            self.assertEqual(json.loads(run(call=call))["hookSpecificOutput"]["permissionDecision"], "deny")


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
        environment = mock.patch.dict("os.environ", {name: str(self.root / "home") for name in ("CLAUDE_CONFIG_DIR", "CODEX_HOME")})
        environment.start()
        self.addCleanup(environment.stop)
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

    def test_lines_that_contain_escapes(self):
        lines = [f'printf("synthetic %d of the sample\\n", value_{n});' for n in range(3)]
        (self.root / "sample/b.c").write_text("\n".join(lines))
        with contextlib.redirect_stdout(io.StringIO()):
            policy.fingerprint([self.root / "sample"], [], policy.FINGERPRINTS)
        code, output = self.scan(self.result("\n".join(lines)))
        self.assertTrue(code)
        self.assertIn("3 lines known from sample:b.c", output)

    def test_results_stored_beside_the_transcript(self):
        results = self.root / "session/tool-results"
        results.mkdir(parents=True)
        (results / "image.png").write_bytes(b"\0")
        (results / "large.txt").write_text("\n".join(self.LINES[:3]))
        code, output = self.scan(self.result("a preview"))
        self.assertTrue(code)
        self.assertIn("session.jsonl:large.txt: content: 3 lines", output)

    def test_many_calls_do_not_hide_content(self):
        call = {"message": {"content": [{"type": "tool_use", "name": "WebSearch", "input": {"query": "nix"}}]}}
        _, output = self.scan(*[call] * 25, self.result("\n".join(self.LINES[:3])))
        self.assertIn("session.jsonl: 1 content, 25 call", output)
        self.assertIn(":26: content: 3 lines", output)

    def test_known_lines_over_several_records(self):
        code, output = self.scan(*map(self.result, self.LINES[:3]))
        self.assertTrue(code)
        self.assertIn("session.jsonl:all: content: 3 lines known from sample:a.c", output)

    def test_few_lines_or_published_ones_pass(self):
        code, _ = self.scan(self.result("\n".join([*self.LINES[:2], self.LINES[4]])))
        self.assertFalse(code)

    def test_calls_of_both_agents(self):
        url = "https://github.com/NixOS/nix"
        for record in (
            {"message": {"content": [{"type": "tool_use", "name": "WebFetch", "input": {"url": url}}]}},
            {"payload": {"type": "function_call", "name": "exec_command", "arguments": json.dumps({"cmd": f"curl {url}"})}},
            {"payload": {"type": "function_call", "name": "write_stdin",
                         "arguments": json.dumps({"session_id": 1, "chars": f"curl {url}\n"})}},
            {"payload": {"type": "web_search_call", "action": {"query": "nix store format"}}},
            {"payload": {"type": "function_call", "name": "mcp__github__get_file",
                         "arguments": json.dumps({"owner": "NixOS", "repo": "nix"})}},
            {"payload": {"type": "function_call", "namespace": "mcp__github", "name": "search_code",
                         "arguments": json.dumps({"query": "nix store format"})}},
            *map(self.code, (
                f'await tools.exec_command({{cmd:"curl {url}"}})',
                'await tools.exec_command({cmd:"gh search code nix --owner jdx; gh search code nix"})',
                'await tools.exec_command({cmd:"gh search code nix; gh search issues nix --owner jdx"})',
                'await tools.web__run({search_query:[{q:"rust signals"},{q:"nix store format"}]})',
                f'await tools.web__run({{open:[{{ref_id:"{url}/blob/master/a"}}]}})',
                "await tools.mcp__github__get_file({owner:'NixOS',repo:'nix',path:'a'})",
            )),
        ):
            code, output = self.scan(record)
            self.assertTrue(code, record)
            self.assertIn(":1: call: ", output)

    def code(self, text):
        return {"payload": {"type": "custom_tool_call", "name": "exec", "input": text}}

    def test_calls_that_fetch_nothing(self):
        patch = "*** Begin Patch\n+curl https://github.com/NixOS/nix\n*** End Patch"
        for record in (
            {"payload": {"type": "custom_tool_call", "name": "apply_patch", "input": patch}},
            self.code(f"await tools.apply_patch(`{patch}`)"),
            self.code("await tools.apply_patch(`*** Begin Patch\n"
                      '+tools.web__run({search_query:[{q:"nix store format"}]})\n*** End Patch`)'),
            self.code('await tools.web__run({search_query:[{q:"rust signals"}]}); text("nix")'),
            self.code('await tools.mcp__ci__logs({job:"nix"})'),
        ):
            code, output = self.scan(record)
            self.assertFalse(code, output)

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
        subagent = home / "projects/any/branch/subagents/helper.jsonl"
        subagent.parent.mkdir(parents=True)
        subagent.write_text("{}")
        # Codex links a thread to its parent in the first record.
        ids = [f"00000000-0000-0000-0000-00000000000{n}" for n in range(4)]
        for name, parent, text in ((0, None, "codex/sample"), (1, 0, ""), (2, 1, ""), (3, None, "")):
            path = home / f"sessions/2026/rollout-2026-01-01T00-00-00-{ids[name]}.jsonl"
            path.parent.mkdir(parents=True, exist_ok=True)
            meta = {"id": ids[name], **({} if parent is None else {"parent_thread_id": ids[parent]})}
            path.write_text("\n".join(map(json.dumps, ({"type": "session_meta", "payload": meta}, {"text": text}))))
        with mock.patch.object(policy, "git", lambda *args: answers[args[-1]]):
            self.assertEqual({path.stem[-36:] for path in policy.with_subagents(policy.transcripts())},
                             {"branch", "helper", "worktree", *ids[:3]})
            # Files given by hand bring their subagents too.
            given = [home / "projects/any/branch.jsonl", home / f"sessions/2026/rollout-2026-01-01T00-00-00-{ids[1]}.jsonl"]
            output = io.StringIO()
            with contextlib.redirect_stdout(output):
                policy.scan(given)
            self.assertIn("0 of 4 transcripts", output.getvalue())
            answers["--show-current"] = "main"
            self.assertEqual(list(policy.transcripts()), [])
            output = io.StringIO()
            with contextlib.redirect_stdout(output):
                self.assertEqual(policy.scan([]), 1)
            self.assertIn("nothing was checked", output.getvalue())


if __name__ == "__main__":
    unittest.main()
