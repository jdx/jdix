"""Fetch reviewed rows or stage an unsigned candidate for review."""

from __future__ import annotations

from hashlib import sha256
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory

from catalog import r2

REVIEW = Path(__file__).with_name("review.json")


def resolution(row):
    if isinstance(row, dict) and row.keys() == {"preferred"}:
        return row["preferred"]
    return row


def verify(executable: Path, review: Path, path: Path) -> bytes:
    return subprocess.check_output(
        [executable, "catalog", "verify-rows", review, path],
        stdin=subprocess.DEVNULL, env={}, timeout=60,
    )


def approved(executable: Path, review: Path | None = None) -> bytes:
    # Only the digest enters the fixed R2 URL. Rust checks the entire review
    # descriptor and the canonical rows before any consumer gets the bytes.
    review = REVIEW if review is None else review
    digest = r2.review_digest(review)
    with TemporaryDirectory() as tmp:
        path = Path(tmp) / "rows.json"
        path.write_bytes(r2.fetch_rows(digest))
        return verify(executable, review, path)


def stage(executable: Path, bundle: Path) -> None:
    review = bundle / "review.json"
    digest = r2.review_digest(review)
    path = bundle / "rows" / f"{digest}.json"
    # Upload only the exact bytes verified by Rust, never a second file read.
    data = verify(executable, review, path)
    if sha256(data).hexdigest() != digest:
        raise ValueError("unexpected digest for verified rows")
    r2.upload_rows(data)


if __name__ == "__main__":
    if len(sys.argv) == 3 and sys.argv[1] == "fetch":
        sys.stdout.buffer.write(approved(Path(sys.argv[2]).resolve()))
    elif len(sys.argv) == 4 and sys.argv[1] == "stage":
        stage(Path(sys.argv[2]).resolve(), Path(sys.argv[3]))
    else:
        sys.exit("usage: python3 -m catalog.rows fetch CLI | stage CLI BUNDLE")
