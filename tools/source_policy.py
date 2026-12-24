"""Enforce the source policy in CLAUDE.md for coding agents.

hook         Read a tool call as JSON on stdin. Refuse it if it would fetch the
             source of another Nix implementation. Claude Code and Codex run it.
scan         Check the local transcripts of the sessions that name this
             branch, or the given files. Prints places and counts, no source.
diff         Check the lines that the commits of a branch add, their messages
             and given texts, such as that of a pull request.
fingerprint  Hash the lines of local source trees, so that scan can recognize
             them later without keeping the text.
"""

import argparse
from collections import defaultdict, namedtuple
from hashlib import blake2b
import html
import json
import os
from pathlib import Path
import re
import subprocess
import sys
from urllib.parse import parse_qsl, unquote, urlencode, urlsplit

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


def scopes_in(search):
    # Several scopes in one query add up.
    return {scope.strip(" \"'").lower() for value in SCOPES.findall(search) for scope in value.split(",")}


def in_scope(search):
    """Whether a code search only covers repositories of jdx, for commands that simple_commands() can't follow."""
    # A quote inside of quotes makes a scope a text to search for, and so do quotes around an option.
    if re.search(r"""[$`]|-(?:repo|user|org):|\b(?:OR|NOT)\b|\\"|%22|'[^']*"[^']*'""", search):
        return False
    if any(re.search(r"\s(?:--(?:repo|owner)|-R)", " " + "".join(found)) for found in QUOTED.findall(search)):
        return False
    return {scope.split("/")[0] for scope in scopes_in(search)} == {"jdx"}


# What a code search may not cover, even if it is named: owners of an
# implementation or a known fork, unless they name another repository of
# theirs, and repositories with such a name.
OWNERS = set("""nixos determinatesystems lix-project cachix nix-community tvlfyi snix-project nixlayeredstore haskell-nix
                edolstra tweag hercules-ci obsidiansystems roberth ericson2314 thufschmitt puffnfresh flokli tazjin
                guix-mirror""".split())
SOURCES = re.compile(r"""nix(?:-src|-fork|-cpp|cpp)? | (?:.*[-_.])?(?:lix|tvix|snix|hnix|devenv|nix-direnv|nix-compat|nix-src)(?:[-_.].*)?
                         | depot | guix | nixd | nil | rnix(?:-parser)? | harmonia""", re.X)


def limited(scopes):
    """Whether these are scopes for a code search, and none covers the source of an implementation."""
    for scope in scopes or ():
        scope = scope.lower()
        owner, _, name = scope.partition("/")
        if not re.fullmatch(r"[a-z0-9][a-z0-9-]*(?:/[a-z0-9_.-]+)?", scope) or not name and owner in OWNERS:
            return False
        # This one is a crate for Unix.
        if scope != "nix-rust/nix" and (SOURCES.fullmatch(re.sub(r"\.git$", "", name)) or UPSTREAM.search(scope)):
            return False
    return bool(scopes)


def scopes_of(query):
    """The repositories and owners that a GitHub query names, or None if they may not limit all of it."""
    bare = re.sub(r'"(?:\\.|[^"\\])*"', ' "" ', query)
    if bare.count('"') % 2 or re.search(r"(?<!\w)(?:OR|AND|NOT)(?!\w)|[()|\0]", bare, re.I):
        return None
    scopes = []
    for word in re.split(r"[ \t\r\n]+", bare):
        qualifier = re.fullmatch(r"(-?)(repo|user|org):(.*)", word, re.I | re.S)
        if not qualifier:
            # Something in a regular expression or inside of a word is no scope. A saved search can hold anything.
            if word.startswith("/") or re.search(r"(?:repo|user|org|enterprise|saved|fork):", word, re.I):
                return None
        elif not qualifier[1]:
            if (qualifier[2].lower() == "repo") != ("/" in qualifier[3]):
                return None
            scopes.append(qualifier[3])
    return scopes


def scopes_of_url(url):
    """The same for the address of a code search on GitHub."""
    try:
        parts = urlsplit(url)
        fields = parse_qsl(parts.query, keep_blank_values=True, strict_parsing=True)
    except ValueError:
        return None
    given, place = dict(fields), (parts.netloc.lower(), parts.path)
    if (parts.scheme not in ("http", "https") or len(given) != len(fields) or re.search(r"[\s\0{}\[\]\\]", url)
            or place != ("api.github.com", "/search/code") and (place != ("github.com", "/search") or given.get("type") != "code")
            or not given.keys() <= {"q", "type", "p", "page", "per_page", "sort", "order"}):
        return None
    return scopes_of(given.get("q", ""))


