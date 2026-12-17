"""Independent, compare-and-swap record of each signed channel advance."""

import base64
import json
import os
import subprocess

from catalog.r2 import parse_pointer

REPO = "repos/jdx/mise-pkg"
BRANCH = "codex/index-journal"


def github(path, payload=None):
    cmd = ["gh", "api", f"{REPO}/{path}"]
    if payload is not None:
        cmd += ["--method", "PUT", "--input", "-"]
    return json.loads(
        subprocess.check_output(
            cmd,
            input=None if payload is None else json.dumps(payload).encode(),
            timeout=45,
            env={k: os.environ[k] for k in ("PATH", "HOME", "GH_TOKEN")},
        )
    )


def checkpoint(data):
    if data is None:
        return "new"
    sequence, digest = parse_pointer(data)
    return f"{sequence}:{digest}"


class Journal:
    """Missing state always fails. Bootstrap a fresh key's journal out of band."""

    def __init__(self, key_id, remote):
        self.path = f"contents/{key_id}.json"
        result = github(f"{self.path}?ref={BRANCH}")
        self.sha = result["sha"]
        state = json.loads(base64.b64decode(result["content"]))
        if state["key"] != key_id:
            raise ValueError("wrong signing key for journal")
        self.key = key_id
        confirmed = state["confirmed"]
        pending = state["pending"]
        self.sequence = state["reserved"]
        if type(self.sequence) is not int or self.sequence < 0:
            raise ValueError("invalid reserved sequence")
        floor = parse_pointer(confirmed.encode())[0] if confirmed is not None else 0
        if floor > self.sequence or (
            pending is not None
            and not (floor < parse_pointer(pending.encode())[0] == self.sequence)
        ):
            raise ValueError("inconsistent publication journal")
        # A previous run might have advanced R2 but lost the response.
        if pending is not None and remote == pending.encode():
            self.previous = remote
            self.save(None)
        else:
            self.previous = confirmed.encode() if confirmed is not None else None
            if self.previous != remote:
                raise ValueError("R2 pointer does not match the independent journal")

    def save(self, pending):
        state = {
            "key": self.key,
            "reserved": self.sequence,
            "confirmed": self.previous.decode() if self.previous else None,
            "pending": pending.decode() if pending else None,
        }
        result = github(
            self.path,
            {
                "branch": BRANCH,
                "sha": self.sha,
                "message": f"chore: record Nix catalog sequence {self.sequence} [skip ci]",
                "content": base64.b64encode(
                    (json.dumps(state) + "\n").encode()
                ).decode(),
            },
        )
        self.sha = result["content"]["sha"]

    def reserve(self):
        # Reserve before using the signing key. A failed attempt burns its sequence.
        self.sequence += 1
        self.save(None)
        return self.sequence

    def prepared(self, pointer):
        if parse_pointer(pointer)[0] != self.sequence:
            raise ValueError("staged sequence differs from reservation")
        self.save(pointer)

    def confirm(self, pointer):
        self.previous = pointer
        self.save(None)
