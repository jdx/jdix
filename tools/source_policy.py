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
from urllib.parse import unquote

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
CODE_SEARCH = re.compile(r"\bgh\s+search\s+code\b|\bsearch/code\b|\bgrep\.app\b|\bsourcegraph\.com\b"
                         r"|\bgithub\.com/search\?\S*\btype=code\b", re.I)
CODE_SEARCH_TOOL = re.compile(r"search_?code|code_?search", re.I)
# The flags of gh take lists, such as --repo a/b,c/d.
SCOPES = re.compile(r"""(?:\b(?:repo|user|org):|--(?:repo|owner)[= ]|(?<!\S)-R[= ]?)["']?((?:,[\s"']*|[^\s"'`,;|&+)])+)""", re.I)
# Release files are binaries, but --archive downloads the source. A command
# inside this one, as in $(...) or <(...), is not part of the match.
RELEASE = re.compile(r"""\bgh\s+release\s+(?:download|view|list)\b(?:[<>][&|]|&>|(?![$<>]\()[^;|&`()\n])*""")
ARCHIVE = re.compile(r"""(?:^|[\s"'=(`])(?:--archive|-[a-z]*A)""")
# Commands that can put a flag in a variable or a substitution. An assignment
# before a command, as in LANG=C grep, only sets the environment of that command.
HOLDS = re.compile(r"""\s*(?:(?:echo|printf|export|local|readonly|declare)\s|-
    |(?:\w+\+?=(?:'[^']*'|"(?:\\.|[^"\\])*"|\\.|[^\s'"\\])*(?:\s+|$))+(?:$|[#]|\d*[<>]))""", re.S | re.X)
