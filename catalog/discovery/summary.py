"""Render discovery and native verification results as Markdown job summaries.

The summaries only describe evidence already recorded elsewhere. Package
names and checker diagnostics are untrusted text, so each is escaped and
shortened before it reaches the job page.
"""

import json
from pathlib import Path
import re
import sys

from catalog.discovery.outcomes import RETRY_ONCE, RETRYABLE

# Why discovery kept a job out of native verification, or will try it again.
OUTCOMES = {
    "signed_closure": "collected a complete signed closure",
    "closure_limit": "held: closure has more than 48 objects",
    "http_404": "held: no Hydra job or cache entry",
    "invalid_build": "held: Hydra build metadata did not verify",
}
# Why a native check failed. Each label comes from native_worker.reason.
REASONS = {
    "script_entry_point": "excluded: the tool's entry point is a script, not a native executable",
    "executable_not_relocated": "excluded: the executable keeps store paths outside the relocated prefix",
    "executable_outside_output": "excluded: the executable links outside the pinned output",
    "missing_executable": "excluded: no executable with the catalog tool's name",
    "unsupported_file_format": "excluded: a file in the closure stores paths in a format relocation can't rewrite",
    "reference_outside_closure": "excluded: a file names a store path outside the signed closure",
    "unsupported_symlink": "excluded: a dependency has a link that could leave its store object",
    "invalid_signature": "failed: macOS rejected the re-signed executable",
    "unexpected_output": "failed: the install did not produce the pinned output, or relocated no file",
    "timeout": "retry: the check ran out of time",
    "worker_deadline": "retry: the worker reached its install cutoff",
    "archive_unavailable": "retry: a cache archive could not be downloaded",
    "other": "failed: see the diagnostic",
}


def cell(text, limit=160):
    text = " ".join(str(text).split())
    if len(text) > limit:
        text = text[: limit - 1] + "…"
    return re.sub(r"([\\`*_\[\]<>|])", r"\\\1", text)


def code(text, limit=160):
    """A code span. Backslashes show literally inside one, so only a table's
    pipe is escaped, and the fence outgrows any backtick run in the text."""
    text = " ".join(str(text).split())
    if len(text) > limit:
        text = text[: limit - 1] + "…"
    text = text.replace("|", "\\|")
    fence = "`" * (max((len(run) for run in re.findall(r"`+", text)), default=0) + 1)
    pad = " " if text.startswith("`") or text.endswith("`") else ""
    return f"{fence}{pad}{text}{pad}{fence}"


def describe(outcome):
    # Mirrors the page retry rules in daily_scan.
    if outcome.startswith("request_budget_"):
        return "retry: request budget reached, the next collection pass continues"
    if outcome.startswith(RETRYABLE) or outcome in RETRY_ONCE:
        return "retry once: transient network error or Hydra build failure, then held; see each job"
    return OUTCOMES.get(outcome, "held")


def discovery(result, signed, outcomes, offered=(), deferred=()):
    counts = {}
    for job, outcome in outcomes.items():
        counts.setdefault(outcome, []).append(job)
    lines = ["## Nix candidate discovery", ""]
    source = result.get("source", {})
    if source:
        lines.append(f"Release {code(source.get('release', '').rsplit('/', 1)[-1])}, "
                     f"Hydra evaluation {cell(source.get('evaluation', ''))}.")
    replay = result.get("verification_only")
    if replay:
        lines.append("This run replayed the deferred native queue and collected nothing new.")
    lines += [
        "",
        f"- Signed jobs for native verification: **{len(signed)}**"
        + (f" ({len(offered)} offered now, {len(deferred)} deferred)" if offered or deferred else ""),
    ]
    # A replay does not touch the sweep, so it has no sweep status to show.
    if not replay:
        lines += [
            f"- Held in total by this sweep: {result.get('held', 0)}",
            f"- Sweep complete: {'yes' if result.get('complete') else 'no'}",
        ]
    if counts:
        lines += ["", "| Outcome | Jobs | Meaning |", "|---|---:|---|"]
        for outcome, jobs in sorted(counts.items(), key=lambda item: (-len(item[1]), item[0])):
            lines.append(f"| {code(outcome)} | {len(jobs)} | {describe(outcome)} |")
        held = sorted(job for job, outcome in outcomes.items() if outcome != "signed_closure")
        if held:
            lines += ["", "<details><summary>Jobs not collected</summary>", ""]
            # The same transient outcome is either a first failure queued for
            # the next collection pass or a second one that is now held.
            retries = set(result.get("retry_jobs", []))

            def disposition(job):
                outcome = outcomes[job]
                if not (outcome.startswith(RETRYABLE) or outcome in RETRY_ONCE):
                    return ""
                return " (retry pending for the next collection pass)" if job in retries else " (held after its retry)"

            lines += [f"- {cell(job)}: {code(outcomes[job])}{disposition(job)}" for job in held]
            lines += ["", "</details>"]
    return "\n".join(lines) + "\n"


def native(evidence):
    summary = json.loads((evidence / "summary.json").read_text())
    plan = json.loads((evidence / "plan.json").read_text())
    receipts = json.loads((evidence / "receipts.json").read_text())
    jobs = [job for batch in plan["batches"] for job in batch]
    if len(jobs) != len(receipts):
        raise ValueError("receipts do not match the plan")
    system = summary.get("system", "")
    total = len(receipts)
    lines = [
        f"## Native verification: {cell(system)} page {cell(summary.get('page', 0))}",
        "",
        f"**{summary['native_passes']} of {total} passed**, {summary['blocked']} blocked. "
        "Passes are unauthenticated observations for review only.",
    ]
    failed = [(job, receipt) for job, receipt in zip(jobs, receipts) if not receipt["passed"]]
    if failed:
        lines += ["", "| Reason | Rows | Meaning |", "|---|---:|---|"]
        for label, count in sorted(summary.get("reasons", {}).items(), key=lambda item: (-item[1], item[0])):
            lines.append(f"| {code(label)} | {count} | {REASONS.get(label, 'failed')} |")
        lines += ["", "| Tool | Version | Reason | Seconds | Diagnostic |", "|---|---|---|---:|---|"]
        for job, receipt in failed:
            pin = job["resolution"]
            lines.append(f"| {cell(pin['tool'])} | {cell(pin['version'])} | {code(receipt.get('reason', ''))} "
                         f"| {cell(receipt.get('seconds', ''))} | {cell(receipt.get('diagnostic', ''))} |")
    passed = sorted(f"{job['resolution']['tool']}@{job['resolution']['version']}"
                    for job, receipt in zip(jobs, receipts) if receipt["passed"])
    if passed:
        lines += ["", "<details><summary>Passed</summary>", "", ", ".join(cell(p) for p in passed), "", "</details>"]
    return "\n".join(lines) + "\n"


if __name__ == "__main__":
    if len(sys.argv) == 3 and sys.argv[1] == "native":
        sys.stdout.write(native(Path(sys.argv[2])))
    else:
        sys.exit("usage: summary native EVIDENCE")
