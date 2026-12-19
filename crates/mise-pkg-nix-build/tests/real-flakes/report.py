#!/usr/bin/env python3
"""Render results.json (and realize.json, when present) as Markdown tables.

Usage: report.py RESULTS_DIR [BASELINE_RESULTS_DIR]
"""

import json
import re
import sys
from pathlib import Path

VERDICT = {
    "match": "match",
    "mismatch": "**mismatch**",
    "replay-error": "**replay error**",
    "native-error": "**native only fails**",
    "nix-error": "**Nix only fails**",
    "both-error": "both fail",
    "both-absent": "absent",
    "native-only": "**native only selects**",
    "setup-error": "**setup fails**",
}


def short(error, limit=110):
    if not error:
        return ""
    error = error.replace("invalid build input: ", "")
    error = re.sub(r"^flake (package|app|dev shell): ", "", error)
    lines = [l.strip() for l in error.splitlines() if l.strip()]
    nix_error = [l for l in lines if l.startswith("error:")]
    text = nix_error[-1] if nix_error else lines[0] if lines else ""
    text = re.sub(r"/nix/store/[a-z0-9]{32}-", "…-", text)
    text = text.replace("|", "\\|")
    return text if len(text) <= limit else text[: limit - 1] + "…"


def selection(row):
    attribute = row.get("nix_attribute")
    if attribute and attribute != "unknown":
        return attribute.replace(".x86_64-linux", "")
    native = row["native"].get("attribute")
    if native:
        return native.replace(".x86_64-linux", "")
    return {"package": "packages.default", "app": "apps.default", "shell": "devShells.default"}[row["kind"]]


def result(side, absent="absent"):
    status = side.get("status")
    if status == "ok":
        return f"ok ({side.get('derivations')} drv)"
    if status == "absent":
        return absent
    if status == "skipped":
        return "–"
    return "error"


def cost(side):
    if side.get("seconds") is None:
        return "–"
    return f"{side['seconds']:.2f} s / {side['rss_mib']} MiB"


def table(rows, baseline):
    out = [
        "| Project | Selection | Native | Nix 2.36 | Verdict | Error | Native time / RSS | Nix time / RSS |",
        "|---|---|---|---|---|---|---|---|",
    ]
    for row in rows:
        native, nix = row["native"], row["nix"]
        verdict = VERDICT.get(row["verdict"], row["verdict"])
        before = baseline.get((row["id"], row["kind"]))
        if before and before["verdict"] != row["verdict"]:
            verdict += f" (main: {VERDICT.get(before['verdict'], before['verdict'])})"
        errors = []
        if native.get("status") != "ok" and row["verdict"] != "both-absent":
            errors.append("native: " + short(native.get("error")))
        if native.get("seed_error"):
            errors.append("setup: " + short(native["seed_error"]))
        if nix.get("status") == "error":
            errors.append("Nix: " + short(nix.get("error")))
        if row["verdict"] == "both-absent":
            errors.append("no such output")
        out.append(
            f"| {row['project']} | `{selection(row)}` | {result(native, 'error')} | {result(nix)} | "
            f"{verdict} | {'<br>'.join(errors)} | {cost(native)} | {cost(nix)} |"
        )
    return "\n".join(out)


def realize_table(realized, rows):
    # The attribute is the compared row whose derivation was realized.
    # A package and a dev shell may share a derivation; name the package.
    attributes = {}
    for row in rows:
        if row.get("native", {}).get("drv_path"):
            attributes.setdefault((row["id"], row["native"]["drv_path"]), selection(row))
    out = [
        "| Project | Package | Planned (cached / fetch / build) | Prime | Cold offline | Warm offline | Smoke test | Error |",
        "|---|---|---|---|---|---|---|---|",
    ]
    for pid in sorted(realized):
        r = realized[pid]
        online, offline = r.get("online", {}), r.get("offline", {})
        attribute = attributes.get((pid, online.get("drv_path")), f"{r['kind']} (unmatched)")
        runs = {run.get("run"): run for run in offline.get("runs", [])}
        plan = next((run.get("plan") for run in online.get("runs", []) if run.get("plan")), None)
        planned = f"{plan['cached']} / {plan['fetches']} / {plan['builds']}" if plan else "–"

        def seconds(run):
            if not run:
                return "–"
            if run.get("error"):
                return "error"
            return f"{run['seconds']:.1f} s"

        prime = f"{online.get('wall_seconds', 0):.0f} s, {online.get('status')}" if online else "–"
        error = online.get("error") or next(
            (run["error"] for run in online.get("runs", []) if run.get("error")), ""
        ) or offline.get("error") or next(
            (run["error"] for run in offline.get("runs", []) if run.get("error")), ""
        )
        # Private work paths are machine-local: keep the store base name.
        error = re.sub(r"/\S*?/[sb]/(?:[0-9a-f]{64}/)?(?=[0-9a-z]{32}-)", "<store>/", error)
        # Nested I/O errors end with the cause: keep the outer and inner parts.
        parts = error.split(": ")
        if len(parts) > 2:
            error = f"{parts[0]}: … {parts[-1]}"
        smoke = r.get("smoke", {})
        smoke_text = smoke.get("status", "–")
        if smoke.get("output"):
            smoke_text += ": " + short(smoke["output"].splitlines()[0], 60)
        out.append(
            f"| {r['project']} | `{attribute}` | {planned} | {prime} | {seconds(runs.get('cold'))} | "
            f"{seconds(runs.get('warm'))} | {smoke_text} | {short(error)} |"
        )
    return "\n".join(out)


def main():
    results = Path(sys.argv[1])
    rows = json.loads((results / "results.json").read_text())
    baseline = {}
    if len(sys.argv) > 2:
        for row in json.loads((Path(sys.argv[2]) / "results.json").read_text()):
            baseline[(row["id"], row["kind"])] = row
    print(table(rows, baseline))
    realized = results / "realize.json"
    if realized.exists():
        print()
        print(realize_table(json.loads(realized.read_text()), rows))


if __name__ == "__main__":
    main()
