"""Publish the exact objects of a locally verified catalog mirror."""

from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from hashlib import sha256
from http.client import HTTPException, HTTPSConnection
from itertools import islice
import json
import os
from pathlib import Path
import re
import subprocess
from tempfile import NamedTemporaryFile
import time


BUCKET = "mise-nix-index"
ORIGIN = "nix.jdx.dev"
LIMIT = 16 * 1024 * 1024
POINTER_LIMIT = 256
SNAPSHOT_LIMIT = 4096
# Match the client's per-level limits in mise-pkg-index.
ROOT_LIMIT = 32 * 1024
BUCKET_LIMIT = 1024 * 1024
SHARD_LIMIT = 4 * 1024 * 1024
# The largest approved-row object: one tool's rows. No review object exceeds it.
TOOL_LIMIT = 1024 * 1024
SHARD_WORKERS = 4
HEX = re.compile(r"[0-9a-f]{64}")


class _AwsError(RuntimeError):
    def __init__(self, operation: str, key: str, code: str):
        self.code = code
        super().__init__(f"AWS {operation} failed for {key}: {code}")


class Missing(RuntimeError):
    """The public origin has no object at this key (HTTP 404)."""


class _R2:
    def __init__(self):
        account = os.environ.get("R2_ACCOUNT_ID", "")
        if not re.fullmatch(r"[0-9a-f]{32}", account):
            raise RuntimeError("R2_ACCOUNT_ID must be a lowercase 32-digit hex account ID")
        self.command = [
            "aws", "--endpoint-url", f"https://{account}.r2.cloudflarestorage.com",
            "--region", "auto", "--output", "json", "--no-cli-pager",
            "--no-cli-auto-prompt", "--cli-connect-timeout", "10",
            "--cli-read-timeout", "30", "s3api",
        ]
        self.env = {
            "PATH": os.environ.get("PATH", os.defpath),
            "AWS_CONFIG_FILE": os.devnull,
            "AWS_SHARED_CREDENTIALS_FILE": os.devnull,
            "AWS_EC2_METADATA_DISABLED": "true",
            # Reconcile ambiguous writes ourselves, especially near expiry.
            "AWS_MAX_ATTEMPTS": "1",
            "AWS_REQUEST_CHECKSUM_CALCULATION": "when_required",
            "AWS_RESPONSE_CHECKSUM_VALIDATION": "when_required",
        }
        for name in ("AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY"):
            value = os.environ.get(name)
            if not value:
                raise RuntimeError(f"{name} is required for R2 publication")
            self.env[name] = value

    def _run(self, operation: str, key: str, *args: str) -> bytes:
        try:
            result = subprocess.run(
                [*self.command, operation, "--bucket", BUCKET, "--key", key, *args],
                env=self.env, capture_output=True, timeout=60, check=False,
            )
        except subprocess.TimeoutExpired:
            raise _AwsError(operation, key, "timeout") from None
        if result.returncode:
            match = re.search(rb"\(([A-Za-z0-9]+)\) when calling", result.stderr)
            code = match[1].decode() if match else f"exit status {result.returncode}"
            raise _AwsError(operation, key, code)
        return result.stdout

    def get(self, key: str, limit: int) -> tuple[bytes, str] | None:
        with NamedTemporaryFile() as body:
            try:
                result = self._run("get-object", key, "--range", f"bytes=0-{limit}", body.name)
            except _AwsError as error:
                if error.code == "NoSuchKey":
                    return None
                raise
            etag = json.loads(result).get("ETag")
            if not isinstance(etag, str) or not re.fullmatch(
                r'"[0-9a-f]{32}(?:-[1-9][0-9]*)?"', etag
            ):
                raise RuntimeError(f"invalid R2 ETag for {key}")
            try:
                data = _read(Path(body.name), limit)
            except ValueError:
                raise RuntimeError(f"oversized R2 object: {key}") from None
            return data, etag

    def put(self, key: str, data: bytes, etag: str | None = None) -> None:
        stable = key.endswith("/stable.json")
        condition = ("--if-none-match", "*") if etag is None else ("--if-match", etag)
        with NamedTemporaryFile() as body:
            body.write(data)
            body.flush()
            self._run(
                "put-object", key, "--body", body.name, *condition,
                "--content-type",
                "application/octet-stream" if key.endswith(".sig") else "application/json",
                "--cache-control",
                "no-cache" if stable else "public, max-age=31536000, immutable",
            )


def _hex(value: str) -> str:
    if not isinstance(value, str) or not HEX.fullmatch(value):
        raise ValueError("expected a lowercase SHA-256 digest")
    return value


def _read(path: Path, limit: int) -> bytes:
    with path.open("rb") as file:
        data = file.read(limit + 1)
    if len(data) > limit:
        raise ValueError(f"oversized object: {path}")
    return data


