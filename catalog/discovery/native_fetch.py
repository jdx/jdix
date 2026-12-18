"""Read one size-bounded archive in a disposable network process."""

from contextlib import closing
import http.client
import re
import sys

ALPHABET = "0123456789abcdfghijklmnpqrsvwxyz"
ARCHIVE = re.compile(rf"nar/[01][{ALPHABET}]{{51}}\.nar(?:\.zst)?")


def fetch(key, size):
    if not ARCHIVE.fullmatch(key) or not 0 < size <= 768 << 20:
        raise ValueError("unexpected cache path or size")
    with closing(http.client.HTTPSConnection("cache.nixos.org", timeout=30)) as conn:
        conn.request("GET", "/" + key, headers={"User-Agent": "mise-pkg-native-verification"})
        with conn.getresponse() as response:
            if response.status != 200 or response.length not in (None, size):
                raise ValueError(f"unexpected cache response for {key}: {response.status}")
            return response.read(size + 1)


if __name__ == "__main__":
    try:
        sys.stdout.buffer.write(fetch(sys.argv[1], int(sys.argv[2])))
    except (OSError, http.client.HTTPException, ValueError) as error:
        sys.exit(f"{type(error).__name__}: {error}")