def options(words, valued, plain):
    """(option, value) for these words, with None as the option of an argument, or None if an option is unknown."""
    found, words = [], list(words)
    while words:
        word = words.pop(0)
        if word == "--":
            return found + [(None, rest) for rest in words]
        name = word.partition("=")[0] if word.startswith("--") else word[:2]
        if not word.startswith("-") or word == "-":
            if word.startswith("\0"):
                return None  # A variable can hold options too.
            found.append((None, word))
        elif name in valued:
            value = word[len(name):].removeprefix("=")
            if word == name:
                if not words:
                    return None
                value = words.pop(0)
            found.append((name, value))
        elif word not in plain and (word.startswith("--") or not all(f"-{letter}" in plain for letter in word[1:])):
            return None
    return found


def limited_search(words):
    """Whether this command is one code search on GitHub that only covers named repositories without such source."""
    while words and re.fullmatch(r"(?:GH_PAGER|PAGER|NO_COLOR|LANG|LC_ALL)=[^\0]*", words[0]):
        words = words[1:]
    if words[:3] == ["gh", "search", "code"]:
        return limited(scopes_of_gh(words[3:]))
    if words[:2] == ["gh", "api"]:
        found = options(words[2:], {"-X", "--method", "-H", "--header", "-f", "--raw-field", "-F", "--field", "-q", "--jq", "-t", "--template"},
                        {"--paginate", "-i", "--include", "--slurp"})
        fields = [value.partition("=") for option, value in found or () if option in ("-f", "--raw-field", "-F", "--field")]
        other = any(value.upper() != "GET" for option, value in found or () if option in ("-X", "--method"))
    elif words[:1] == ["curl"]:
        found = options(words[1:], {"-H", "--header", "--data-urlencode", "-m", "--max-time", "-o", "--output"},
                        {"-s", "-S", "-f", "-g", "-G", "-L", "--silent", "--show-error", "--fail", "--get", "--globoff", "--location"})
        fields = [value.partition("=") for option, value in found or () if option == "--data-urlencode"]
        # Without -G, the fields are no part of the address.
        other = fields and not any(re.fullmatch(r"--get|-[sSfgL]*G[sSfgLG]*", word) for word in words)
        other = other or any(option in ("-H", "--header") and value.startswith("@") for option, value in found or ())
    else:
        return False
    places = [value for option, value in found or () if option is None]
    # With @, a field comes from a file.
    if other or len(places) != 1 or not all(re.fullmatch(r"\w+", name) and equals and not value.startswith("@") and "\0" not in value
                                            for name, equals, value in fields):
        return False
    place, _, query = places[0].partition("?")
    if words[0] == "gh" and place in ("search/code", "/search/code"):
        place = "https://api.github.com/search/code"
    query = "&".join(filter(None, [query, urlencode([(name, value) for name, _, value in fields])]))
    return limited(scopes_of_url(f"{place}?{query}"))


def scopes_of_gh(words):
    """The same for the arguments of gh search code."""
    unscoped = {"--jq", "-q", "--json", "--template", "-t"}
    found = options(words, unscoped | {"--extension", "--filename", "--language", "--limit", "-L", "--match", "--owner", "--repo", "-R", "--size"},
                    {"--web", "-w"})
    scopes = []
    for option, value in found or ():
        named = []
        if option in ("--repo", "-R", "--owner"):
            named = [entry.strip(" ") for entry in value.split(",")]
            if any((option == "--owner") == ("/" in entry) for entry in named):
                return None
        elif option in unscoped:
            pass
        elif option:
            # gh writes these into the query.
            named = None if re.search(r"[\s:\0\"]", value) else []
        elif not re.search(r"\s", value):
            named = scopes_of(value if ":" in value else re.sub(r"[()|]", " ", value))
        elif re.search(r"(?:repo|user|org|enterprise|saved|fork):", value, re.I):
            # gh puts quotes around a word with spaces, but only after its first colon.
            named = scopes_of(value) if re.fullmatch(r'[^:"]* (?:repo|user|org):[^\s:"]+', value, re.I) else None
        elif re.search(r"(?<!\w)(?:OR|AND|NOT)(?!\w)|[\0\"]", value, re.I):
            named = None
        if named is None:
            return None
        scopes += named
    return scopes


