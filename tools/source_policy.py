"""Enforce the source policy in CLAUDE.md for coding agents.

hook         Read a tool call as JSON on stdin. Refuse it if it would fetch the
             source of another Nix implementation. Claude Code and Codex run it.
scan         Check the local transcripts of the sessions that name this
             branch, or the given files. Prints places and counts, no source.
fingerprint  Hash the lines of local source trees, so that scan can recognize
             them later without keeping the text.
"""

import argparse
from collections import defaultdict
from hashlib import blake2b
import html
import json
import os
from pathlib import Path
import re
import subprocess
import sys

FINGERPRINTS = Path(os.environ.get("XDG_DATA_HOME") or Path.home() / ".local/share") / "jdix/source-fingerprints.json"

# Repositories and hosts that serve the source. Releases are binaries.
UPSTREAM = re.compile(
    r"""(?<![\w.-])(?:
        (?:NixOS/nix|DeterminateSystems/nix-src|lix-project/lix|cachix/devenv
          |nix-community/nix-direnv|tvlfyi/(?:tvix|depot)|snix-project/snix)
        (?!\.dev\b)(?![\w-])(?!/releases\b)
      | (?:git|gerrit)\.lix\.systems | (?:code|cs)\.tvl\.fyi | (?:git|cs)\.snix\.(?:dev|systems)
      | (?:docs\.rs|crates\.io)/[^\s"']*(?:tvix|snix|nix-compat)
      | nix(?:Versions\.[\w-]+)?\.src\b
    )""",
    re.I | re.X,
)
TOPIC = re.compile(r"(?<![a-z])(?:nix|nixos|nixpkgs|lix|tvix|snix|devenv|direnv|flakes?|derivations?)(?![a-z])", re.I)
CODE_SEARCH = re.compile(r"\bgh\s+search\s+code\b|\bsearch/code\b|\bgrep\.app\b|\bsourcegraph\.com\b", re.I)
OWN_REPOS = re.compile(r"(?:repo:|--repo[= ]|-R )jdx/|(?:user:|org:|--owner[= ])jdx\b", re.I)
# A command that only names a repository, such as a search in this tree, is fine.
FETCH = re.compile(
    r"""(?:^|[\s;|&(`"'/])(?:
        curl | wget | aria2c | gh | nix | nix-(?:build|shell|env|instantiate|prefetch-[\w-]+)
      | git\s+(?:-\S+\s+(?:\S+\s+)?)*(?:clone|fetch|pull|remote|submodule|archive|ls-remote)
    )(?=\s) | urlopen | urlretrieve | \brequests\.get | \bfetch\(""",
    re.X,
)
ADVICE = (
    "The source policy in CLAUDE.md does not allow this. Use the published manual at nix.dev, "
    "format specifications, nixpkgs expressions, or runs of a released binary."
)


def strings(value):
    if isinstance(value, str):
        yield value
    elif isinstance(value, dict):
        for item in value.values():
            yield from strings(item)
    elif isinstance(value, list):
        for item in value:
            yield from strings(item)


def refusal(tool, tool_input):
    """Say why a tool call is not allowed, or return None."""
    texts = list(strings(tool_input))
    if tool.startswith("mcp__"):
        # Addresses only. A message or a prompt may name a repository.
        texts = [text for text in texts if not re.search(r"\s", text)]
        if isinstance(tool_input, dict):
            texts.append(f"{tool_input.get('owner')}/{tool_input.get('repo')}")
    text = "\n".join(texts)
    if tool == "WebSearch":
        # Results quote pages that nobody has chosen to open.
        return "Web searches about Nix can quote source." if TOPIC.search(text) else None
    shell = tool == "Bash"
    if not shell and tool != "WebFetch" and not tool.startswith("mcp__"):
        return None
    if CODE_SEARCH.search(text) and TOPIC.search(text) and not OWN_REPOS.search(text):
        return "Code searches about Nix can show source."
    found = UPSTREAM.search(text)
    if found and (not shell or FETCH.search(UPSTREAM.sub("", text))):
        return f"{found[0]} serves the source of a Nix implementation."
    return None


def hook():
    call = json.load(sys.stdin)
    reason = refusal(call["tool_name"], call.get("tool_input"))
    if reason:
        print(json.dumps({"hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": f"{reason} {ADVICE}",
        }}))


# Fingerprints. Short lines and lines without punctuation occur everywhere.
SOURCE = {".cc", ".hh", ".c", ".h", ".rs", ".sb", ".y", ".l", ".sh", ".sql", ".nix", ".pl", ".py", ".go", ".proto"}
MINIMUM = 36
PREFIX = re.compile(r"^(?:[\w./+-]*?[:-]?\d+[:\-\t|→ ]+|[+\-> ]\s*)+")


def normal(line):
    return " ".join(line.split())


def digest(line):
    return blake2b(line.encode("utf8", "replace"), digest_size=8).hexdigest()


def candidates(text):
    """Normalized lines, also without the prefixes that grep, diff and cat add."""
    for raw in text.replace("\\n", "\n").replace("\\t", "\t").replace('\\"', '"').split("\n"):
        line = normal(raw)
        if len(line) < MINIMUM:
            continue
        yield line
        prefix = PREFIX.match(line)
        if prefix and len(line) - prefix.end() >= MINIMUM:
            yield line[prefix.end():]
        if "&" in line:
            yield html.unescape(line)


def files(root):
    for directory, names, entries in os.walk(root):
        names[:] = [name for name in names if name not in (".git", "target", "node_modules")]
        for entry in entries:
            path = Path(directory, entry)
            if path.is_file() and not path.is_symlink():
                yield path


