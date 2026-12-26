"""Fetch reviewed rows, stage an unsigned candidate, or describe its changes.

The approved rows are a content-addressed tree in R2: a root lists 256
buckets, each bucket lists its tools, and each tool's rows are one object.
`catalog/review.json` pins the root digest. Python only moves bytes whose
digests it checks against their parent. Rust verifies the whole tree before
any consumer sees a row.
"""

from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor
from hashlib import sha256
from http.client import HTTPException
import json
import os
from pathlib import Path
import re
import subprocess
import sys
from tempfile import NamedTemporaryFile, TemporaryDirectory

from catalog import r2

REVIEW = Path(__file__).with_name("review.json")
LIMITS = {"roots": r2.ROOT_LIMIT, "buckets": r2.BUCKET_LIMIT, "tools": r2.TOOL_LIMIT}
WORKERS = 8
# Changed tools listed in a proposal body before summarizing the rest.
LISTED = 200


def resolution(row):
    if isinstance(row, dict) and row.keys() == {"preferred"}:
        return row["preferred"]
    return row


def verify(executable: Path, review: Path, objects: Path) -> bytes:
    return subprocess.check_output(
        [executable, "catalog", "verify-rows", review, objects],
        stdin=subprocess.DEVNULL, env={}, timeout=300,
    )


def _path(store: Path, kind: str, digest: str) -> Path:
    return store / "rows" / kind / f"{r2._hex(digest)}.json"


def _local(store: Path, kind: str, digest: str) -> bytes | None:
    """The stored object, or None if it is absent or has other bytes."""
    try:
        data = r2._read(_path(store, kind, digest), LIMITS[kind])
    except (FileNotFoundError, ValueError):
        return None
    return data if sha256(data).hexdigest() == digest else None


def _object(store: Path, kind: str, digest: str) -> bytes:
    """Read an object from the store, fetching and keeping it if missing."""
    data = _local(store, kind, digest)
    if data is not None:
        return data
    data = r2.fetch_review_object(kind, digest, LIMITS[kind])
    path = _path(store, kind, digest)
    path.parent.mkdir(parents=True, exist_ok=True)
    with NamedTemporaryFile(dir=path.parent, delete=False) as file:
        file.write(data)
    os.replace(file.name, path)
    return data


def _children(kind: str, data: bytes) -> list[str]:
    """Digests a root or bucket names, already checked against its digest."""
    if kind == "roots":
        return [r2._hex(digest) for digest in json.loads(data)["buckets"]]
    return [r2._hex(entry["sha256"]) for entry in json.loads(data)]


def _tools(bucket: bytes) -> dict[str, str]:
    return {entry["tool"]: r2._hex(entry["sha256"]) for entry in json.loads(bucket)}


def fetch(digest: str, store: Path) -> None:
    """Fill `store` with the tree under a root digest. Objects already in
    the store with the right bytes are not downloaded again."""
    buckets = sorted(set(_children("roots", _object(store, "roots", digest))))
    with ThreadPoolExecutor(max_workers=WORKERS) as pool:
        listed = pool.map(lambda d: _children("buckets", _object(store, "buckets", d)), buckets)
        tools = sorted({tool for entries in listed for tool in entries})
        list(pool.map(lambda d: _object(store, "tools", d), tools))


def approved(executable: Path, review: Path | None = None, store: Path | None = None) -> bytes:
    """The verified canonical array of every approved row. Pass the same
    store for several reviews to download only the objects they differ in."""
    # Only digests enter fixed R2 URLs. Rust checks the review descriptor,
    # every object and the canonical rows before any consumer gets the bytes.
    review = REVIEW if review is None else review
    digest = r2.review_digest(review)
    with TemporaryDirectory() as tmp:
        try:
            _object(store or Path(tmp, "store"), "roots", digest)
        except r2.Missing:
            # Only an absent root, never a missing or damaged child, takes
            # this path. The rebuilt tree must reproduce the review exactly.
            print("The reviewed root is not staged: rebuilding it from the published rows",
                  file=sys.stderr)
            return verify(executable, review, rebuild(executable, review, Path(tmp, "rebuilt")))
        store = Path(tmp, "store") if store is None else store
        fetch(digest, store)
        return verify(executable, review, store)