# A simple command: its words as the shell passes them, its text, and whether
# it writes to a file. Zero bytes stand for what a word gets from a variable or
# from file names.
Command = namedtuple("Command", "words text writes")
KEYWORDS = set("if then else elif fi for foreach while until repeat do done case esac select function time coproc end nocorrect noglob ! [[ -".split())
REDIRECT = re.compile(r"&>>|&>|>>|>\||>&|>|<&|<")
VARIABLE = re.compile(r"\$(?:\{\w+\}|\w+|[?#@*$!-])")


def variable(script, at):
    """The text of a plain variable here, "" if the $ is only a sign, or None for anything else, such as a substitution."""
    found = VARIABLE.match(script, at)
    if found:
        # $_ is the last word of the command before.
        return None if found[0] in ("$_", "${_}") else found[0]
    return None if script[at + 1:at + 2] in ("(", "{", "[") else ""


def simple_commands(script):
    """The pipelines of a script that only has simple commands, or None if it has anything else.

    None doesn't mean that something is wrong, only that nobody knows here what runs."""
    if "\0" in script or "\r" in script:
        return None
    pipelines, words, word, target, writes, at, start = [[]], [], None, None, False, 0, 0
    # A line end after the script ends its last command too.
    script += "\n"
    while at < len(script):
        char, after = script[at], script[at + 1:at + 2]
        separator = char in ";\n|&" and script[at:at + 2] != "&>"
        # The end of a word.
        if (char in " \t<>" or separator) and word is not None:
            if target:
                writes |= not (target[0] == "<" or word == "/dev/null" or target == ">&" and re.fullmatch(r"\d|-", word))
                target = None
            elif not (char in "<>" and re.fullmatch(r"[0-9]", word) and re.search(r"(?:^|[\s;|&])\d$", script[:at])):
                words.append(word)  # The number before a > is no word.
            word = None
        if char == "#" and word is None:
            script = script[:at] + script[script.index("\n", at):]
            continue
        if separator:
            pipe = char == "|" and after != "|"
            if target or script[at:at + 2] in (";;", ";&", ";|"):
                return None
            if words:
                if words[0] in KEYWORDS:
                    return None
                pipelines[-1].append(Command(words, script[start:at], writes))
            elif writes or char != "\n":
                return None
            # A line can end after a | too.
            if pipe:
                pipelines[-1].append(None)
            elif not (char == "\n" and pipelines[-1][-1:] == [None]):
                pipelines.append([])
            words, writes = [], False
            at += 2 if script[at:at + 2] in ("||", "&&", "|&") else 1
            start = at
        elif char in "<>&":
            sign = REDIRECT.match(script, at)[0]
            if target or script[at:at + 2] in ("<<", "<>", "<(", ">(", "<&"):
                return None
            target = sign
            at += len(sign)
        elif char in "()`{}":
            return None
        elif char == "'":
            end = script.find("'", at + 1)
            if end < 0:
                return None
            word = (word or "") + script[at + 1:end]
            at = end + 1
        elif char == '"':
            word = word or ""
            at += 1
            while script[at:at + 1] != '"':
                if at >= len(script) or script[at] == "`":
                    return None
                name = variable(script, at) if script[at] == "$" else ""
                if name is None:
                    return None
                if script[at] == "\\" and script[at + 1:at + 2] in ('"', "\\", "$", "`", "\n"):
                    word += script[at + 1].strip("\n")
                    at += 2
                else:
                    word += "\0" if name else script[at]
                    at += len(name) or 1
            at += 1
        elif char == "$":
            name = variable(script, at)
            if name is None or after in ("'", '"'):
                return None
            word = (word or "") + ("\0" if name else "$")
            at += len(name) or 1
        elif char == "\\":
            word = (word or "") + after if after != "\n" else word
            at += 2
        else:
            if char not in " \t":
                word = (word or "") + ("\0" if char in "*?[" else char)
            at += 1
    if target or word is not None or pipelines[-1]:
        return None
    return [[command for command in pipeline if command] for pipeline in pipelines if pipeline]