def fingerprint(trees, ignored, output):
    known = set()
    for root in ignored:
        for path in files(root):
            text = path.read_text(errors="replace")
            if path.suffix in (".html", ".htm"):
                text = html.unescape(re.sub(r"<[^>]+>", "", text))
            known.update(digest(line.replace("`", "")) for line in candidates(text))
    lines = defaultdict(set)
    for root in map(Path, trees):
        for path in files(root):
            # Flakes everywhere share the lines of a flake.nix.
            if path.name == "flake.nix" or path.suffix not in SOURCE and path.name != "direnvrc":
                continue
            label = f"{root.name}:{path.relative_to(root)}"
            for raw in path.read_text(errors="replace").split("\n"):
                line = normal(raw)
                if len(line) >= MINIMUM and re.search(r"[;{}()=<>:]", line) and digest(line.replace("`", "")) not in known:
                    lines[digest(line)].add(label)
    # Lines spread over many files are boilerplate.
    lines = {key: min(where) for key, where in lines.items() if len({Path(name).name for name in where}) <= 3}
    labels = sorted(set(lines.values()))
    index = {label: i for i, label in enumerate(labels)}
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_text(json.dumps({"files": labels, "lines": {key: index[label] for key, label in lines.items()}}))
    print(f"{len(lines)} lines of {len(labels)} files in {output}")


def git(*args):
    return subprocess.run(["git", *args], check=True, capture_output=True, text=True).stdout.strip()


def transcripts():
    """Sessions of Claude Code and Codex that name this branch or worktree.

    A session can work here from another directory, so its own is not enough.
    """
    root, branch = git("rev-parse", "--show-toplevel"), git("branch", "--show-current")
    main = str(Path(git("rev-parse", "--path-format=absolute", "--git-common-dir")).parent)
    # Every session of the project names the main checkout.
    names = [re.escape(name) for name in (branch, root if root != main else "") if name]
    if not names or branch == "main":
        return
    named = re.compile(rf"(?<![\w-])(?:{'|'.join(names)})(?![\w-])".encode())
    claude = Path(os.environ.get("CLAUDE_CONFIG_DIR") or Path.home() / ".claude")
    codex = Path(os.environ.get("CODEX_HOME") or Path.home() / ".codex")
    for directory in (claude / "projects", codex / "sessions", codex / "archived_sessions"):
        for path in directory.glob("**/*.jsonl"):
            with path.open("rb") as lines:
                if any(named.search(line) for line in lines):
                    yield path


def calls(record):
    """Tool calls in one transcript record, as (tool, input)."""
    message = record.get("message")
    content = message.get("content") if isinstance(message, dict) else None
    for block in content if isinstance(content, list) else []:
        if isinstance(block, dict) and block.get("type") in ("tool_use", "server_tool_use"):
            yield block.get("name", ""), block.get("input")
    payload = record.get("payload")
    if isinstance(payload, dict):
        kind = payload.get("type")
        if kind == "web_search_call":
            yield "WebSearch", payload.get("action")
        elif kind in ("function_call", "custom_tool_call", "local_shell_call"):
            name = payload.get("name", "")
            given = payload.get("arguments") or payload.get("input") or payload.get("action")
            yield name if name.startswith("mcp__") else "Bash", given


def check(path, prints, own):
    """Findings in one transcript, as (line number, description)."""
    names, known = prints
    seen = set()
    with path.open(errors="replace") as lines:
        for number, line in enumerate(lines, 1):
            try:
                record = json.loads(line)
            except ValueError:
                record = {"text": line}
            for tool, given in calls(record):
                if reason := refusal(tool, given):
                    yield number, f"call: {reason}"
            found = defaultdict(set)
            for text in strings(record):
                for candidate in candidates(text):
                    key = digest(candidate)
                    if key in known and key not in own:
                        found[names[known[key]]].add(key)
            keys = set().union(*found.values())
            # One or two lines can be a coincidence. Records repeat each other.
            if len(keys) >= 3 and not keys <= seen:
                seen |= keys
                most = sorted(found, key=lambda name: -len(found[name]))[:3]
                yield number, f"content: {len(keys)} lines known from {', '.join(most)}"


def scan(paths):
    if FINGERPRINTS.exists():
        data = json.loads(FINGERPRINTS.read_text())
        prints = data["files"], data["lines"]
    else:
        print(f"source policy: no {FINGERPRINTS}, so only tool calls are checked", file=sys.stderr)
        prints = [], {}
    paths = [Path(path) for path in paths] or sorted(transcripts())
    if not paths:
        print("source policy: no local transcripts name this branch, so nothing was checked")
        return 1
    # Lines that main already has say nothing about a session.
    own = set()
    if prints[1]:
        listed = subprocess.run(["git", "grep", "-hIE", f".{{{MINIMUM},}}", "origin/main"], capture_output=True)
        own = {digest(line) for line in candidates(listed.stdout.decode("utf8", "replace"))}
    bad = 0
    for path in paths:
        findings = list(check(path, prints, own))
        bad += bool(findings)
        for number, text in findings[:20]:
            print(f"{path}:{number}: {text}")
        if len(findings) > 20:
            print(f"{path}: {len(findings) - 20} more")
    print(f"source policy: {bad} of {len(paths)} transcripts need a review")
    return bool(bad)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("hook")
    commands.add_parser("scan").add_argument("paths", nargs="*")
    prints = commands.add_parser("fingerprint")
    prints.add_argument("trees", nargs="+")
    prints.add_argument("--ignore", action="append", default=[], help="published text, such as the manual")
    prints.add_argument("--output", type=Path, default=FINGERPRINTS)
    args = parser.parse_args()
    if args.command == "hook":
        return hook()
    if args.command == "scan":
        return scan(args.paths)
    return fingerprint(args.trees, args.ignore, args.output)


if __name__ == "__main__":
    sys.exit(main())