def bundle(executable: Path, dest: Path, rows: Path) -> None:
    subprocess.check_call(
        [executable, "catalog", "bundle-rows", dest, rows],
        stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, env={}, timeout=300,
    )


def rebuild(executable: Path, review: Path, dest: Path) -> Path:
    """Rebuild the tree a review names from the published canonical array
    with its `rows_sha256`, and require the identical review descriptor.

    This bridges approvals made before the per-tool tree, whose array is
    published but whose tree may not be staged yet.
    """
    data = r2.fetch_rows_array(r2.approval_digest(review))
    dest.parent.mkdir(parents=True, exist_ok=True)
    rows = dest.parent / f"{dest.name}-rows.json"
    rows.write_bytes(data)
    bundle(executable, dest, rows)
    if r2._read(dest / "review.json", 4096) != r2._read(review, 4096):
        raise ValueError("the published rows do not rebuild the reviewed tree")
    return dest


def staged(review: Path | None = None) -> bool:
    """Whether the public origin serves the root a review names. Staging
    uploads the root last, so every object below it is already there."""
    try:
        r2.fetch_review_object("roots", r2.review_digest(REVIEW if review is None else review), r2.ROOT_LIMIT)
    except r2.Missing:
        return False
    return True


def ensure(executable: Path, review: Path | None = None) -> None:
    """Stage the reviewed tree if its root is absent. Idempotent: objects
    are immutable and content-addressed, and the root goes last."""
    review = REVIEW if review is None else review
    if staged(review):
        print("The reviewed rows are already staged", file=sys.stderr)
        return
    with TemporaryDirectory() as tmp:
        tree = rebuild(executable, review, Path(tmp, "bundle"))
        stage(executable, tree, review)
    if not staged(review):
        raise RuntimeError("the reviewed root is still not served after staging")


def diff(base: Path, bundle: Path, store: Path) -> list[tuple[str, list[tuple[str, str | None, str | None]]]]:
    """Each bucket of the bundle that differs from the base review, with the
    tools whose objects it adds, changes or removes.

    The base is read through digests from its review descriptor. If its
    root or any of its buckets is unreadable, for example in an older
    schema, every bucket counts as changed and every tool as added.
    The bundle's own objects must be intact.
    """
    root = r2.review_digest(bundle / "review.json")
    new = _children("roots", _required(bundle, "roots", root))
    try:
        old = _base(base, new, store)
    except (HTTPException, KeyError, OSError, RuntimeError, TypeError, ValueError) as error:
        print(f"Treating every tool as new: cannot read the base rows ({error})", file=sys.stderr)
        old = [None] * len(new)
    changed = []
    for before, after in zip(old, new):
        if before is not None and before[0] == after:
            continue
        old_tools = {} if before is None else before[1]
        new_tools = _tools(_required(bundle, "buckets", after))
        tools = [
            (tool, old_tools.get(tool), new_tools.get(tool))
            for tool in sorted(old_tools.keys() | new_tools.keys())
            if old_tools.get(tool) != new_tools.get(tool)
        ]
        changed.append((after, tools))
    return changed


def _base(base: Path, new: list[str], store: Path) -> list[tuple[str, dict[str, str]]]:
    """Each base bucket's digest and tools. Every base bucket is read from
    the public origin and checked, so a bucket the new root reuses still
    resolves; the tool objects below it are immutable and never deleted.
    Raises if any read fails."""
    old = _children("roots", _object(store, "roots", r2.review_digest(base)))
    if len(old) != len(new):
        raise ValueError("base root lists a different number of buckets")
    with ThreadPoolExecutor(max_workers=WORKERS) as pool:
        tools = list(pool.map(lambda digest: _tools(_object(store, "buckets", digest)), old))
    return list(zip(old, tools))