# These can use the text of other commands, or change what a name stands for.
STATEFUL = set(". source eval alias unalias trap exec hash enable builtin autoload functions fc history set setopt shopt emulate zmodload".split())
# These run a program that a file, their input or an argument names.
RUNNERS = re.compile(r"(?:.*/)?(?:xargs|parallel|\w*sh|env|sudo|doas|nohup|setsid|timeout|watch|find|fd|[gmn]?awk|python[\d.]*|perl|ruby|node|deno|bun|php|lua|make|just|mise|uv)")
READERS = set("cat head tail wc nl cut tr sort uniq jq comm diff cmp sed grep egrep fgrep rg".split())
PRINTERS = set("echo printf true false : test ls stat basename dirname pwd date sleep sha256sum".split())
# Long options that don't start a program or write a file.
LONG = re.compile(r"""--(?:include|exclude|exclude-dir|line-number|no-messages|colou?r|count|files-with-matches|files-without-match|glob|type|max-count
    |context|after-context|before-context|fixed-strings|extended-regexp|perl-regexp|ignore-case|only-matching|invert-match|word-regexp|recursive
    |no-filename|with-filename|text|quiet|hidden|no-ignore|heading|no-heading|lines|bytes|raw-output|arg|unique|reverse|numeric-sort|unified|brief
    |message|oneline|format|grep|author|since|until|all|amend|no-edit|stat|name-only|short|porcelain|branch)?(?:=.*)?""", re.S | re.X)


def program(command):
    """The words from the name of the program on."""
    words = command.words
    while words and re.match(r"\w+\+?=", words[0]):
        words = words[1:]
    return words[1:] if words[:1] == ["command"] else words


def only_mentions(command):
    """Whether a command only reads local files or prints its words, so that nothing in it is fetched or run."""
    words = program(command)
    if command.writes or not words or re.match(r"\w+\+?=", command.words[0]):
        return False
    name, rest = words[0], words[1:]
    if name == "gh":
        # These send text to GitHub, and the answer is an address.
        return rest[:1] in (["pr"], ["issue"]) and rest[1:2] in (["create"], ["comment"], ["edit"])
    if name == "git":
        rest = rest[2:] if rest[:1] == ["-C"] else rest
        # git grep -O opens a pager.
        if rest[:1] not in (["commit"], ["grep"], ["log"], ["status"], ["add"]) or any(re.match(r"-[A-Za-z]*O", word) for word in rest):
            return False
    elif name not in READERS | PRINTERS:
        return False
    if name in ("echo", ":", "test"):
        return True
    # A variable can hold an option.
    if any(re.match(r"\0(?!/)", word) or word.startswith("--") and not LONG.fullmatch(word) for word in rest):
        return False
    short = "".join(re.findall(r"(?<!\S)-(\w+)", " ".join(word for word in rest if not re.search(r"\s", word))))
    return {
        "sed": lambda: len(rest) > 1 and rest[0] == "-n" and re.fullmatch(r"\d+(?:,(?:\d+|\$))?p", rest[1]) and not short[1:],
        "sort": lambda: not re.search(r"[oT]", short),
        "uniq": lambda: all(word.startswith("-") for word in rest),
        "printf": lambda: not rest or not rest[0].startswith("-"),
        "date": lambda: "s" not in short,
    }.get(name, lambda: True)()


def in_clone(command):
    """The repository of an implementation if this command reads in a directory that is called like it, or None."""
    words = program(command)
    places = words[1:] if words[:1] in (["cd"], ["pushd"]) else []
    if words[:1] == ["git"]:
        places = [place for option, place in zip(words, words[1:]) if option == "-C"]
        places += [word.partition("=")[2] for word in words if re.match(r"--(?:git-dir|work-tree)=", word)]
    if words[:1] and words[0] in READERS:
        # Others can be a pattern.
        places = [word for word in words[1:] if re.match(r"[/~\0]|\.\.?/", word)]
    found = [UPSTREAM.search(place) for place in places if not re.search(r"\s", place)]
    return next((match[0] for match in found if match), None)


def remaining(script):
    """What is left of a script without the commands that fetch nothing and the code searches that are limited."""
    pipelines = simple_commands(script)
    if pipelines is None or "/proc" in script or re.search(r"(?<!\w)PATH=", script):
        return script
    names = [(program(command) or [""])[0] for pipeline in pipelines for command in pipeline]
    # A commit or an issue can hold a text for a later command of this script.
    if any(name.startswith("\0") or name in STATEFUL or RUNNERS.fullmatch(name) for name in names):
        return script
    left = []
    for pipeline in pipelines:
        kept, silent = [], True
        for command in reversed(pipeline):
            # What it prints must not get to a program that could run it.
            silent = silent and only_mentions(command)
            if not silent and not limited_search(command.words):
                kept.insert(0, command.text)
        left += [" | ".join(kept)] if kept else []
    return "\n".join(left)