# A quoted script, as in bash -c '...' or ssh host '...'.
QUOTED = re.compile(r"""'([^']*)'|"((?:\\.|[^"\\])*)\"""", re.S)
SCRIPT = re.compile(r"\b(?:gh|curl|wget)\s")
# A command that only names a repository, such as a search in this tree, is fine.
FETCH = re.compile(
    r"""(?:^|[\s;|&(`"'/])(?:
        curl | wget | aria2c | gh | nix | nix-(?:build|shell|env|instantiate|prefetch-[\w-]+)
      | git\s+(?:-\S+\s+(?:\S+\s+)?)*(?:clone|fetch|pull|remote|submodule|archive|ls-remote)
    )(?=\s) | \bxargs\s[^;]*\b(?:curl|wget)(?=;|$) | urlopen | urlretrieve | \brequests\.get | \bfetch\(""",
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


def commands(text):
    """The commands of a shell script. A substitution is a command of its own."""
    done, stack = [], [["", "", ""]]  # The text, the open quote and the end of each open command.
    for token in re.findall(r"\\.|[<>][&|]|&>|.", text, re.S):
        frame = stack[-1]
        written, quote, end = frame
        if quote == "#" and token[-1] == "\n":
            frame[1] = quote = ""
            token = "\n"
        if quote in ("'", "#"):
            if token[-1] == quote == "'":
                frame[1] = ""
        elif token == "`" and end != "`" or token == "(" and (not quote or written.endswith("$")):
            frame[0] += "$" if token == "`" else ""
            stack.append(["", "", {"`": "`", "(": ")"}[token]])
            continue
        elif token == end and not quote:
            done.append(stack.pop()[0])
            continue
        elif token == '"':
            frame[1] = "" if quote else token
        elif not quote:
            if token in ";|&\n":
                done.append(written)
                frame[0] = ""
                continue
            if token == "'" or token == "#" and (not written or written[-1].isspace()):
                frame[1] = token
        frame[0] += token
    if any(quote in ("'", '"') for _, quote, _ in stack):
        # Not a script that this can follow, so ignore the quotes.
        return re.split(r"[;|&\n()`]", text)
    return done + [written for written, _, _ in stack]


def all_commands(text):
    """The commands of a shell script and of the scripts quoted in it."""
    for command in commands(text):
        if CODE_SEARCH.search(QUOTED.sub("''", command)):
            # What it quotes is a query, which can hold the scope.
            yield command
            continue
        scripts = []

        def take(match):
            body = match[1] if match[1] is not None else re.sub(r"\\(.)", r"\1", match[2], flags=re.S)
            if not SCRIPT.search(body):
                return match[0]
            scripts.append(body)
            return "''"

        yield QUOTED.sub(take, command)
        for script in scripts:
            yield from all_commands(script)


def without_release(command, parts):
    """One of these commands, less a release command that only gets binaries."""
    # A variable or a substitution can hold the flag. Others have their own -A.
    archive = ARCHIVE.search(command) or "$" in command and any(
        "--archive" in part or HOLDS.match(part) and ARCHIVE.search(part) for part in parts)
    return command if archive else RELEASE.sub("", command)


def in_scope(search):
    """Whether a code search only covers repositories of jdx."""
    # Several scopes in one query add up.
    scopes = [scope for value in SCOPES.findall(search) for scope in value.split(",")]
    return {scope.strip(" \"'").split("/")[0].lower() for scope in scopes} == {"jdx"}


def refusal(tool, tool_input):
    """Say why a tool call is not allowed, or return None."""
    fields = tool_input if isinstance(tool_input, dict) else {}
    if tool == "Bash" and fields:
        # This says what the command does, and does not run.
        tool_input = {key: value for key, value in fields.items() if key != "description"}
    # The prompt of a WebFetch may name a repository.
    texts = list(strings(fields.get("url") if tool == "WebFetch" else tool_input))
    if CODE_SEARCH_TOOL.search(tool) and TOPIC.search("\n".join(texts)) and not in_scope("\n".join(texts)):
        return "Code searches about Nix can show source."
    if tool.startswith("mcp__"):
        # Addresses only. A message or a prompt may name a repository.
        texts = [text for text in texts if not re.search(r"\s", text)]
        texts.append(f"{fields.get('owner')}/{fields.get('repo')}")
    text = unquote("\n".join(texts))
    if tool == "WebSearch":
        # Results quote pages that nobody has chosen to open.
        return "Web searches about Nix can quote source." if TOPIC.search(text) else None
    shell = tool == "Bash"
    if shell:
        # The shell joins such lines before it reads the command.
        text = re.sub(r"(?<!\\)((?:\\\\)*)\\\n", r"\1", text)
    if not shell and tool != "WebFetch" and not tool.startswith("mcp__"):
        return None
    parts = list(all_commands(text)) if shell else [text]
    if TOPIC.search(text):
        for part in parts:
            # Several searches can remain in one part. Each needs a scope.
            starts = [match.start() for match in CODE_SEARCH.finditer(part)]
            if not all(in_scope(part[start:end]) for start, end in zip(starts, [*starts[1:], None])):
                return "Code searches about Nix can show source."
    if shell:
        text = ";".join(without_release(part, parts) for part in parts)
    found = UPSTREAM.search(text)
    if found and (not shell or FETCH.search(UPSTREAM.sub("", text))):
        return f"{found[0]} serves the source of a Nix implementation."
    return None


def hook():
    try:
        call = json.load(sys.stdin)
        reason = refusal(call["tool_name"], call.get("tool_input"))
    except Exception as error:
        # The agents run a call whose hook fails, so refuse it instead.
        reason = f"The hook could not check this call ({type(error).__name__})."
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
    lines = text.split("\n")
    # A result can hold encoded JSON. Source can hold the same escapes, so try both.
    for raw in list(lines):
        decoded = raw.replace("\\n", "\n").replace("\\t", "\t").replace('\\"', '"')
        if decoded != raw:
            lines += decoded.split("\n")
    for raw in lines:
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
    # Replace the file in one step, because a scan may be reading it.
    partial = output.with_name(f"{output.name}.{os.getpid()}")
    partial.write_text(json.dumps({"files": labels, "lines": {key: index[label] for key, label in lines.items()}}))
    partial.replace(output)
    print(f"{len(lines)} lines of {len(labels)} files in {output}")


def git(*args):
    return subprocess.run(["git", *args], check=True, capture_output=True, text=True).stdout.strip()


def rollouts():
    """All transcripts of Codex."""
    codex = Path(os.environ.get("CODEX_HOME") or Path.home() / ".codex")
    return [path for name in ("sessions", "archived_sessions") for path in (codex / name).glob("**/*.jsonl")]


def with_subagents(paths):
    """These transcripts and those of their subagents, at any depth."""
    # Codex writes a subagent to a file of its own, whose name ends with its ID.
    children = defaultdict(list)
    for path in rollouts():
        with path.open(errors="replace") as lines:
            try:
                parent = json.loads(next(lines, ""))["payload"]["parent_thread_id"]
            except (ValueError, KeyError, TypeError):
                continue
            children[parent].append(path)
    found, waiting = set(), list(paths)
    while waiting:
        path = waiting.pop()
        if path not in found:
            found.add(path)
            waiting += path.with_suffix("").glob("**/*.jsonl")
            waiting += children.get(path.stem[-36:], [])
    return found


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
    for path in [*(claude / "projects").glob("**/*.jsonl"), *rollouts()]:
        with path.open("rb") as lines:
            if any(named.search(line) for line in lines):
                yield path


SHELLS = {"exec_command", "write_stdin", "shell", "shell_command", "local_shell"}


def code_calls(code):
    """Tool calls in the code that Codex runs, as (tool, input)."""
    # A patch only edits files.
    code = re.sub(r"\*\*\* Begin Patch.*?\*\*\* End Patch", "", code, flags=re.S)
    yield "Bash", code
    for _, _, command in re.findall(r"""\b(cmd|command)["']?\s*:\s*(["'`])(.*?)(?<!\\)\2""", code, re.S):
        yield "Bash", re.sub(r"\\(.)", lambda match: {"n": "\n", "t": "\t"}.get(match[1], match[1]), command, flags=re.S)
    parts = re.split(r"\btools(?:\.|\[[\"'])(?=mcp__|web__)(\w+)", code)
    for tool, rest in zip(parts[1::2], parts[2::2]):
        rest = re.split(r"\btools[.\[]", rest)[0]
        pairs = re.findall(r"""(\w+)["']?\s*:\s*(["'`])(.*?)(?<!\\)\2""", rest, re.S)
        # Keys can repeat, as in a list of queries.
        given = {"all": [value for _, _, value in pairs], **{key: value for key, _, value in pairs}}
        if tool.startswith("web__"):
            yield "WebSearch", [value for key, _, value in pairs if key == "q"]
            tool = "mcp__web"
        yield tool, given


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
            name = payload.get("name") or "local_shell"
            if str(payload.get("namespace")).startswith("mcp__"):
                name = f"{payload['namespace']}__{name}"
            given = payload.get("arguments") or payload.get("input") or payload.get("action")
            if name == "exec" and isinstance(given, str):
                yield from code_calls(given)
                return
            if isinstance(given, str):
                try:
                    given = json.loads(given)
                except ValueError:
                    pass
            yield "Bash" if name in SHELLS else name, given


def records(path):
    """Records of a transcript and the large results stored beside it, as (place, record)."""
    with path.open(errors="replace") as lines:
        for number, line in enumerate(lines, 1):
            try:
                yield number, json.loads(line)
            except ValueError:
                yield number, {"text": line}
    for result in sorted(path.with_suffix("").glob("tool-results/*")):
        data = result.read_bytes() if result.is_file() else b""
        # Skip images.
        if b"\0" not in data:
            yield result.name, {"text": data.decode("utf8", "replace")}


def check(path, prints, own):
    """Findings in one transcript, as (place, description)."""
    names, known = prints
    seen, total = set(), defaultdict(set)
    for place, record in records(path):
        for tool, given in calls(record) if isinstance(record, dict) else ():
            if reason := refusal(tool, given):
                yield place, f"call: {reason}"
        found = defaultdict(set)
        for text in strings(record):
            for candidate in candidates(text):
                key = digest(candidate)
                if key in known and key not in own:
                    found[names[known[key]]].add(key)
                    total[names[known[key]]].add(key)
        keys = set().union(*found.values())
        # One or two lines can be a coincidence. Records repeat each other.
        if len(keys) >= 3 and not keys <= seen:
            seen |= keys
            most = sorted(found, key=lambda name: -len(found[name]))[:3]
            yield place, f"content: {len(keys)} lines known from {', '.join(most)}"
    # Source can also arrive a line or two at a time.
    for name, keys in total.items():
        if len(keys) >= 3 and not keys <= seen:
            yield "all", f"content: {len(keys)} lines known from {name}, over several records"


def scan(paths):
    if FINGERPRINTS.exists():
        data = json.loads(FINGERPRINTS.read_text())
        prints = data["files"], data["lines"]
    else:
        print(f"source policy: no {FINGERPRINTS}, so only tool calls are checked", file=sys.stderr)
        prints = [], {}
    # The subagents of a session count too, whatever they name.
    paths = sorted(with_subagents([Path(path) for path in paths] or transcripts()))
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
        # Content comes first, so that the limit below can't hide it.
        findings = sorted(check(path, prints, own), key=lambda finding: not finding[1].startswith("content"))
        bad += bool(findings)
        content = sum(text.startswith("content") for _, text in findings)
        # Name clean transcripts too, to show which sessions were checked.
        print(f"{path}: {content} content, {len(findings) - content} call")
        for place, text in findings[:20]:
            print(f"{path}:{place}: {text}")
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
