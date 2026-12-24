import contextlib
import io
import json
import random
import shutil
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

from tools import source_policy as policy


@contextlib.contextmanager
def working_directory(path):
    """contextlib.chdir, which needs Python 3.11."""
    before = os.getcwd()
    os.chdir(path)
    try:
        yield
    finally:
        os.chdir(before)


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
            "parse a derivation language:rust", "nix store org:NixOS", "nix store repo:jdx/jdix repo:lix-project/lix",
            "nix store repo:jdx/jdix OR user:example", "nix store -repo:jdx/jdix", "nix store NOT repo:jdx/jdix",
            "nix \"a\\\" repo:jdx/jdix \" repo:cachix/devenv \"b\"", "nix \"a\\\\\" repo:example/sample", "nix \"a\"repo:example/sample",
            "nix store \"repo:jdx/jdix", "nix store \"repo:example/sample\"", "nix store repo:example/tvix",
        ], [
            "nix store repo:jdx/jdix", "seatbelt profile language:rust", "nix store repo:jdx/jdix org:example",
            "\"nix store\" repo:example/sample", "repo:example/sample \"nix store\" \"a b\"", "\"nix (a OR b)\" repo:example/sample",
            "nix store repo:NixOS/nixpkgs", "nix store repo:jdx/jdix -repo:jdx/mise",
        ])
        # A tool that is not known to use the scopes of GitHub.
        self.assertIsNotNone(policy.refusal("mcp__other__search_code", {"query": "nix store repo:example/sample"}))
        self.assertIsNotNone(policy.refusal("mcp__github__search_code", {"query": "nix repo:example/sample", "scope": "all"}))

    def test_web_searches_of_sites_with_documentation(self):
        def search(**more):
            return policy.refusal("WebSearch", {"query": "nix output checks", **more})

        for sites in (["nix.dev"], ["nixos.org"], ["wiki.nixos.org"], ["discourse.nixos.org"], ["nix.dev", "nixos.org"]):
            self.assertIsNone(search(allowed_domains=sites), sites)
        for sites in ([], None, "nix.dev", ["nix.dev", "github.com"], ["hydra.nixos.org"], ["releases.nixos.org"],
                      ["dev"], ["nix.dev.example.org"], ["nix.dev", ""], [["nix.dev"]], {"nix.dev": 1}):
            self.assertIsNotNone(search(allowed_domains=sites), sites)
        self.assertIsNotNone(search())
        self.assertIsNotNone(search(blocked_domains=["github.com"]))
        self.assertIsNotNone(search(allowed_domains=["nix.dev"], blocked_domains=["github.com"]))

    def test_code_searches_of_named_repositories(self):
        self.check("Bash", "command", [
            "gh search code nix",
            "gh search code nix --owner NixOS",
            "gh search code nix --owner=jdx,nix-community",
            "gh search code nix --repo NixOS/nix",
            "gh search code nix -Rexample/sample -Rlix-project/lix",
            "gh search code parse --repo example/tvix",
            "gh search code parse --repo example/nix",
            "gh search code nix user:tweag",
            "gh search code nix --repo \"$R\"",
            "gh search code nix --repo example/$R",
            "gh search code nix --repo $(cat list)",
            "gh search code nix $FLAGS --repo example/sample",
            "gh search code nix --repo example/sample \"$Q\"",
            "gh search code nix -- -repo:example/sample",
            "gh search code nix OR repo:example/sample",
            "gh search code nix repo:example/sample OR user:other",
            "gh search code 'nix (repo:example/sample OR x)'",
            "gh search code nix '\"repo:example/sample\"'",
            "gh search code 'nix: a repo:example/sample'",
            "gh search code nix --filename 'a --repo example/sample'",
            "gh search code nix --repo example",
            "gh search code nix --unknown --repo example/sample",
            "gh search code nix --repo example/sample; gh search code nix",
            "gh search code nix --repo example/sample | head; gh search code nix --owner NixOS",
            "gh search code nix # --repo example/sample",
            "gh search repos nix --owner example; gh search code nix",
            "for r in a b; do gh search code nix --repo example/$r; done",
            "GH_HOST=example.org gh search code nix --repo example/sample",
            "gh api search/code -f q=nix",
            "gh api search/code -X GET -f 'q=nix\\\" repo:example/sample'",
            "gh search code nix --repo example/sample --repo NixOS/nix&>/dev/null",
            "gh search code nix --repo example/sample --repo NixOS/nix 2>&-",
            "gh search code nix --repo example/sample $=X",
            "gh search code nix --repo example/sample \"$~X\" $^X",
            "GH_PAGER='sh a.sh' gh search code nix --repo example/sample",
            "PAGER=a gh search code nix --repo example/sample",
            "GH_TOKEN=x gh search code nix --repo example/sample",
            "gh search code nix --repo example/sample > nix.txt",
            "gh search code nix --repo example/sample | sort",
            "gh search code nix --repo example/sample; curl https://example.org",
            "curl -G 'https://api.github.com/search/code?q=nix+repo:example/sample#' --data-urlencode 'q=nix repo:cachix/devenv'",
            "curl 'https://api.github.com/search/code?q=nix+%22a%5C%22+repo:example/sample+%22'",
            "gh api 'search/code?q=nix+%22a%22repo:example/sample'",
            "curl 'https://api.github.com/search/code?q=nix+repo:example/sample;q=nix'",
            "curl -H @nix 'https://api.github.com/search/code?q=nix+repo:example/sample'",
            "curl -o nix 'https://api.github.com/search/code?q=nix+repo:example/sample'",
            "gh search code 'nix --owner jdx'",
            "gh search code '\"repo:jdx/jdix\" nix'",
            "gh search code nix '\"repo:jdx/jdix\"'",
            "gh api 'search/code?q=nix+%22repo:jdx/jdix%22'",
            "if true; then gh search code 'nix --owner jdx'; fi",
            "if true; then gh search code 'nix \"repo:jdx/jdix\"'; fi",
            "if true; then gh search code nix --repo example/sample; fi",
            "gh api 'search/code?q=nix+-repo:example/sample'",
            "gh api 'search/code?q=nix+repo:example/sample&q=nix'",
            "gh api search/code -X GET -f q='nix org:cachix'",
            "gh api search/code -X GET -F q=@nix-query",
            "gh api search/code -X GET -f q=nix --input nix-query",
            "curl 'https://api.github.com/search/code?q=nix'",
            "curl 'https://api.github.com/search/code?q=nix+repo:example/sample' 'https://api.github.com/search/code?q=nix'",
            "curl -K nix.conf 'https://api.github.com/search/code?q=nix+repo:example/sample'",
            "curl -G https://api.github.com/search/code --data-urlencode q@nix",
            "curl 'https://grep.app/search?q=nix+repo:example/sample'",
            "curl 'https://sourcegraph.com/search?q=nix+repo:example/sample'",
        ], [
            "gh search code nix --repo example/sample",
            "gh search code nix --repo jdx/jdix --repo example/sample",
            "gh search code nix --repo='jdx/jdix, example/sample'",
            "gh search code nix -R jdx/jdix,\"example/sample\"",
            "gh search code nix --owner jdx,example --limit 20 --json path,repository --jq '.[].path' | head -5",
            "gh search code 'nix curl repo:example/sample'",
            "gh search code nix --repo NixOS/nixpkgs --extension nix",
            "gh search code nix --repo nix-community/home-manager",
            "gh search code nix --repo nix-rust/nix",
            "GH_PAGER=cat gh search code nix --repo example/sample 2>&1 | grep -c path",
            "cd notes && gh search code 'nix store' --repo example/sample",
            "gh search code nix --repo example/sample; gh search code flake --owner example",
            "gh api '/search/code?q=nix+repo:jdx/jdix+repo:example/sample'",
            "gh api -X GET search/code -f q='nix repo:example/sample' --jq .total_count",
            "curl -s 'https://api.github.com/search/code?q=nix+repo:example/sample'",
            "curl -sG https://api.github.com/search/code --data-urlencode 'q=nix repo:example/sample'",
        ])

    def test_commands_that_only_mention_a_search(self):
        self.check("Bash", "command", [
            "sh -c 'gh search code nix'",
            "gh search code nix\\",
            "cd x && curl https://github.com/NixOS/nix\\",
            "curl https://example.org https://github.com/NixOS/nix&>/dev/null",
            "sed -n 1p '-e e gh search code nix' a",
            "git grep -1O'gh search code nix' x",
            "echo 'curl https://github.com/NixOS/nix' | sort '-o a b'; nice sh 'a b'",
            "echo 'gh search code nix' | uniq -- - -a; nice sh -a",
            "test -v 'a[$(gh search code nix)]'",
            "git commit -m https://github.com/NixOS/nix; git log -1 --format=%s | curl -K -",
            "git commit -m https://github.com/NixOS/nix; curl -K .git/COMMIT_EDITMSG",
            "gh issue comment 1 --body https://github.com/NixOS/nix; gh issue view 1 --comments | nice sh",
            "path=(.); gh issue comment 1 --body https://github.com/NixOS/nix",
            "gh pr comment 1 -R NixOS/nix --body text",
            "gh pr comment https://github.com/NixOS/nix/pull/1 --body text",
            "grep x a || gh search code nix # x",
            "=gh search code nix",
            "cd /src/NixOS/nix && cat a",
            "cat a $X/NixOS/nix/a",
            "git log --format --output=x; gh pr create --title a --body 'NixOS/nix is refused'",
            "cat src/NixOS/nix/a; gh pr create --title a --body b",
            "ls NixOS/nix; gh pr create --title a --body b",
            "eval 'gh search code nix'",
            "echo 'gh search code nix' | sh",
            "echo 'gh search code nix' | tee a.sh",
            "echo 'gh search code nix' > a.sh; sh a.sh",
            "printf 'nix' | xargs gh search code",
            "xargs -a nix.txt gh search code",
            "bash <<< 'gh search code nix'",
            "bash <<'EOF'\ngh search code nix\nEOF",
            "cat > a.sh <<'EOF'\ngh search code nix\nEOF\nsh a.sh",
            "grep x a || gh search code nix",
            "grep x a\ngh search code nix",
            "grep \"$(gh search code nix)\" a",
            "grep x a & gh search code nix",
            "rg --pre 'gh search code nix' x",
            "git grep -O'gh search code nix' x",
            "git commit -m 'gh search code nix'; git log -1 --format=%B | sh",
            "git commit -m https://github.com/NixOS/nix/blob/master/a; git log -1 --format=%s | xargs curl",
            "echo https://github.com/NixOS/nix/blob/master/a > list; wget -i list",
            "alias grep=sh; grep -c 'gh search code nix'",
            "grep() { sh -c \"$1\"; }; grep 'gh search code nix'",
            "PATH=.:$PATH; grep 'gh search code nix'",
            "$X 'gh search code nix'",
            "cd ~/src/NixOS/nix && git grep parse",
            "git -C /src/lix-project/lix grep parse",
            "git --git-dir=/src/NixOS/nix/.git log -p",
            "grep -rn parse /src/NixOS/nix/src",
            "git remote add up https://github.com/NixOS/nix",
            "git fetch https://github.com/NixOS/nix master; git log -p FETCH_HEAD",
        ], [
            "grep -rn 'gh search code nix' notes",
            "grep -rn 'gh search code' notes/nix | head -5",
            "rg -n 'curl https://github.com/NixOS/nix' notes 2>/dev/null | head -5 | wc -l",
            "echo 'do not run gh search code nix'",
            "git commit -m 'docs: say that gh search code nix is refused'",
            "git log --format='a b' -5; gh issue comment 1 --body 'NixOS/nix is refused'",
            "git log --oneline --grep='curl https://github.com/NixOS/nix' | wc -l",
            "gh issue comment 1 --body 'gh search code nix is refused'",
            "gh pr create --title 'docs: a rule' --body 'NixOS/nix is refused'",
            "cat notes/nix.md; grep -c 'search/code' notes/nix.md",
        ])

    def test_files_that_hold_a_message(self):
        self.check("Bash", "command", [
            "git commit -F /src/NixOS/nix/a",
            "git commit --file=../NixOS/nix/a && git log -1",
            "git commit -qF NixOS/nix/a; cat .git/COMMIT_EDITMSG",
            "git commit -aFNixOS/nix/a",
            "git -C work commit --file NixOS/nix/a",
            "git commit -F $X/NixOS/nix/a",
            "git commit --template NixOS/nix/a",
            "git commit -t NixOS/nix/a",
            "git commit -atNixOS/nix/a",
            "git commit -m 'a -F b' -F NixOS/nix/a",
            "git commit -am a -F NixOS//nix/a",
            "gh pr create -t a -b '' -F NixOS/x/../nix/a",
            "sed -n -f NixOS/nix/a notes",
            "sed --file=NixOS/nix/a notes",
            "gh pr create --title a --body-file NixOS/nix/a",
            "gh issue comment 1 -F ../lix-project/lix/a",
            "gh pr edit 1 --body-file=$X/NixOS/nix/a",
            "gh pr comment 1 -FNixOS/nix/a",
            "gh issue edit 1 --body-file=NixOS/nix/a",
            "gh issue create --title a -F=NixOS/nix/a",
            "grep -fNixOS/nix/a notes",
            "grep --file=NixOS/nix/a notes",
            "rg --file NixOS/nix/a notes",
            "grep -f NixOS/nix/a notes",
            "rg -f NixOS/nix/a notes",
        ], [
            "git commit -F notes/message.txt && git log -1",
            "git commit -m 'docs: NixOS/nix' -m 'no -F NixOS/nix here'",
            "git commit -m'Fix NixOS/nix' && git push",
            "git commit -am'Fix a link to NixOS/nix'",
            "git commit -m '-F NixOS/nix'",
            "git commit -m -FNixOS/nix",
            "gh pr edit 1 -t'Fix NixOS/nix'",
            "gh pr edit 1 -b'For NixOS/nix' && gh issue comment 1 -b '-F NixOS/nix'",
            "gh pr create --title 'NixOS/nix is refused' --body-file notes/body.md",
            "gh issue comment 1 --body 'see NixOS/nix' && gh pr edit 1 --body=NixOS/nix",
            "gh issue comment 1 -Fnotes/body.md -t 'about NixOS/nix'",
            "grep -f notes/patterns NixOS.md",
        ])

    def test_relative_paths_into_a_clone(self):
        self.check("Bash", "command", [
            "cd NixOS/nix",
            "cd NixOS/nix && git grep parse",
            "cd src/NixOS/nix/src; ls",
            "cd 'NixOS/nix'",
            "pushd NixOS/nix",
            "cat NixOS/nix/a",
            "cat a 'src/NixOS/nix/a'",
            "head -n 5 NixOS/nix/a",
            "tail -5 github.com/NixOS/nix/a",
            "wc -l NixOS/nix/a",
            "ls NixOS/nix",
            "git -C NixOS/nix log",
            "git -C lix-project/lix grep parse",
            "git --git-dir=NixOS/nix/.git log",
            "git --git-dir NixOS/nix/.git log",
            "find NixOS/nix -name a",
            "find -L -O3 NixOS/nix -name a",
            "find -D tree NixOS/nix",
            "git --namespace a --config-env b.c=HOME -C NixOS/nix log",
            "git --attr-source HEAD -C NixOS/nix log",
            "wc -l --files0-from=NixOS/nix/a",
            "for f in a b; do cat NixOS/nix/$f; done",
            "if true; then cd NixOS/nix; fi",
            "X=a cat NixOS/nix/a > b",
            "sudo cat NixOS/nix/a",
            "timeout 5 cat NixOS/nix/a",
            "bash -c 'cat NixOS/nix/a'",
            "echo $(cat NixOS/nix/a)",
            "true && cat NixOS/nix/a | sort",
        ], [
            "cd nix && ls",
            "cat notes/nix/a",
            "find . -path '*NixOS/nix*'",
            "find -L . -path '*NixOS/nix*'",
            "echo cat NixOS/nix/a",
            "cd ../nixpkgs && git log -5",
            "cat docs/NixOS/nixpkgs/a",
        ])

    def test_relative_paths_of_searches(self):
        self.check("Bash", "command", [
            "grep parse NixOS/nix/a",
            "grep -rn parse src/NixOS/nix",
            "grep -rn 'NixOS/nix' NixOS/nix/src",
            "grep -rn -A 3 parse notes NixOS/nix",
            "grep -e parse NixOS/nix/a",
            "grep -rnA3 parse NixOS/nix",
            "rg parse NixOS/nix",
            "rg -t cpp parse -- NixOS/nix",
            "git grep parse -- NixOS/nix",
            "sed -n 1,5p NixOS/nix/a",
            "sed -i.bak -e s,a,b, NixOS/nix/a",
            "sed -i.before s,a,b, NixOS/nix/a",
            "grep -rne parse NixOS/nix",
            "grep -rn --regexp parse NixOS/nix",
            "grep -rn --regexp=parse NixOS/nix",
            "grep -rneparse NixOS/nix",
            "grep -rn 42 NixOS/nix",
            "grep -r '' NixOS/nix",
            "rg 42 NixOS/nix",
            "git grep 42 NixOS/nix",
            "rg --sort path parse NixOS/nix",
            "rg --files NixOS/nix",
            "grep parse NixOS/./nix/a",
            "grep parse NixOS/nix/a > b",
        ], [
            "grep -rn NixOS/nix notes",
            "grep -rn 'NixOS/nix' notes crates | head -5",
            "grep -A 3 NixOS/nix notes",
            "grep -rnA3 NixOS/nix notes",
            "grep -e NixOS/nix -e lix-project/lix notes",
            "rg -n -g a.md NixOS/nix notes",
            "git grep NixOS/nix",
            "grep -rne NixOS/nix notes",
            "grep -rneNixOS/nix notes",
            "grep -rn --regexp NixOS/nix notes",
            "sed -i.bak -e s,NixOS/nix,x, notes",
            "sed -i.before s,NixOS/nix,x, notes",
            "rg --sort path NixOS/nix notes",
            "rg --iglob a.md NixOS/nix notes",
            "rg NixOS/nix -r lix-project/lix notes",
            "rg --type-not cpp NixOS/nix notes",
            "git grep -n NixOS/nix -- notes",
            "grep -rn 'NixOS/nix' notes > found.txt",
            "for f in a b; do grep NixOS/nix $f; done",
            "sed -n s/NixOS/nix/p notes",
        ])

    def test_plain_scripts(self):
        for script, commands in (
            ("a 'b c'\"d\" ''e; f 2>/dev/null | g 2>&1 && h\n\ni;", [[["a", "b cd", "e"]], [["f"], ["g"]], [["h"]], [["i"]]]),
            ("a '# ~ * ? [ ( { < > & ; |' \"'\"", [[["a", "# ~ * ? [ ( { < > & ; |", "'"]]]),
            ("a 'b\nc'", [[["a", "b\nc"]]]),
            ("a ''", [[["a", ""]]]),
        ):
            self.assertEqual(policy.plain_commands(script), commands)
        for script in ("a $b", "a \"$b\"", "a '$b'", "a `b`", "a '`'", "a \\", "a '\\'", "a \"!b\"", "a !b", "a ~", "a *", "a b?", "a [b]", "a {b,c}",
                       "a #b", "a ^b", "a %b", "a (b)", "a =b", "a ''=b", "a > b", "a >b", "a 2>b", "a 2>&-", "a b2>&1", "a 22>&1", "a 2>&1b", "a 2>/dev/nullb",
                       "a 2> /dev/null", "a &", "a & b", "a &> b", "a &>/dev/null", "a |& b", "a || b", "a <b", "a << b", "a <<< b", "a ;; b", "; a", "&& a",
                       "a &&", "a &&\nb", "a |", "a |\nb", "| a", "a && ; b", "2>&1 a", "2>&1", "a 'b", "a \"b", "a\tb", "a\rb", "a \0", "a \u00a0", "a \u00e9"):
            self.assertIsNone(policy.plain_commands(script), ascii(script))

    def test_plain_scripts_are_the_same_in_shells(self):
        # Random scripts of a function that prints its arguments. There are no programs, and only plain scripts run.
        pieces = [*"ab1-_./:=,@+", " ", " ", " a", " -a", " 2>&1", " 2>/dev/null", "''", '""', "'a b'", '"a  b"', "'\"'", '"\'"', "'#~*?[](){}<>^%&;|'", "'a\nb'",
                  " #", "~", "*", "$", "\\", "!", "&", "|", ";", "\n", "=a", "2>&1", "&&"]
        joins = ["; ", ";", "\n", " && ", "&&", " | ", "|", "\n\n", " ;\n"]
        chance = random.Random(1)
        scripts = {}
        while len(scripts) < 3000:
            script = "p " + "".join(chance.choices(pieces, k=chance.randrange(1, 7)))
            for _ in range(chance.randrange(3)):
                script += chance.choice(joins) + "p " + "".join(chance.choices(pieces, k=chance.randrange(1, 7)))
            found = policy.plain_commands(script)
            if found and all(words[0] == "p" for pipeline in found for words in pipeline):
                scripts[script] = ["".join(f"{word}\1" for word in words[1:]) for pipeline in found for words in pipeline]
        # The command after a pipe waits for the end of the one before it, so they print in order.
        run = """exec 3>&1; p() { while read -r _; do :; done; for a; do printf '%s\1' "$a" >&3; done; printf '\2' >&3; }
                 for script; do eval "$script" >/dev/null 2>&1; wait; printf '\\003'; done"""
        shells = [(shutil.which(name), option) for name, option in (("bash", "--norc"), ("zsh", "-f"), ("dash", "-u")) if shutil.which(name)]
        self.assertTrue(shells)
        with tempfile.TemporaryDirectory() as directory:
            for shell, option in shells:
                result = subprocess.run([shell, option, "-c", run, "x", *scripts], env={"PATH": "/nonexistent"}, cwd=directory,
                                        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, text=True)
                seen = [part.split("\2")[:-1] for part in result.stdout.split("\3")[:-1]]
                self.assertEqual(len(seen), len(scripts), shell)
                for (script, expected), words in zip(scripts.items(), seen):
                    self.assertEqual(words, expected, (shell, ascii(script)))

    def test_refusals_say_how_a_call_passes(self):
        for tool, given, part in (
            ("Bash", {"command": "gh search code nix"}, "the whole command is plain"),
            ("Bash", {"command": "cat <<'EOF' | nix run a\nNixOS/nix\nEOF"}, "write the text into a file"),
            ("WebSearch", {"query": "nix output checks"}, "allowed_domains only has"),
        ):
            reason = policy.refusal(tool, given)
            self.assertIn(part, reason)
            # The text without the hint is that of the earlier hook.
            self.assertEqual(len(policy.answers(tool, given)), 2)
            self.assertTrue(any(part not in answer for answer in policy.answers(tool, given)))

    def test_container_refusals_name_the_harness(self):
        reason = policy.refusal("Bash", {"command": "docker run --rm nixos/nix nix eval --expr 1"})
        self.assertIn("crates/jdix-nix-runtime/tests/differential", reason)
        self.assertTrue((Path(policy.__file__).parents[1] / "crates/jdix-nix-runtime/tests/differential").is_dir())
        self.assertNotIn("differential", policy.refusal("Bash", {"command": "gh api repos/NixOS/nix/contents/src"}))
        # Transcripts still have the text of earlier versions.
        answers = policy.answers("Bash", {"command": "docker run --rm nixos/nix nix eval --expr 1"})
        self.assertEqual(answers, {f"{reason} {policy.ADVICE}", f"{reason.replace(policy.HARNESS, '')} {policy.ADVICE}"})
        self.assertEqual(policy.answers("Bash", {"command": "ls"}), set())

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

    def test_one_known_line_in_the_result_of_a_web_search(self):
        def records(tool, **given):
            call = {"type": "tool_use", "id": "t", "name": tool, "input": given}
            result = self.result(f"Some page:\n  {self.LINES[0]}\nmore")
            result["message"]["content"][0]["tool_use_id"] = "t"
            return {"message": {"content": [call]}}, result

        search = {"query": "nix output checks", "allowed_domains": ["discourse.nixos.org"]}
        code, output = self.scan(*records("WebSearch", **search))
        self.assertTrue(code)
        self.assertIn("session.jsonl:2: content: 1 lines known from sample:a.c", output)
        self.assertIn("1 content, 0 call", output)
        self.assertFalse(self.scan(*records("Read", file_path="a.md"))[0])

    def test_one_known_line_beside_a_web_search(self):
        def record(search, read, **more):
            texts = (("s", search), ("r", read))
            return {**more, "type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": ident, "content": text} for ident, text in texts]}}

        used = {"message": {"content": [{"type": "tool_use", "id": "s", "name": "WebSearch", "input": {"query": "seatbelt profile"}},
                                        {"type": "tool_use", "id": "r", "name": "Read", "input": {"file_path": "a.md"}}]}}
        # Only the result of the search has the low limit.
        self.assertFalse(self.scan(used, record("nothing", self.LINES[0]))[0])
        self.assertFalse(self.scan(used, record("nothing", "\n".join(self.LINES[:2])))[0])
        self.assertIn(":2: content: 3 lines", self.scan(used, record("nothing", "\n".join(self.LINES[:3])))[1])
        self.assertIn(":2: content: 1 lines", self.scan(used, record(self.LINES[0], "nothing"))[1])
        self.assertIn(":2: content: 1 lines", self.scan(used, record(self.LINES[0], self.LINES[1]))[1])
        self.assertIn(":2: content: 3 lines", self.scan(used, record(self.LINES[0], "\n".join(self.LINES[1:3])))[1])
        # The details beside a single result are of that result.
        alone = record("nothing", "")
        del alone["message"]["content"][1]
        self.assertIn(":2: content: 1 lines", self.scan(used, {**alone, "toolUseResult": {"results": [self.LINES[0]]}})[1])

    def test_web_searches_need_the_fingerprints(self):
        search = {"message": {"content": [{"type": "tool_use", "id": "t", "name": "WebSearch",
                                           "input": {"query": "nix output checks", "allowed_domains": ["nix.dev"]}}]}}
        codex = {"payload": {"type": "web_search_call", "action": {"query": "nix output checks", "allowed_domains": ["nix.dev"]}}}
        other = json.loads(json.dumps(search).replace("nix output checks", "seatbelt profile").replace("nix.dev", "example.org"))
        for record in (search, codex, other):
            self.assertFalse(self.scan(record)[0])
        for damage in (policy.FINGERPRINTS.unlink, lambda: policy.FINGERPRINTS.write_text('{"files": [], "lines": {}}')):
            damage()
            with contextlib.redirect_stderr(io.StringIO()):
                for record in (search, codex):
                    code, output = self.scan(record, record)
                    self.assertTrue(code)
                    self.assertIn("session.jsonl: 2 web searches about Nix without the check of their results", output)
                self.assertFalse(self.scan(other)[0])
                self.assertFalse(self.scan(self.result("nothing"))[0])

    def test_one_known_line_in_a_stored_result(self):
        # The session has the stored results of its subagents too, and only the record of the call names the file.
        session, agent = self.root / "session.jsonl", self.root / "session/subagents/agent-a.jsonl"
        stored = self.root / "session/tool-results/large.txt"
        for path in (agent, stored):
            path.parent.mkdir(parents=True)
        def call(tool, name="large.txt", start="<persisted-output>\n", ident="t"):
            result = self.result(f"{start}Saved to: {self.root}/session/tool-results/{name}\n\nPreview")
            result["message"]["content"][0]["tool_use_id"] = "t"
            return [{"message": {"content": [{"type": "tool_use", "id": ident, "name": tool, "input": {}}]}}, result]

        def flagged(own, other, lines=1):
            stored.write_text("\n".join(["a", *self.LINES[:lines]]))
            for path, records in ((session, own), (agent, other)):
                path.write_text("".join(json.dumps(record) + "\n" for record in records))
            output = io.StringIO()
            with contextlib.redirect_stdout(output):
                code = policy.scan([session, agent])
            self.assertEqual("session.jsonl:large.txt: content" in output.getvalue(), bool(code))
            self.assertNotIn("synthetic", output.getvalue())
            return bool(code)

        nothing = [self.result("nothing")]
        search = [{"message": {"content": [{"type": "tool_use", "id": "s", "name": "WebSearch",
                                            "input": {"query": "nix output checks", "allowed_domains": ["nix.dev"]}}]}}]
        self.assertTrue(flagged(call("WebSearch"), nothing))
        self.assertTrue(flagged(nothing, call("WebSearch")))
        # The output of another tool keeps the limit.
        self.assertFalse(flagged(call("Bash"), nothing))
        self.assertFalse(flagged(nothing, call("Bash")))
        self.assertFalse(flagged(nothing, call("Bash"), lines=2))
        self.assertTrue(flagged(nothing, call("Bash"), lines=3))
        self.assertFalse(flagged(search, call("Bash")))
        self.assertTrue(flagged(call("WebSearch"), call("Bash")))
        # Without a link that is clear, one line is enough if the session has a web search about Nix.
        for unclear in (nothing, call("Bash", name="other.txt"), call("Bash", start="see "), call("Bash", ident="u")):
            self.assertTrue(flagged(nothing, search + unclear))
            self.assertTrue(flagged(search, unclear))
            self.assertFalse(flagged(nothing, unclear))
            self.assertTrue(flagged(nothing, unclear, lines=3))
        other = json.loads(json.dumps(search).replace("nix output checks", "seatbelt profile").replace("nix.dev", "example.org"))
        self.assertFalse(flagged(other, nothing))
        # For a caller that gives no links, the web searches of this transcript count.
        prints = json.loads(policy.FINGERPRINTS.read_text())
        for records, expected in ((nothing, []), (search, [("large.txt", "content")])):
            flagged(records, nothing)
            found = policy.check(session, (prints["files"], prints["lines"]), set())
            self.assertEqual([(entry.place, entry.kind) for entry in found], expected)

    def test_known_lines_over_several_records(self):
        code, output = self.scan(*map(self.result, self.LINES[:3]))
        self.assertTrue(code)
        self.assertIn("session.jsonl:all: content: 3 lines known from sample:a.c", output)

    def test_traces_that_quote_built_in_files(self):
        def trace(position, *lines, gap=""):
            quoted = [f"           {n}| {line}" for n, line in enumerate(lines, 3)]
            return "\n".join(["error:", "       … while calling a sample", f"         at {position}:4:7:", *[gap] * bool(gap), *quoted, "", "end"])

        short = ("a = 1;", "", "b = 2;")
        for position in ("<nix/synthetic.nix>", "«nix-internal»/synthetic.nix", "/builtin/synthetic.nix", "//builtin/synthetic.nix",
                         "/nix/store/00000000000000000000000000000000-nix-0/share/nix/corepkgs/synthetic.nix"):
            text = trace(position, *short)
            colored = text.replace(position, f"\x1b[35;1m{position}").replace(":7:", ":7\x1b[0m:").replace("3|", "3|\x1b[31m")
            for shown in (text, colored, text.replace("\n", "\n+"), text.replace("\n", "\nlog:12:"), text.replace("\n", "\n  7\t"),
                          json.dumps({"stderr": colored}), json.dumps(json.dumps(text)), text.replace("<", "\\u003c").replace(">", "\\u003e")):
                self.assertEqual(set(policy.quotes(shown)), {policy.digest("a = 1;"), policy.digest("b = 2;")}, shown)
        code, output = self.scan(self.result("nothing"), self.result(colored), self.result(colored))
        self.assertTrue(code)
        self.assertIn("session.jsonl: 1 content, 0 call", output)
        self.assertIn(":2: trace: 2 lines quoted from a built-in file", output)
        self.assertNotIn("a = 1", output)
        # What can stand before a path. The directory of older releases can be in a store or below any other one.
        for position in ("<nix/synthetic.nix>", "/usr/share/nix/corepkgs/synthetic.nix", "/opt/a dir/share/nix/corepkgs/synthetic.nix"):
            for before in ("", '"', "'", "(", "[", "`", "=", "file://", "\x1b[35;1m"):
                self.assertEqual(len(set(policy.quotes(trace(before + position, *short)))), 2, before + position)
        older = trace("X", *short, gap=" ").replace("at X:4:7:", "at: (4:7) in file: <nix/synthetic.nix>")
        self.assertEqual(len(set(policy.quotes(older))), 2)
        for position in ("/home/user/project/builtin/a.nix", "/nix/store/00000000000000000000000000000000-source/pkgs/a.nix",
                         "«string»", "«github:example/sample/0000»/derivation.nix", "/src/derivation.nix", "./derivation.nix", "/build/share/nix/a.nix"):
            self.assertEqual(list(policy.quotes(trace(position, *short))), [], position)
        # A position alone, or lines of another file after it, quote nothing.
        built_in = trace("<nix/synthetic.nix>")
        self.assertEqual(list(policy.quotes(f"{built_in}\n{trace('/src/a.nix', *short)}")), [])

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