# Sites with documentation. Results come from their subdomains too, and posts of
# the forum can quote source. The scan finds known lines in results.
SITES = {"nix.dev", "nixos.org", "wiki.nixos.org", "discourse.nixos.org"}
CONTAINER = re.compile(r"(?<![\w-])(?:docker|podman|nerdctl|buildah|skopeo|crane)\s")
HARNESS = " To compare with the released Nix, use the harness in crates/jdix-nix-runtime/tests/differential."


def limited_tool(tool, fields):
    """Whether this call of a GitHub tool is a code search that only covers named repositories without such source."""
    query = [fields[key] for key in ("query", "q") if key in fields]
    known = {"query", "q", "sort", "order", "page", "perPage", "per_page", "minimal_output"}
    return ("github" in tool.lower() and fields.keys() <= known and len(query) == 1 and isinstance(query[0], str)
            and limited(scopes_of(query[0])))


def answers(tool, tool_input):
    """The texts with which the hook refuses a call, now and in earlier versions."""
    reason = refusal(tool, tool_input)
    return {f"{text} {ADVICE}" for text in (reason, reason.replace(HARNESS, ""))} if reason else set()


def refusal(tool, tool_input):
    """Say why a tool call is not allowed, or return None."""
    fields = tool_input if isinstance(tool_input, dict) else {}
    if tool == "Bash" and fields:
        # This says what the command does, and does not run.
        tool_input = {key: value for key, value in fields.items() if key != "description"}
    # The prompt of a WebFetch may name a repository.
    texts = list(strings(fields.get("url") if tool == "WebFetch" else tool_input))
    if CODE_SEARCH_TOOL.search(tool) and not limited_tool(tool, fields):
        searched = "\n".join(texts)
        if TOPIC.search(searched) or any(scope and not limited([scope]) for scope in scopes_in(searched)):
            return "Code searches about Nix can show source."
    if tool.startswith("mcp__"):
        # Addresses only. A message or a prompt may name a repository.
        texts = [text for text in texts if not re.search(r"\s", text)]
        texts.append(f"{fields.get('owner')}/{fields.get('repo')}")
    text = unquote("\n".join(texts))
    if tool == "WebSearch":
        # Results quote pages that nobody has chosen to open.
        sites = fields.get("allowed_domains")
        limits = isinstance(sites, list) and sites and all(isinstance(site, str) and site in SITES for site in sites) and not fields.get("blocked_domains")
        return "Web searches about Nix can quote source." if TOPIC.search(text) and not limits else None
    shell = tool == "Bash"
    if shell:
        if len(texts) == 1:
            for command in sum(simple_commands(texts[0]) or [], []):
                if clone := in_clone(command):
                    return f"{clone} serves the source of a Nix implementation."
                if (program(command)[:1] in (["gh"], ["curl"]) and CODE_SEARCH.search(unquote(" ".join(command.words)))
                        and TOPIC.search(unquote(texts[0])) and not only_mentions(command) and not limited_search(command.words)):
                    return "Code searches about Nix can show source."
            text = unquote(remaining(texts[0]))
        # The shell joins such lines before it reads the command.
        text = re.sub(r"(?<!\\)((?:\\\\)*)\\\n", r"\1", text)
    if not shell and tool != "WebFetch" and not tool.startswith("mcp__"):
        return None
    # An address of a limited search has no source, but a text beside it could.
    parts = list(all_commands(text)) if shell else [unquote(part) for part in texts if not limited(scopes_of_url(part))]
    topic = TOPIC.search(text)
    for part in parts:
        # Several searches can remain in one part. Each needs a scope.
        starts = [match.start() for match in CODE_SEARCH.finditer(part)]
        for start, end in zip(starts, [*starts[1:], None]):
            search = part[start:end]
            if topic and not in_scope(search) or any(re.match(r"[\w-]+(?:/|$)", scope) and not limited([scope]) for scope in scopes_in(search)):
                return "Code searches about Nix can show source."
    if shell:
        text = ";".join(without_release(part, parts) for part in parts)
    found = UPSTREAM.search(text)
    if found and (not shell or FETCH.search(UPSTREAM.sub("", text))):
        return f"{found[0]} serves the source of a Nix implementation." + (HARNESS if shell and CONTAINER.search(text) else "")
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