def parse_pointer(data: bytes) -> tuple[int, str]:
    """Return the sequence and snapshot digest of an exact canonical pointer."""
    if len(data) > POINTER_LIMIT:
        raise ValueError("oversized stable pointer")
    pointer = json.loads(data)
    if not isinstance(pointer, dict) or pointer.keys() != {"sequence", "snapshot_sha256"}:
        raise ValueError("invalid stable pointer fields")
    sequence = pointer["sequence"]
    digest = _hex(pointer["snapshot_sha256"])
    canonical = json.dumps(
        {"sequence": sequence, "snapshot_sha256": digest}, separators=(",", ":")
    ).encode()
    if type(sequence) is not int or not 0 < sequence < 2**64 or data != canonical:
        raise ValueError("invalid canonical stable pointer")
    return sequence, digest


def _hashed(path: Path, digest: str, limit: int = LIMIT) -> bytes:
    data = _read(path, limit)
    if sha256(data).hexdigest() != digest:
        raise ValueError(f"object digest mismatch: {path}")
    return data


def _upload(r2: _R2, prefix: str, feed: Path, kind: str, digests: set[str], limit: int) -> None:
    def upload(digest: str) -> None:
        name = f"{kind}/{digest}"
        _immutable(r2, f"{prefix}/{name}", _hashed(feed / name, digest, limit))

    # Bound both queued work and resident bodies. Join even on failure
    # before advancing to another batch or to the next level.
    pending = iter(sorted(digests))
    with ThreadPoolExecutor(max_workers=SHARD_WORKERS) as pool:
        while batch := list(islice(pending, SHARD_WORKERS)):
            list(pool.map(upload, batch))


def _buckets(root: bytes) -> set[str]:
    return {_hex(digest) for digest in json.loads(root)["buckets"]}


def published_buckets(prefix: str, previous: bytes | None) -> set[str]:
    """Buckets reachable from the trusted previous pointer.

    The previous publication verified each of these buckets and all of their
    shards from the serving origin before it advanced the channel. Each bucket
    is read again here, so every bucket the new root reuses still resolves.
    Their shards rely on the bucket's immutable, never-deleted objects. Every
    read is checked against a digest from the trusted pointer. Any failure,
    including an older snapshot format, means uploading every object again.
    """
    if previous is None:
        return set()
    try:
        snapshot_id = parse_pointer(previous)[1]
        snapshot = _public(f"{prefix}/snapshots/{snapshot_id}/snapshot.json", SNAPSHOT_LIMIT)
        if sha256(snapshot).hexdigest() != snapshot_id:
            raise ValueError("previous snapshot digest mismatch")
        root_id = _hex(json.loads(snapshot)["root_sha256"])
        root = _public(f"{prefix}/roots/{root_id}", ROOT_LIMIT)
        if sha256(root).hexdigest() != root_id:
            raise ValueError("previous root digest mismatch")
        buckets = _buckets(root)

        def confirm(digest: str) -> None:
            if sha256(_public(f"{prefix}/buckets/{digest}", BUCKET_LIMIT)).hexdigest() != digest:
                raise ValueError("previous bucket digest mismatch")

        with ThreadPoolExecutor(max_workers=SHARD_WORKERS) as pool:
            list(pool.map(confirm, sorted(buckets)))
        return buckets
    # OSError and HTTPException cover timeouts, resets and truncated responses.
    except (HTTPException, KeyError, OSError, RuntimeError, TypeError, ValueError) as error:
        print(f"Uploading every bucket: cannot confirm the previous publication ({error})", flush=True)
        return set()


def _publish_objects(
    r2: _R2, prefix: str, feed: Path, sequence: int, snapshot_id: str, expires: int,
    published: set[str],
) -> None:
    snapshot = f"snapshots/{snapshot_id}/snapshot"
    snapshot_bytes = _hashed(feed / f"{snapshot}.json", snapshot_id, SNAPSHOT_LIMIT)
    metadata = json.loads(snapshot_bytes)
    if metadata["sequence"] != sequence or metadata["expires"] != expires:
        raise ValueError("snapshot does not match candidate sequence and expiration")
    root_id = _hex(metadata["root_sha256"])
    root = f"roots/{root_id}"
    root_bytes = _hashed(feed / root, root_id, ROOT_LIMIT)
    # An unchanged bucket keeps its digest, and so do all of its shards.
    # Only buckets missing from the previous root and their shards are new.
    buckets = _buckets(root_bytes) - published
    shards = set()
    for digest in sorted(buckets):
        data = _hashed(feed / "buckets" / digest, digest, BUCKET_LIMIT)
        shards.update(_hex(entry["sha256"]) for entry in json.loads(data))

    # Children before parents, so every published digest resolves.
    _upload(r2, prefix, feed, "shards", shards, SHARD_LIMIT)
    _upload(r2, prefix, feed, "buckets", buckets, BUCKET_LIMIT)
    _immutable(r2, f"{prefix}/{root}", root_bytes)
    signature = _read(feed / f"{snapshot}.sig", 64)
    if len(signature) != 64:
        raise ValueError(f"invalid signature length: {snapshot}.sig")
    _immutable(r2, f"{prefix}/{snapshot}.json", snapshot_bytes)
    _immutable(r2, f"{prefix}/{snapshot}.sig", signature)