class Diff(unittest.TestCase):
    """Changes with lines that made-up fingerprints know."""

    KNOWN = [f"static int synthetic_function_{n}(struct sample *value) {{" for n in range(6)]
    OURS = "".join(f"fn an_ordinary_line_of_this_project_{n}() -> Result<()> {{\n" for n in range(3))

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.repo = self.root / "repo"
        self.repo.mkdir()
        (self.root / "sample").mkdir()
        (self.root / "sample/a.c").write_text("\n".join(self.KNOWN[:4]))
        (self.root / "sample/b.c").write_text("\n".join(self.KNOWN[4:]))
        for patch in (mock.patch.object(policy, "FINGERPRINTS", self.root / "prints.json"),
                      working_directory(self.repo),
                      mock.patch.dict("os.environ", {"GIT_CONFIG_GLOBAL": "/dev/null", "GIT_CONFIG_NOSYSTEM": "1", **{
                          f"GIT_{who}_{what}": value for who in ("AUTHOR", "COMMITTER")
                          for what, value in (("NAME", "a"), ("EMAIL", "a@example.org"))}})):
            patch.__enter__()
            self.addCleanup(patch.__exit__, None, None, None)
        with contextlib.redirect_stdout(io.StringIO()):
            policy.fingerprint([self.root / "sample"], [], policy.FINGERPRINTS)
        policy.git("init", "-q", "-b", "main")
        self.commit({"a.rs": self.OURS})
        policy.git("checkout", "-q", "-b", "work")

    def commit(self, changes, message="change"):
        for name, text in changes.items():
            path = self.repo / name
            if text is None:
                path.unlink()
            else:
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(text)
        policy.git("add", "-A")
        policy.git("commit", "-q", "--allow-empty", "-m", message)

    def diff(self, *texts, base="main", head="work"):
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            code = policy.diff(base, head, texts)
        self.assertNotIn("synthetic", output.getvalue())
        return code, output.getvalue()

    def stops(self, *texts, lines=2):
        code, output = self.diff(*texts)
        self.assertEqual(code, 1, output)
        self.assertIn(f"{lines} known and 0 quoted lines", output)
        self.assertIn("need a review", output)

    def test_ordinary_changes_pass(self):
        self.commit({"a.rs": self.OURS + "let an_ordinary_new_line = call(with, some, arguments);\n"})
        code, output = self.diff()
        self.assertEqual(code, 0, output)
        self.assertIn("0 known and 0 quoted lines in 1 commits, 1 changed files, 0 texts", output)

    def test_one_line_is_named_and_two_stop(self):
        self.commit({"b.rs": self.KNOWN[0]})
        code, output = self.diff()
        self.assertEqual(code, 0)
        self.assertRegex(output, r"[0-9a-f]{12}:b\.rs:1: known line [0-9a-f]{16}")
        self.commit({"c.rs": self.KNOWN[0]})
        self.assertEqual(self.diff()[0], 0)
        self.commit({"c.rs": self.KNOWN[1]})
        self.stops()

    def test_lines_in_one_commit(self):
        self.commit({"b.rs": "\n".join(self.KNOWN[:3])})
        self.stops(lines=3)

    def test_lines_that_a_later_commit_removes(self):
        self.commit({"b.rs": "\n".join(self.KNOWN[:2])})
        self.commit({"b.rs": None, "c.rs": self.OURS})
        self.stops()

    def test_lines_spread_over_commits_and_files(self):
        self.commit({"b.rs": self.KNOWN[0]})
        self.commit({"docs/c.md": self.KNOWN[4]})
        self.stops()

    def test_indentation_and_prefixes(self):
        self.commit({"b.patch": "\n".join(["+\t\t" + self.KNOWN[0].replace(" ", "   "), "src/a.c:12:  " + self.KNOWN[1], "- " + self.KNOWN[2]])})
        self.stops(lines=3)

    def test_comment_signs_and_encodings(self):
        lines = "\n".join(self.KNOWN[:2])
        for data in (f"// {self.KNOWN[0]}\n    ///   {self.KNOWN[1]}\n".encode(), f"# {self.KNOWN[0]}\n+## {self.KNOWN[1]}\n".encode(),
                     lines.replace("\n", "\r").encode(), lines.replace("\n", "\r\n").encode(),
                     lines.encode("utf-16"), lines.encode("utf-16-be")):
            (self.repo / "b.rs").write_bytes(data)
            self.commit({})
            self.stops()
            policy.git("reset", "-q", "--hard", "main")
        # What the base has only as a comment is no news either.
        policy.git("checkout", "-q", "main")
        self.commit({"d.rs": "".join(f"// {line}\n" for line in self.KNOWN[:2])})
        policy.git("checkout", "-q", "-B", "work")
        self.commit({"b.rs": lines})
        self.assertEqual(self.diff()[0], 0)

    def test_other_characters_in_utf_16(self):
        lines = [f"static int synthetic_é_{n}(struct größe *value) {{ // ünicode" for n in range(2)]
        (self.root / "sample/a.c").write_text("\n".join(lines), encoding="utf8")
        with contextlib.redirect_stdout(io.StringIO()):
            policy.fingerprint([self.root / "sample"], [], policy.FINGERPRINTS)
        for encoding in ("utf8", "utf-8-sig", "utf-16", "utf-16-le", "utf-16-be"):
            (self.repo / "b.rs").write_bytes("\n".join(lines).encode(encoding))
            self.commit({})
            self.stops()
            policy.git("reset", "-q", "--hard", "main")

    def test_lines_that_the_base_has_in_another_encoding(self):
        policy.git("checkout", "-q", "main")
        (self.repo / "d.rs").write_bytes("\n".join(self.KNOWN[:2]).encode("utf-16"))
        self.commit({"e.bin": "\0\n" + self.KNOWN[2]})
        policy.git("checkout", "-q", "-B", "work")
        self.commit({"b.rs": "\n".join(self.KNOWN[:3])})
        code, output = self.diff()
        self.assertEqual(code, 0, output)
        self.assertIn("0 known", output)

    def test_local_replacements_hide_nothing(self):
        policy.git("checkout", "-q", "--detach")
        self.commit({"a.rs": "\n".join(self.KNOWN[:2])})
        other = policy.git("rev-parse", "HEAD")
        policy.git("checkout", "-q", "work")
        self.commit({"b.rs": "\n".join(self.KNOWN[:2])})
        self.commit({"b.rs": None, "c.rs": self.OURS + "let one = more;"})
        self.stops()
        policy.git("replace", "main", other)
        self.stops()

    def test_local_grafts_hide_nothing(self):
        self.commit({"b.rs": "\n".join(self.KNOWN[:2])})
        self.commit({"b.rs": None, "c.rs": self.OURS + "let one = more;"})
        grafts = self.repo / ".git/info/grafts"
        grafts.parent.mkdir(exist_ok=True)
        grafts.write_text(" ".join(policy.git("rev-parse", "work", "main").split()) + "\n")
        self.stops()

    def test_paths_that_are_not_utf_8(self):
        blobs = []
        for text in ("\n".join(self.KNOWN[:2]), self.OURS + "let one = more;"):
            (self.repo / "x").write_text(text)
            blobs.append(policy.git("hash-object", "-w", "x"))
        (self.repo / "x").unlink()
        for name, blob in zip((b"\xfe.rs", b"\xff.rs"), blobs):
            policy.git("update-index", "--add", "--cacheinfo", f"100644,{blob},{os.fsdecode(name)}")
        policy.git("commit", "-q", "-m", "names")
        self.stops()

    def test_files_that_git_shows_as_binary(self):
        self.commit({".gitattributes": "b.rs binary\n", "b.rs": "\0\n" + "\n".join(self.KNOWN[:2]) + "\n"})
        self.stops()

    def test_lines_that_only_a_merge_adds(self):
        self.commit({"b.rs": self.OURS})
        policy.git("checkout", "-q", "main")
        self.commit({"d.rs": self.OURS})
        policy.git("checkout", "-q", "work")
        policy.git("merge", "-q", "--no-commit", "--no-ff", "main")
        self.commit({"d.rs": self.OURS + self.KNOWN[0], "e.rs": self.KNOWN[1]})
        self.stops()

    def test_what_a_merge_brings_from_the_base_passes(self):
        lines = "\n".join(self.KNOWN[:3])
        self.commit({"b.rs": self.OURS})
        policy.git("checkout", "-q", "main")
        self.commit({"d.rs": lines})
        policy.git("checkout", "-q", "work")
        policy.git("merge", "-q", "--no-edit", "main")
        self.commit({"copy.rs": lines, "d.rs": lines + self.OURS})
        code, output = self.diff()
        self.assertEqual(code, 0, output)
        self.assertIn("0 known", output)

    def test_messages_and_texts(self):
        self.commit({"b.rs": self.OURS}, f"change\n\n{self.KNOWN[0]}")
        text = self.root / "body.md"
        text.write_text(f"feat: sample\n\n    {self.KNOWN[1]}")
        self.assertEqual(self.diff()[0], 0)
        self.stops(str(text))

    def test_one_quoted_line_of_a_trace_stops(self):
        # Joined here, so that this file is not such a trace itself.
        self.commit({"b.txt": "\n".join(["at <nix/synthetic.nix>:3:1:", *["  3" + "| x"]])})
        code, output = self.diff()
        self.assertEqual(code, 1)
        self.assertIn("0 known and 1 quoted lines", output)

    def test_anything_missing_or_damaged_stops(self):
        self.assertEqual(self.diff()[0], 2)  # No commits.
        self.commit({})
        self.assertEqual(self.diff()[0], 2)  # No changes.
        self.commit({"b.rs": self.OURS})
        self.assertEqual(self.diff()[0], 0)
        (self.root / "empty").write_text("\n")
        self.assertEqual(self.diff(str(self.root / "empty"))[0], 2)
        self.assertEqual(self.diff(str(self.root / "absent"))[0], 2)
        self.assertEqual(self.diff(head="0" * 40)[0], 2)
        self.assertEqual(self.diff(base="absent")[0], 2)
        whole = policy.FINGERPRINTS.read_text()
        for damaged in (whole[:-9], "", "{}", "[]", '{"files": [], "lines": {}}', '{"files": ["a"], "lines": {}}',
                        '{"files": ["a"], "lines": {"0123456789abcdef": 1}}', '{"files": "a", "lines": {"0123456789abcdef": 0}}',
                        '{"files": {"0": "a"}, "lines": {"0123456789abcdef": 0}}', '{"files": ["a"], "lines": [["0123456789abcdef", 0]]}', '{"files": ["a"], "lines": {"short": 0}}'):
            policy.FINGERPRINTS.write_text(damaged)
            self.assertEqual(self.diff()[0], 2, damaged[:40])
        policy.FINGERPRINTS.unlink()
        self.assertEqual(self.diff()[0], 2)
        policy.FINGERPRINTS.write_text(whole)
        # A blob that is gone, as in a damaged or partial clone.
        name = policy.git("rev-parse", "work:b.rs")
        self.commit({"c.rs": "let another_ordinary_line_is_here = value;"})
        blob = policy.git("rev-parse", "work:c.rs")
        self.assertNotEqual(name, blob)
        (self.repo / ".git/objects" / blob[:2] / blob[2:]).unlink()
        self.assertEqual(self.diff()[0], 2)

    def test_a_file_that_is_gone_from_the_base_stops(self):
        policy.git("checkout", "-q", "main")
        self.commit({"d.rs": "let another_ordinary_line_is_here = value;"})
        policy.git("checkout", "-q", "-B", "work")
        self.commit({"b.rs": self.OURS})
        self.assertEqual(self.diff()[0], 0)
        blob = policy.git("rev-parse", "main:d.rs")
        (self.repo / ".git/objects" / blob[:2] / blob[2:]).unlink()
        self.assertEqual(self.diff()[0], 2)

    def test_submodules_and_shallow_clones_stop(self):
        self.commit({"b.rs": self.OURS})
        policy.git("clone", "-q", "--depth", "1", "--no-single-branch", self.repo.as_uri(), str(self.root / "shallow"))
        with working_directory(self.root / "shallow"):
            self.assertEqual(self.diff(base="origin/main", head="origin/work")[0], 2)
        policy.git("update-index", "--add", "--cacheinfo", f"160000,{'1' * 40},module")
        policy.git("commit", "-q", "-m", "module")
        self.assertEqual(self.diff()[0], 2)
        (self.repo / ".gitmodules").write_text('[submodule "module"]\n\tpath = module\n\turl = ./x\n\tignore = all\n')
        self.assertEqual(self.diff()[0], 2)


if __name__ == "__main__":
    unittest.main()
