"""Locate the exact executables emitted by a successful Cargo build."""

import argparse
import json
from pathlib import Path
import subprocess
import sys
import tempfile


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


def excusable(cli, known_review, shard, store):
    """What `select.outside` may excuse: rows that `known_review` has already."""
    from catalog import rows, select

    head = [rows.resolution(row) for row in json.loads(rows.approved(cli, store=store))]
    try:
        known = [rows.resolution(row) for row in json.loads(rows.approved(cli, known_review, store))]
    except Exception as error:  # noqa: BLE001 - without them nothing is excused
        print(f"Excusing no row: cannot read the known rows ({error})", file=sys.stderr)
        known = []
    return select.excusable(head, known, *shard)


def check_rows(cli, base_review=None, shard=(0, 1), store=None):
    """The approved rows to install: all of them, or a pull request's share."""
    from catalog import rows, select

    if store is not None:
        return _check_rows(rows, select, cli, base_review, shard, store)
    with tempfile.TemporaryDirectory() as store:
        return _check_rows(rows, select, cli, base_review, shard, Path(store))


def _check_rows(rows, select, cli, base_review, shard, store):
    head = [rows.resolution(row) for row in json.loads(rows.approved(cli, store=store))]
    # A part of the rows may be empty on this host. The catalog may not.
    host = select.host_system()
    if host and not any(row["system"] == host for row in head):
        raise ValueError(f"no approved outputs for {host}")
    chosen = head
    if base_review is not None:
        try:
            base = [rows.resolution(row) for row in json.loads(rows.approved(cli, base_review, store))]
        except Exception as error:  # noqa: BLE001 - any failure falls back to all rows
            print(f"Checking every row: cannot read the base rows ({error})", file=sys.stderr)
        else:
            chosen = select.partial(head, base)
            print(f"Checking {len(select.changed(head, base))} changed and "
                  f"{len(chosen)} total of {len(head)} approved rows", file=sys.stderr)
    return select.owned(head, chosen, *shard)


def _shard(value):
    index, _, count = value.partition("/")
    if not (index.isdigit() and count.isdigit() and int(index) < int(count)):
        raise argparse.ArgumentTypeError("expected I/N with 0 <= I < N")
    return int(index), int(count)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(prog="python3 -m catalog.build")
    parser.add_argument("--check", metavar="ROWS", type=Path,
                        help="build the native checker and write the approved rows to install")
    parser.add_argument("--since", metavar="BASE_REVIEW", type=Path,
                        help="with --check, keep rows added since this review and a sample")
    parser.add_argument("--shard", metavar="I/N", type=_shard, default=(0, 1),
                        help="with --check, keep part I of N of each system's rows")
    parser.add_argument("--excuse", metavar=("KNOWN_REVIEW", "FILE"), type=Path, nargs=2,
                        help="with --check, write which rows the cache may fail to deliver")
    args = parser.parse_args()
    if args.check is None and (args.since or args.excuse or args.shard != (0, 1)):
        parser.error("--since, --shard and --excuse need --check")
    if args.check:
        # Resolve both targets together so mbx never has to overwrite a
        # read-only artifact from a different feature set in a second build.
        artifacts = build("-p", "jdix-lib", "--example", "check_platform")
        checker = executable(artifacts, "example", "check_platform")
        cli = executable(artifacts, "bin", "mise-pkg")
        # These share most objects, so one store downloads each once.
        with tempfile.TemporaryDirectory() as store:
            chosen = check_rows(cli, args.since, args.shard, Path(store))
            args.check.write_text(json.dumps(chosen) + "\n")
            if args.excuse:
                known, file = args.excuse
                file.write_text(json.dumps(excusable(cli, known, args.shard, Path(store))))
        print(checker)
    else:
        artifacts = build()
        print(executable(artifacts, "bin", "mise-pkg"))
