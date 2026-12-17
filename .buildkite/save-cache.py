"""Bound an optional Buildkite cache upload on Linux and macOS."""

import os
import signal
import subprocess
import sys
import time


def save(seconds, args):
    cancelled = None

    def cancel(signum, _frame):
        nonlocal cancelled
        cancelled = signum

    # Install handlers before spawning. A cancellation during Popen must
    # still reach the uploader, which runs outside the job's process group.
    for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
        signal.signal(sig, cancel)

    # The separate session lets a timeout kill the whole upload group.
    # If the supervisor itself is killed with SIGKILL, containment relies
    # on the hosted agent destroying the job VM on exit.
    # https://buildkite.com/docs/agent/buildkite-hosted
    with subprocess.Popen(
        ["buildkite-agent", "cache", "save", *args], start_new_session=True
    ) as agent:
        deadline = time.monotonic() + seconds
        while not cancelled and (remaining := deadline - time.monotonic()) > 0:
            try:
                status = agent.wait(timeout=min(remaining, 0.25))
            except subprocess.TimeoutExpired:
                continue
            # The agent is reaped. Honour a cancellation received during
            # wait without signalling a potentially recycled process group.
            return 128 + cancelled if cancelled else status

        # Only signal while the unreaped child still owns its group ID.
        # Leaving the context reaps the child in both cases.
        os.killpg(agent.pid, signal.SIGKILL)
        if cancelled:
            return 128 + cancelled
        print(f"Cache save timed out after {seconds}s", file=sys.stderr)
        return 124


if __name__ == "__main__":
    raise SystemExit(save(int(sys.argv[1]), sys.argv[2:]))