def _required(bundle: Path, kind: str, digest: str) -> bytes:
    data = _local(bundle, kind, digest)
    if data is None:
        raise ValueError(f"bundle object {kind}/{digest} is missing or altered")
    return data


def stage(executable: Path, bundle: Path, base: Path | None = None) -> None:
    """Upload only the objects that differ from the base review.

    Rust verifies the entire bundle first. Each upload is the bundle's bytes
    for a digest that verified tree names, and is confirmed through the
    public origin. Children go first and the root last, so every staged
    digest resolves.
    """
    review = bundle / "review.json"
    verify(executable, review, bundle)
    base = REVIEW if base is None else base
    with TemporaryDirectory() as tmp:
        changed = diff(base, bundle, Path(tmp))
    tools = sorted({new for _, entries in changed for _, _, new in entries if new})
    buckets = sorted({bucket for bucket, _ in changed})

    # Read every object first, so a bundle altered after verification
    # stages nothing.
    tools = [_required(bundle, "tools", digest) for digest in tools]
    buckets = [_required(bundle, "buckets", digest) for digest in buckets]
    root = _required(bundle, "roots", r2.review_digest(review))
    with ThreadPoolExecutor(max_workers=r2.SHARD_WORKERS) as pool:
        list(pool.map(lambda data: r2.upload_review_object("tools", data), tools))
        list(pool.map(lambda data: r2.upload_review_object("buckets", data), buckets))
    r2.upload_review_object("roots", root)
    print(f"Staged {len(tools)} tool objects in {len(buckets)} buckets", file=sys.stderr)


def _identity(row: dict) -> dict:
    """What a version bump must not change: everything but the version, the
    nixpkgs revision and the output path that follow from it."""
    kept = {key: value for key, value in row.items() if key not in ("version", "store_path")}
    kept["flake"] = {key: value for key, value in row["flake"].items() if key != "rev"}
    return kept


def _is_bump(old: list, new: list) -> bool:
    """Whether one tool's rows only gain newer preferred pins.

    Every old pin must stay, and each system may gain one new version of the
    package it already prefers.
    """
    before, after = {}, {}
    for rows, systems in ((old, before), (new, after)):
        for row in rows:
            systems.setdefault(resolution(row)["system"], []).append(row)
    if before.keys() != after.keys():
        return False
    for system, pins in before.items():
        kept = [resolution(row) for row in pins]
        head = [resolution(row) for row in after[system]]
        added = [row for row in after[system] if resolution(row) not in kept]
        if any(pin not in head for pin in kept) or len(head) != len(kept) + len(added):
            return False
        if not added:
            # The same pins must also keep the same preferred one.
            if any(row not in pins for row in after[system]):
                return False
            continue
        preferred = [resolution(row) for row in pins if row.keys() == {"preferred"}] or kept
        if len(added) != 1 or len(preferred) != 1 or added[0].keys() != {"preferred"}:
            return False
        pin = resolution(added[0])
        if _identity(pin) != _identity(preferred[0]) or pin["version"] in {row["version"] for row in kept}:
            return False
    return True


def routine(base: Path, bundle: Path, store: Path) -> bool:
    """Whether a proposal only bumps versions of approved tools, so it can
    merge without a person reading it. Anything else needs review, including
    a base that cannot be read, where every tool counts as added."""
    entries = [entry for _, tools in diff(base, bundle, store) for entry in tools]
    return bool(entries) and all(
        old is not None and new is not None
        and _is_bump(json.loads(_object(store, "tools", old)), json.loads(_required(bundle, "tools", new)))
        for _, old, new in entries
    )


