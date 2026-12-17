"""Fetch reviewed rows or stage an unsigned candidate for review."""

from hashlib import sha256
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory

from catalog import r2

REVIEW = Path(__file__).with_name("review.json")


def verify(executable: Path, review: Path, path: Path) -> bytes:
    return subprocess.check_output(
        [executable, "catalog", "verify-rows", review, path],
        stdin=subprocess.DEVNULL, env={}, timeout=60,
    )


def approved(executable: Path) -> bytes:
    # Only the digest enters the fixed R2 URL. Rust checks the entire review
    # descriptor and the canonical rows before any consumer gets the bytes.
    digest = r2.review_digest(REVIEW)
    with TemporaryDirectory() as tmp:
        path = Path(tmp) / "rows.json"
        path.write_bytes(r2.fetch_rows(digest))
        return verify(executable, REVIEW, path)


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
    cli = Path("target/debug/mise-pkg").resolve()
    if sys.argv[1:2] == ["fetch"] and len(sys.argv) <= 3:
        sys.stdout.buffer.write(approved(Path(sys.argv[2]).resolve() if len(sys.argv) == 3 else cli))
    elif len(sys.argv) == 3 and sys.argv[1] == "stage":
        stage(cli, Path(sys.argv[2]))
    else:
        sys.exit("usage: python3 -m catalog.rows fetch [CLI] | stage BUNDLE")