# Error traces quote files that are built into Nix. Such a file has no path that
# a project could have, and the lines after the position start with a number.
BUILT_IN = re.compile(
    r"""(?:<nix/[\w./+-]+> | «nix-internal»[\w./+-]* | /share/nix/corepkgs/[\w./+-]+
      | (?<![\w.»/-])//?(?:builtin/[\w./+-]+|derivation(?:-internal)?\.nix)) :\d+
      | \(\d+:\d+\)\ in\ file:\ (?:<nix/|/\S*/share/nix/corepkgs/|//?builtin/)""",
    re.X,
)
QUOTE = re.compile(r"^[^|]*?(?<!\w)\d+\|(.*)$")
COLOR = re.compile(r"(?:\x1b|\\u001b|\\x1b|\\033|\\e)\[[0-9;]*m", re.I)


def quotes(text):
    """The digests of lines that error traces in this text quote from built-in files."""
    if not re.search(r"\d\|", text):
        return
    # Such a text can also be JSON in JSON, or HTML.
    text = re.sub(r"\\+u([0-9a-f]{4})", lambda match: chr(int(match[1], 16)), text, flags=re.I)
    text = COLOR.sub("", html.unescape(text))
    if not BUILT_IN.search(text):
        return
    inside = blank = False
    for line in re.split(r"\n|\\+n", text):
        quote = QUOTE.match(line) if inside else None
        if quote:
            blank = True
            if normal(quote[1]):
                yield digest(normal(quote[1]))
        elif BUILT_IN.search(line):
            inside, blank = True, False
        elif inside and not blank and not line.strip():
            # Older traces have an empty line after the position.
            blank = True
        else:
            inside = False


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


# The kind is content, trace or call. The keys are the digests of the lines or
# the call that it is about.
Finding = namedtuple("Finding", "place kind text keys")
# One or two lines of a transcript record can be a coincidence. The changes of a
# branch are ours and far fewer, so two lines in all of them together are enough.
# Over all commits of 848 merged pull requests, 26 had one such line, 4 had two
# and one had three.
ENOUGH = 3
ENOUGH_CHANGES = 2


def check(path, prints, own):
    """Findings in one transcript."""
    names, known = prints
    seen, total, searches = set(), defaultdict(set), set()
    for place, record in records(path):
        for tool, given in calls(record) if isinstance(record, dict) else ():
            if reason := refusal(tool, given):
                yield Finding(place, "call", reason, {digest(json.dumps([tool, given], sort_keys=True))})
        message = record.get("message") if isinstance(record, dict) else None
        content = message.get("content") if isinstance(message, dict) else None
        blocks = [block for block in content if isinstance(block, dict)] if isinstance(content, list) else []
        searches |= {block.get("id") for block in blocks if block.get("name") == "WebSearch"}
        # Nobody chose the pages that a web search quotes, and it quotes little of each. So one line is enough.
        web = any(block.get("type") == "tool_result" and block.get("tool_use_id") in searches for block in blocks)
        found, quoted = defaultdict(set), set()
        for text in strings(record):
            quoted.update(quotes(text))
            for candidate in candidates(text):
                key = digest(candidate)
                if key in known and key not in own:
                    found[names[known[key]]].add(key)
                    total[names[known[key]]].add(key)
        keys = set().union(*found.values())
        # Records repeat each other.
        if not quoted <= seen:
            seen |= quoted
            yield Finding(place, "trace", f"{len(quoted)} lines quoted from a built-in file", quoted)
        if len(keys) >= (1 if web else ENOUGH) and not keys <= seen:
            seen |= keys
            most = sorted(found, key=lambda name: -len(found[name]))[:3]
            yield Finding(place, "content", f"{len(keys)} lines known from {', '.join(most)}", keys)
    # Source can also arrive a line or two at a time.
    for name, keys in total.items():
        if len(keys) >= ENOUGH and not keys <= seen:
            yield Finding("all", "content", f"{len(keys)} lines known from {name}, over several records", keys)


