"""Locate the exact executables emitted by a successful Cargo build."""

import json
from pathlib import Path
import subprocess
import sys


def executable(messages, kind, name):
    paths = {
        item["executable"]
        for item in messages
        if item["reason"] == "compiler-artifact"
        and item["target"]["kind"] == [kind]
        and item["target"]["name"] == name
        and item["executable"]
    }
    if len(paths) != 1:
        raise ValueError(f"expected one {kind} executable for {name}")
    path = paths.pop()
    if not Path(path).is_absolute() or "\n" in path or "\r" in path:
        raise ValueError(f"invalid Cargo executable path for {name}")
    return Path(path)


def build(*extra):
    output = subprocess.check_output([
        "cargo", "build", "--locked", "--message-format=json-render-diagnostics",
        "-p", "mise-pkg-cli", "--bin", "mise-pkg", *extra,
    ])
    return [json.loads(line) for line in output.splitlines()]


def check_rows(cli, base_review=None):
    """The approved rows to install: all of them, or a pull request's share."""
    from catalog import rows, select

    head = [rows.resolution(row) for row in json.loads(rows.approved(cli))]
    if base_review is None:
        return head
    try:
        base = [rows.resolution(row) for row in json.loads(rows.approved(cli, base_review))]
    except Exception as error:  # noqa: BLE001 - any failure falls back to all rows
        print(f"Checking every row: cannot read the base rows ({error})", file=sys.stderr)
        return head
    chosen = select.partial(head, base)
    print(f"Checking {len(select.changed(head, base))} changed and "
          f"{len(chosen)} total of {len(head)} approved rows", file=sys.stderr)
    return chosen


if __name__ == "__main__":
    if len(sys.argv) in (3, 5) and sys.argv[1] == "--check" and sys.argv[3:4] in ([], ["--since"]):
        # Resolve both targets together so mbx never has to overwrite a
        # read-only artifact from a different feature set in a second build.
        artifacts = build("-p", "mise-pkg", "--example", "check_platform")
        checker = executable(artifacts, "example", "check_platform")
        cli = executable(artifacts, "bin", "mise-pkg")
        since = Path(sys.argv[4]) if len(sys.argv) == 5 else None
        Path(sys.argv[2]).write_text(json.dumps(check_rows(cli, since)) + "\n")
        print(checker)
    elif len(sys.argv) == 1:
        # Each signing and verification pass checks every row's full closure
        # within 60 seconds. Optimize the signature arithmetic in the dev CLI.
        artifacts = build("--config", "profile.dev.package.curve25519-dalek.opt-level=3")
        print(executable(artifacts, "bin", "mise-pkg"))
    else:
        sys.exit("usage: python3 -m catalog.build [--check ROWS [--since BASE_REVIEW]]")