def _public(key: str, limit: int) -> bytes:
    with closing(HTTPSConnection(ORIGIN, timeout=15)) as connection:
        connection.request(
            "GET", f"/{key}", headers={"User-Agent": "mise-pkg", "Cache-Control": "no-cache"}
        )
        with connection.getresponse() as response:
            if response.status != 200:
                error = Missing if response.status == 404 else RuntimeError
                raise error(f"public read of {key} returned HTTP {response.status}")
            data = response.read(limit + 1)
            if len(data) > limit:
                raise RuntimeError(f"public bytes differ for {key}: oversized object")
            return data


def _verify_public(key: str, expected: bytes) -> None:
    if _public(key, len(expected)) != expected:
        raise RuntimeError(f"public bytes differ for {key}")


def _immutable(r2: _R2, key: str, data: bytes) -> None:
    try:
        r2.put(key, data)
    except _AwsError:
        stored = r2.get(key, len(data))
        if stored is None:
            raise
        if stored[0] != data:
            raise RuntimeError(f"immutable R2 object differs: {key}") from None
    _verify_public(key, data)


def _review(path: Path) -> dict:
    return json.loads(_read(path, 4096))


def review_digest(path: Path) -> str:
    """The root of the approved row tree a review descriptor pins."""
    return _hex(_review(path)["sha256"])


def approval_digest(path: Path) -> str:
    """The digest of the canonical approved array a review descriptor pins.
    Rust checks it against the tree; discovery keys its baselines by it."""
    return _hex(_review(path)["rows_sha256"])


REVIEW_KINDS = {"roots", "buckets", "tools"}


def _review_key(kind: str, digest: str) -> str:
    if kind not in REVIEW_KINDS:
        raise ValueError(f"unknown review object kind {kind!r}")
    return f"rows/{kind}/{_hex(digest)}.json"


def fetch_review_object(kind: str, digest: str, limit: int) -> bytes:
    """A public review object, only if its bytes have the expected digest."""
    data = _public(_review_key(kind, digest), limit)
    if sha256(data).hexdigest() != digest:
        raise ValueError(f"review object {kind}/{digest} does not match its digest")
    return data


def fetch_rows_array(digest: str) -> bytes:
    """The published canonical array of approved rows with this digest. Only
    rows approved before the per-tool tree have one."""
    data = _public(f"rows/{_hex(digest)}.json", LIMIT)
    if sha256(data).hexdigest() != digest:
        raise ValueError("published rows do not match the reviewed array digest")
    return data


def upload_review_object(kind: str, data: bytes) -> None:
    """Stage a public object for review. This never updates the signed feed."""
    if not 0 < len(data) <= TOOL_LIMIT:
        raise ValueError("invalid review object size")
    _immutable(_R2(), _review_key(kind, sha256(data).hexdigest()), data)


def get_pointer(key_id: str) -> bytes | None:
    """Read the current stable pointer directly from R2 for journal reconciliation."""
    key = f"v1/{_hex(key_id)}/stable.json"
    current = _R2().get(key, POINTER_LIMIT)
    return None if current is None else current[0]


def publish(mirror: Path, key_id: str, previous: bytes | None, expires: int) -> None:
    """Publish a verified candidate from a private, stable mirror."""
    prefix = f"v1/{_hex(key_id)}"
    feed = mirror / prefix
    stable = f"{prefix}/stable.json"
    candidate = _read(feed / "stable.json", POINTER_LIMIT)
    sequence, snapshot_id = parse_pointer(candidate)
    if previous is not None and previous != candidate and parse_pointer(previous)[0] >= sequence:
        raise ValueError("candidate sequence must advance the previous pointer")
    if time.time() >= expires:
        raise RuntimeError("catalog candidate has expired")

    r2 = _R2()
    current = r2.get(stable, POINTER_LIMIT)
    current_bytes, etag = (None, None) if current is None else current
    if current_bytes not in (previous, candidate):
        raise RuntimeError("R2 stable pointer differs from the trusted previous pointer")

    published = published_buckets(prefix, previous)
    _publish_objects(r2, prefix, feed, sequence, snapshot_id, expires, published)

    if time.time() >= expires:
        raise RuntimeError("catalog candidate expired before the channel write")
    if current_bytes != candidate:
        try:
            r2.put(stable, candidate, etag)
        except _AwsError:
            confirmed = r2.get(stable, POINTER_LIMIT)
            if confirmed is None or confirmed[0] != candidate:
                raise
        else:
            confirmed = r2.get(stable, POINTER_LIMIT)
            if confirmed is None or confirmed[0] != candidate:
                raise RuntimeError("R2 stable pointer changed before confirmation")
    _verify_public(stable, candidate)
