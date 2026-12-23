#!/usr/bin/env python3
"""Render results.json (and realize.json and develop.json, when present) as
Markdown tables.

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
    "not-ready": "**not ready**",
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


# The system right after the category: packages.<system>.<name>.
SYSTEM = re.compile(r"^([^.]+)\.(?:x86_64|aarch64)-(?:linux|darwin)(?=\.|$)")


def selection(row):
    attribute = row.get("nix_attribute")
    if attribute and attribute != "unknown":
        return SYSTEM.sub(r"\1", attribute)
    native = row["native"].get("attribute")
    if native:
        return SYSTEM.sub(r"\1", native)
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
            # A baseline compared under the other policy differs by policy,
            # not by a change on main.
            label = "main"
            if bool(before.get("ifd")) != bool(row.get("ifd")):
                label = "with IFD" if before.get("ifd") else "without IFD"
            verdict += f" ({label}: {VERDICT.get(before['verdict'], before['verdict'])})"
        errors = []
        if native.get("status") != "ok" and row["verdict"] != "both-absent":
            errors.append("native: " + short(native.get("error")))
        if row["verdict"] == "not-ready" and native.get("status") != "skipped":
            errors.append(short(row.get("not_ready", "not ready: no recorded reason")))
        if native.get("setup_error"):
            errors.append("setup: " + short(native["setup_error"]))
        if nix.get("status") == "error":
            errors.append("Nix: " + short(nix.get("error")))
        if row["verdict"] == "both-absent":
            errors.append("no such output")
        out.append(
            f"| {row['project']} | `{selection(row)}` | {result(native, 'error')} | {result(nix)} | "
            f"{verdict} | {'<br>'.join(errors)} | {cost(native)} | {cost(nix)} |"
        )
    return "\n".join(out)


def first_error(result):
    online, offline = result.get("online", {}), result.get("offline", {})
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
    return error


def resources(offline):
    """Peak RSS and the disk use of the offline run's store and prefixes."""
    if offline.get("peak_rss_mib") is None:
        return "–"
    disk = offline.get("disk_mib", {})
    # The shared /nix/store of the system store mode is not measured.
    store = "?" if "/nix/store" in disk else disk.get("s", 0)
    prefixes = sum(v for k, v in disk.items() if k != "s" and isinstance(v, int))
    return f"{offline['peak_rss_mib']} MiB / {store} + {prefixes} MiB"


def realize_table(realized, rows):
    # The attribute is the compared row whose derivation was realized.
    # A package and a dev shell may share a derivation; name the package.
    attributes = {}
    for row in rows:
        if row.get("native", {}).get("drv_path"):
            attributes.setdefault((row["id"], row["native"]["drv_path"]), selection(row))
    out = [
        "| Project | Package | Planned (cached / fetch / build) | Prime | Cold offline | Warm offline "
        "| Peak RSS / disk (store + prefixes) | Smoke test | Error |",
        "|---|---|---|---|---|---|---|---|---|",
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
        error = first_error(r)
        smoke = r.get("smoke", {})
        smoke_text = smoke.get("status", "–")
        if smoke.get("output"):
            smoke_text += ": " + short(smoke["output"].splitlines()[0], 60)
        out.append(
            f"| {r['project']} | `{attribute}` | {planned} | {prime} | {seconds(runs.get('cold'))} | "
            f"{seconds(runs.get('warm'))} | {resources(offline)} | {smoke_text} | {short(error)} |"
        )
    return "\n".join(out)


def develop_table(developed, rows):
    # As for realization, name the compared shell whose derivation ran, so a
    # result from an earlier selection shows as unmatched.
    attributes = {(row["id"], row["native"]["drv_path"]): selection(row)
                  for row in rows if row["kind"] == "shell" and row.get("native", {}).get("drv_path")}
    out = [
        "| Project | Dev shell | Prime | Offline staging | Command (cold / warm) | Peak RSS / disk (store) "
        "| Output | Error |",
        "|---|---|---|---|---|---|---|---|",
    ]
    for pid in sorted(developed):
        r = developed[pid]
        online, offline = r.get("online", {}), r.get("offline", {})
        prime = f"{online.get('wall_seconds', 0):.0f} s, {online.get('status')}" if online else "–"
        runs = {run.get("run"): run for run in offline.get("runs", [])}
        staging = f"{offline['stage_seconds']:.1f} s" if offline.get("stage_seconds") is not None else "–"
        command = " / ".join(
            f"{runs[k]['seconds']:.1f} s" if k in runs and runs[k].get("exit") == 0 else "–" for k in ("cold", "warm")
        )
        disk = offline.get("disk_mib", {}).get("s")
        cost = f"{offline['peak_rss_mib']} MiB / {disk} MiB" if offline.get("peak_rss_mib") is not None else "–"
        output = runs.get("cold", {}).get("stdout", "")
        # A failed command records its exit and stderr but no error, and a
        # failure online skips the offline pass.
        failed = (run for mode in (online, offline) for run in mode.get("runs", [])
                  if run.get("exit") not in (0, None))
        error = first_error(r) or next((run.get("stderr", "") for run in failed), "")
        drv = online.get("drv_path") or offline.get("drv_path")
        attribute = attributes.get((pid, drv), f"{r['kind']} (unmatched)")
        out.append(
            f"| {r['project']} | `{attribute}` | {prime} | {staging} | {command} | "
            f"{cost} | {short(output, 30)} | {short(error)} |"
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
    developed = results / "develop.json"
    if developed.exists():
        print()
        print(develop_table(json.loads(developed.read_text()), rows))


if __name__ == "__main__":
    main()