def lines_of(revision):
    """The digests of all lines in the text files of a revision."""
    listed = subprocess.run(["git", "--no-replace-objects", "grep", "-hIE", f".{{{MINIMUM},}}", revision], capture_output=True)
    return {digest(line) for line in candidates(listed.stdout.decode("utf8", "replace"))}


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
    own = lines_of("origin/main") if prints[1] else set()
    bad = 0
    for path in paths:
        # Content comes first, so that the limit below can't hide it.
        findings = sorted(check(path, prints, own), key=lambda finding: finding.kind == "call")
        bad += bool(findings)
        content = sum(finding.kind != "call" for finding in findings)
        # Name clean transcripts too, to show which sessions were checked.
        print(f"{path}: {content} content, {len(findings) - content} call")
        for finding in findings[:20]:
            print(f"{path}:{finding.place}: {finding.kind}: {finding.text}")
        if len(findings) > 20:
            print(f"{path}: {len(findings) - 20} more")
    print(f"source policy: {bad} of {len(paths)} transcripts need a review")
    return bool(bad)


class Unreadable(Exception):
    """Something that a check needs is missing or damaged, so it must not pass."""


def fingerprints(path):
    """The stored fingerprints, or an error if they can't be complete."""
    try:
        data = json.loads(path.read_text())
        names, known = data["files"], data["lines"]
        whole = type(names) is list and type(known) is dict and names and known and all(isinstance(name, str) for name in names) and all(
            re.fullmatch(r"[0-9a-f]{16}", key) and type(index) is int and 0 <= index < len(names)
            for key, index in known.items())
    except (OSError, ValueError, LookupError, TypeError, AttributeError) as error:
        raise Unreadable(f"no usable fingerprints in {path} ({type(error).__name__})") from None
    if not whole:
        raise Unreadable(f"no usable fingerprints in {path}")
    return names, known


def read(*args, given=None):
    # A replaced object or a graft would hide what is pushed.
    result = subprocess.run(["git", "--no-replace-objects", *args], input=given, capture_output=True,
                            env={**os.environ, "GIT_GRAFT_FILE": os.devnull})
    if result.returncode:
        raise Unreadable(f"git {args[0]} failed")
    return result.stdout


def commit_changes(commit, parents):
    """The files that a commit has unlike each of its parents, as (path, blob, the blobs of the parents)."""
    changed = []
    for parent in parents or [None]:
        ends = [parent, commit] if parent else ["--root", "--no-commit-id", commit]
        fields = read("diff-tree", "-r", "-z", "--raw", "--ignore-submodules=none", "--no-renames", "--no-abbrev", *ends)
        # Paths can be any bytes, and different ones must stay different.
        fields = fields.decode("utf8", "surrogateescape").split("\0")
        changed.append({path: meta.lstrip(":").split() for meta, path in zip(fields[::2], fields[1::2])})
    for path in changed[0]:
        if not all(path in others for others in changed) or changed[0][path][4] == "D":
            continue
        if changed[0][path][1] == "160000":
            raise Unreadable(f"{shown(path)} is a submodule")
        old = {others[path][2] for others in changed if others[path][0] not in ("000000", "160000")}
        yield shown(path), changed[0][path][3], old


def shown(path):
    return path.encode("utf8", "surrogateescape").decode("utf8", "replace")


COMMENT = re.compile(r"(?://+|#+)[!\s]*")


def uncommented(text):
    """The candidates, also as they are without the comment sign before them, and with any line ends."""
    for line in candidates(text.replace("\r", "\n")):
        yield line
        comment = COMMENT.match(line)
        if comment and len(line) - comment.end() >= MINIMUM:
            yield line[comment.end():]


def forms(data):
    """A file or text as it can be read: as UTF-8, and with zero bytes or a mark also as UTF-16."""
    yield data.decode("utf8", "replace")
    if b"\0" in data or data.startswith((b"\xff\xfe", b"\xfe\xff")):
        for encoding in ("utf-16-le", "utf-16-be"):
            yield data.decode(encoding, "replace")
        # This also finds text in a file that is only partly UTF-16.
        yield data.replace(b"\0", b"").decode("utf8", "replace")


def places(data, known):
    """Known lines of a file or text, as {digest: line numbers}, and the lines that traces quote in it."""
    if isinstance(data, str):
        data = data.encode("utf8", "replace")
    found, quoted = defaultdict(list), set()
    for form in forms(data):
        text = re.sub(r"\r\n?", "\n", form.lstrip("\ufeff\ufffd"))
        quoted.update(quotes(text))
        for number, line in enumerate(text.split("\n"), 1):
            for key in {digest(candidate) for candidate in uncommented(line)} & known.keys():
                found[key].append(number)
    return found, quoted


