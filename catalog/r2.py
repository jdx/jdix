"""Publish the exact objects of a locally verified catalog mirror."""

from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from hashlib import sha256
from http.client import HTTPSConnection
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
SHARD_WORKERS = 4
HEX = re.compile(r"[0-9a-f]{64}")


class _AwsError(RuntimeError):
    def __init__(self, operation: str, key: str, code: str):
        self.code = code
        super().__init__(f"AWS {operation} failed for {key}: {code}")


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


def _hashed(path: Path, digest: str) -> bytes:
    data = _read(path, LIMIT)
    if sha256(data).hexdigest() != digest:
        raise ValueError(f"object digest mismatch: {path}")
    return data


def _publish_objects(
    r2: _R2, prefix: str, feed: Path, sequence: int, snapshot_id: str, expires: int
) -> None:
    snapshot = f"snapshots/{snapshot_id}/snapshot"
    snapshot_bytes = _hashed(feed / f"{snapshot}.json", snapshot_id)
    metadata = json.loads(snapshot_bytes)
    if metadata["sequence"] != sequence or metadata["expires"] != expires:
        raise ValueError("snapshot does not match candidate sequence and expiration")
    manifest_id = _hex(metadata["manifest_sha256"])
    manifest = f"manifests/{manifest_id}/manifest"
    manifest_bytes = _hashed(feed / f"{manifest}.json", manifest_id)
    shards = {_hex(shard["sha256"]) for shard in json.loads(manifest_bytes)["shards"]}

    def upload_shard(digest: str) -> None:
        name = f"shards/{digest}"
        _immutable(r2, f"{prefix}/{name}", _hashed(feed / name, digest))

    # Bound both queued work and resident shard bodies. Join even on failure
    # before advancing to another batch or publishing either signed document.
    pending = iter(sorted(shards))
    with ThreadPoolExecutor(max_workers=SHARD_WORKERS) as pool:
        while batch := list(islice(pending, SHARD_WORKERS)):
            list(pool.map(upload_shard, batch))

    for name, data in ((manifest, manifest_bytes), (snapshot, snapshot_bytes)):
        signature = _read(feed / f"{name}.sig", 64)
        if len(signature) != 64:
            raise ValueError(f"invalid signature length: {name}.sig")
        _immutable(r2, f"{prefix}/{name}.json", data)
        _immutable(r2, f"{prefix}/{name}.sig", signature)


def _public(key: str, limit: int) -> bytes:
    with closing(HTTPSConnection(ORIGIN, timeout=15)) as connection:
        connection.request(
            "GET", f"/{key}", headers={"User-Agent": "mise-pkg", "Cache-Control": "no-cache"}
        )
        with connection.getresponse() as response:
            if response.status != 200:
                raise RuntimeError(f"public read of {key} returned HTTP {response.status}")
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


def review_digest(path: Path) -> str:
    return _hex(json.loads(_read(path, 4096))["sha256"])


def fetch_rows(digest: str) -> bytes:
    data = _public(f"rows/{_hex(digest)}.json", LIMIT)
    if sha256(data).hexdigest() != digest:
        raise ValueError("catalog rows do not match the reviewed digest")
    return data


def upload_rows(data: bytes) -> None:
    """Stage a public object for review. This never updates the signed feed."""
    if not 0 < len(data) <= LIMIT:
        raise ValueError("invalid row object size")
    _immutable(_R2(), f"rows/{sha256(data).hexdigest()}.json", data)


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

    _publish_objects(r2, prefix, feed, sequence, snapshot_id, expires)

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
