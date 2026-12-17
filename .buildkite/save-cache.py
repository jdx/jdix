"""Bound an optional Buildkite cache upload on Linux and macOS."""

import os
import signal
import subprocess
import sys


def save(seconds, args):
    # Keep the uploader and any archiver in their own group. On timeout
    # the unreaped child still owns its PID, so its group cannot be reused.
    with subprocess.Popen(
        ["buildkite-agent", "cache", "save", *args], start_new_session=True
    ) as agent:
        try:
            return agent.wait(timeout=seconds)
        except subprocess.TimeoutExpired:
            os.killpg(agent.pid, signal.SIGKILL)
            print(f"Cache save timed out after {seconds}s", file=sys.stderr)
            return 124


if __name__ == "__main__":
    raise SystemExit(save(int(sys.argv[1]), sys.argv[2:]))