def known_in(revision, known):
    """The known lines in all files of a revision, read as those of a change are, or an error if one is missing."""
    listed = [entry.split(b"\t")[0].split() for entry in read("ls-tree", "-r", "-z", revision).split(b"\0")[:-1]]
    names = {name for _, kind, name in listed if kind == b"blob"}
    if not names:
        raise Unreadable("the base has no files")
    output, start, found = read("cat-file", "--batch", given=b"\n".join(names) + b"\n"), 0, set()
    for name in names:
        end = output.find(b"\n", start)
        header = output[start:end].split()
        if end < 0 or len(header) != 3 or header[:2] != [name, b"blob"]:
            raise Unreadable("a file of the base is missing")
        start = end + 1 + int(header[2])
        found.update(places(output[end + 1:start], known)[0])
        start += 1
    if start != len(output):
        raise Unreadable("the files of the base can't be read")
    return found


def compare(base, head, prints, texts=()):
    """What a branch adds to its base that is known, as ({digest: places}, trace lines, counts).

    It covers every commit, also what a later one removes again, the messages
    and the texts, given as (name, text). Lines that the base has don't count.
    """
    known = prints[1]
    if read("rev-parse", "--is-shallow-repository").strip() != b"false":
        raise Unreadable("this clone is shallow, so commits are missing")
    base, head = (read("rev-parse", "--verify", "--end-of-options", f"{name}^{{commit}}").decode().strip() for name in (base, head))
    commits = [line.split() for line in read("rev-list", "--reverse", "--parents", head, f"^{base}").decode().splitlines()]
    if not commits:
        raise Unreadable("there are no commits to check")
    own = known_in(base, known)
    blobs = {}

    def blob(name):
        if name not in blobs:
            blobs[name] = places(read("cat-file", "blob", name), known)
        return blobs[name]

    matches, traces, count = defaultdict(list), defaultdict(list), 0
    parts = list(texts)
    for commit, *parents in commits:
        parts.append((f"{commit[:12]}:message", read("log", "-1", "--format=%B", commit)))
        for path, name, old in commit_changes(commit, parents):
            count += 1
            found, quoted = blob(name)
            if not found and not quoted:
                continue
            before = [blob(other) for other in old]
            for key in found.keys() - own - {key for lines, _ in before for key in lines}:
                matches[key] += [f"{commit[:12]}:{path}:{number}" for number in found[key]]
            for key in quoted - {key for _, lines in before for key in lines}:
                traces[key].append(f"{commit[:12]}:{path}")
    if not count:
        raise Unreadable("the commits change no files")
    for place, text in parts:
        if not text.strip():
            raise Unreadable(f"{place} is empty")
        found, quoted = places(text, known)
        for key in found.keys() - own:
            matches[key] += [f"{place}:{number}" for number in found[key]]
        for key in quoted:
            traces[key].append(place)
    return matches, traces, f"{len(commits)} commits, {count} changed files, {len(texts)} texts"


def diff(base, head, paths):
    try:
        texts = [(path, Path(path).read_bytes()) for path in paths]
        matches, traces, counts = compare(base, head, fingerprints(FINGERPRINTS), texts)
    except (Unreadable, OSError) as error:
        print(f"source policy: could not check the changes: {error}")
        return 2
    for found, text in ((matches, "known line"), (traces, "quoted by a trace from a built-in file")):
        for key, where in sorted(found.items()):
            print(f"{where[0]}: {text} {key}" + (f", {len(where) - 1} more places" if len(where) > 1 else ""))
    bad = len(matches) >= ENOUGH_CHANGES or bool(traces)
    print(f"source policy: {len(matches)} known and {len(traces)} quoted lines in {counts}"
          + (", which need a review" if bad else ""))
    return int(bad)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("hook")
    commands.add_parser("scan").add_argument("paths", nargs="*")
    changes = commands.add_parser("diff")
    changes.add_argument("base", nargs="?", default="origin/main")
    changes.add_argument("head", nargs="?", default="HEAD")
    changes.add_argument("--text", action="append", default=[], help="a file, such as the text of the pull request")
    prints = commands.add_parser("fingerprint")
    prints.add_argument("trees", nargs="+")
    prints.add_argument("--ignore", action="append", default=[], help="published text, such as the manual")
    prints.add_argument("--output", type=Path, default=FINGERPRINTS)
    args = parser.parse_args()
    if args.command == "hook":
        return hook()
    if args.command == "scan":
        return scan(args.paths)
    if args.command == "diff":
        return diff(args.base, args.head, args.text)
    return fingerprint(args.trees, args.ignore, args.output)


if __name__ == "__main__":
    sys.exit(main())