def additions(base: Path, bundle: Path, store: Path, wanted: list[str]) -> bool:
    """Whether a proposal only adds the wanted tools, each with exactly one
    pin per system. Every approved tool must stay as it is.

    With an unreadable base every tool counts as added. That can't match the
    wanted list, because the bundle holds the approved tools too.
    """
    entries = [entry for _, tools in diff(base, bundle, store) for entry in tools]
    if not wanted or sorted(tool for tool, _, _ in entries) != sorted(wanted):
        return False
    for tool, old, new in entries:
        if old is not None or new is None:
            return False
        rows = json.loads(_required(bundle, "tools", new))
        # A single pin needs no preferred mark, so its keys are the pin's own.
        if sorted(row.get("system", "") for row in rows) != ["aarch64-darwin", "x86_64-linux"]:
            return False
        if any((row["tool"], row["attr"]) != (tool, tool) for row in rows):
            return False
    return True


def tools(review: Path, store: Path) -> set[str]:
    """Every tool below a published root, from its checked buckets."""
    root = r2.review_digest(review)
    buckets = _children("roots", _object(store, "roots", root))
    with ThreadPoolExecutor(max_workers=WORKERS) as pool:
        listed = pool.map(lambda digest: _tools(_object(store, "buckets", digest)), buckets)
        return {tool for bucket in listed for tool in bucket}


def cell(text: str) -> str:
    return re.sub(r"([\\`*_\[\]<>|])", r"\\\1", text)


def _link(digest: str | None) -> str:
    return f"[rows](https://{r2.ORIGIN}/rows/tools/{digest}.json)" if digest else "—"


def describe(changed) -> str:
    """A Markdown table of the changed tools for a proposal body."""
    entries = sorted(entry for _, tools in changed for entry in tools)
    if not entries:
        return "No tools changed.\n"
    lines = [
        f"**{len(entries)} changed tools.** Each link is that tool's complete approved rows.",
        "",
        "| Tool | Before | After |",
        "|---|---|---|",
    ]
    lines += [f"| {cell(tool)} | {_link(old)} | {_link(new)} |" for tool, old, new in entries[:LISTED]]
    if len(entries) > LISTED:
        lines += ["", f"…and {len(entries) - LISTED} more tools."]
    return "\n".join(lines) + "\n"


def failures(title: str, entries: list[dict]) -> tuple[str, list[str]]:
    """A Markdown table of rows that failed with a reason, and a line for each."""
    table = [f"### {title}", "", "| Tool | Version | System | Reason |", "|---|---|---|---|"]
    lines = []
    for entry in entries:
        row = entry["row"]
        # The reason can quote a server's answer. Keep it on one line.
        fields = [
            " ".join(text.split())[:300]
            for text in (row["tool"], row["version"], row["system"], entry["reason"])
        ]
        table.append(f"| {' | '.join(map(cell, fields))} |")
        lines.append(f"{' '.join(fields[:3])}: {fields[3]}")
    return "\n".join(table) + "\n", lines


if __name__ == "__main__":
    if len(sys.argv) == 3 and sys.argv[1] == "fetch":
        sys.stdout.buffer.write(approved(Path(sys.argv[2]).resolve()))
    elif len(sys.argv) == 2 and sys.argv[1] == "staged":
        print("true" if staged() else "false")
    elif len(sys.argv) == 3 and sys.argv[1] == "ensure":
        ensure(Path(sys.argv[2]).resolve())
    elif len(sys.argv) == 4 and sys.argv[1] == "stage":
        stage(Path(sys.argv[2]).resolve(), Path(sys.argv[3]))
    elif len(sys.argv) == 3 and sys.argv[1] == "changes":
        with TemporaryDirectory() as tmp:
            sys.stdout.write(describe(diff(REVIEW, Path(sys.argv[2]), Path(tmp))))
    elif len(sys.argv) == 3 and sys.argv[1] == "routine":
        with TemporaryDirectory() as tmp:
            print("true" if routine(REVIEW, Path(sys.argv[2]), Path(tmp)) else "false")
    else:
        sys.exit("usage: python3 -m catalog.rows fetch CLI | staged | ensure CLI | stage CLI BUNDLE | changes BUNDLE | routine BUNDLE")
