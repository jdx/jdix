#!/usr/bin/env python3
"""Sweep a fixed sample of nixpkgs attributes through the native evaluator
and official Nix 2.36. See README.md ("nixpkgs sweep").

Both sides evaluate `legacyPackages.<system>.<attr>` of a small wrapper flake
whose only input is the pinned nixpkgs, so the selection is the one
`nix build nixpkgs#<attr>` makes. It reuses run.py's sandboxes, private Nix
store and native `eval` subcommand.

    nixpkgs.py DATA BINARY prepare        # wrapper flake + verified nixpkgs NAR
    nixpkgs.py DATA BINARY sample         # write DATA/nixpkgs/sample.tsv
    nixpkgs.py DATA BINARY run [--jobs N] [--only-set top] [--limit N]
    nixpkgs.py DATA BINARY report [--baseline OTHER_RESULTS]
    nixpkgs.py DATA BINARY top BREW_ANALYTICS.json   # refresh nixpkgs-top.txt

Results go to DATA/nixpkgs/<results>/rows.jsonl, one JSON object per line,
appended as attributes finish, so an interrupted run resumes where it stopped.
A results directory belongs to one binary and sample, and to one run at a time.
"""

import argparse
import collections
import concurrent.futures
import fcntl
import hashlib
import json
import os
import random
import re
import shutil
import signal
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
# `python3 -I` leaves the script's directory off sys.path.
sys.path.insert(0, str(HERE))
import run  # noqa: E402

# nixpkgs-unstable of 2026-12-15, as cohort project 26 locks it.
REV = "082643466abda56ec087bdb1279e1e1777d9c5ca"
NAR_HASH = "sha256-2VVwU8LVi3pCaTKz7EF8w75z/H5ATOS0bn8xeiRgv70="
LAST_MODIFIED = 1797314405
PID = "nixpkgs"
SEED = "mise-pkg-nixpkgs-sweep-2026-12-18"
TIMEOUT = 600
# The verdict rule. A row from another rule is evaluated again on resume, and
# the newer row replaces it: load_rows keeps the last row for each key.
# 2: a match also needs the same selected output name and path.
RULE = 2
# Sample sizes.
RANDOM_TOP_LEVEL = 3000
RANDOM_PYTHON = 500
DARWIN_TOP = 300

FLAKE_NIX = f"""{{
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/{REV}";
  outputs = {{ nixpkgs, ... }}: {{ inherit (nixpkgs) legacyPackages; }};
}}
"""
FLAKE_LOCK = {
    "nodes": {
        "nixpkgs": {
            "locked": {"lastModified": LAST_MODIFIED, "narHash": NAR_HASH, "owner": "NixOS",
                       "repo": "nixpkgs", "rev": REV, "type": "github"},
            "original": {"owner": "NixOS", "repo": "nixpkgs", "rev": REV, "type": "github"},
        },
        "root": {"inputs": {"nixpkgs": "nixpkgs"}},
    },
    "root": "root",
    "version": 7,
}
# drvPath, the selected output's path and its name, as `nix build` picks it.
NIX_APPLY = 'p: [ p.drvPath p.outPath (p.outputName or "out") ]'
SIMPLE = re.compile(r"^[A-Za-z_][A-Za-z0-9_'-]*$")


def git(project, *args, env=None):
    home = tempfile.mkdtemp()
    try:
        base = {"PATH": os.environ["PATH"], "HOME": home, "GIT_CONFIG_NOSYSTEM": "1",
                "GIT_CONFIG_GLOBAL": "/dev/null", "GIT_TERMINAL_PROMPT": "0"}
        cmd = ["git", "-c", "core.hooksPath=/dev/null", "-c", "init.defaultBranch=main",
               "-C", str(project), *args]
        return subprocess.run(cmd, env={**base, **(env or {})}, check=True,
                              capture_output=True).stdout
    finally:
        shutil.rmtree(home, ignore_errors=True)


def prepare(data, binary):
    """The wrapper flake as a one-commit Git repository with fixed dates, so
    its revision and NAR hash are the same on every machine, and the nixpkgs
    NAR verified into the cache (downloaded unless present)."""
    project = data / "git" / PID
    project.mkdir(parents=True, exist_ok=True)
    (project / "flake.nix").write_text(FLAKE_NIX)
    (project / "flake.lock").write_text(json.dumps(FLAKE_LOCK, indent=2, sort_keys=True) + "\n")
    if not (project / ".git").exists():
        git(project, "init", "-q")
    git(project, "add", "flake.nix", "flake.lock")
    if git(project, "status", "--porcelain").strip() or not (project / ".git" / "refs" / "heads" / "main").exists():
        stamp = "2026-12-18T00:00:00Z"
        ident = {"GIT_AUTHOR_NAME": "sweep", "GIT_AUTHOR_EMAIL": "sweep@invalid",
                 "GIT_COMMITTER_NAME": "sweep", "GIT_COMMITTER_EMAIL": "sweep@invalid",
                 "GIT_AUTHOR_DATE": stamp, "GIT_COMMITTER_DATE": stamp}
        git(project, "commit", "-q", "--allow-empty", "-m", "nixpkgs sweep wrapper", env=ident)
    rev = git(project, "rev-parse", "HEAD").decode().strip()
    modified = git(project, "log", "-1", "--format=%ct").decode().strip()
    (data / "git" / f"{PID}.tracked").write_bytes(git(project, "ls-files", "-s", "-z"))
    (data / "git" / f"{PID}.meta").write_text(f"{rev} {modified}\n")
    (data / "nars").mkdir(exist_ok=True)
    out = subprocess.run([str(binary), "fetch", str(data / "nars"), str(project),
                          str(data / "git" / f"{PID}.tracked"), rev, modified],
                         check=True, capture_output=True, text=True).stdout
    print(out.strip(), file=sys.stderr)
    report = json.loads(out.splitlines()[-1])
    if report.get("status") != "ok":
        sys.exit("fetching the pinned nixpkgs failed")
    # The tool succeeds without an input it cannot have.
    missing = run.missing_inputs(project, data / "nars", report.get("unavailable") or {})
    if missing:
        sys.exit("the pinned nixpkgs is not in the cache: " + "; ".join(missing))


def nix_setup(data, system):
    # Sweeps with different results names share Nix and this store. Unpack
    # and seed one at a time.
    (data / "work").mkdir(parents=True, exist_ok=True)
    with open(data / "work" / f"{PID}.lock", "w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        nix = run.Nix(data, system)
        dirs = run.Dirs(data, PID, nix.ifd)
        dirs.make()
        error = run.seed(nix, data, PID, dirs)
    if error:
        sys.exit(error)
    return nix, dirs


def nix_json(nix, dirs, data, args, name):
    # Per process: concurrent samplers share this work directory.
    out, err = dirs.work / f"{name}.{os.getpid()}.json", dirs.work / f"{name}.{os.getpid()}.err"
    rc, *_ = nix.run(dirs, data / "git" / PID, args, out, err)
    if rc:
        sys.exit(f"nix {' '.join(args)} failed: {err.read_text()[-2000:]}")
    return json.loads(out.read_text())


def quoted(attr):
    """An attribute path with each unusual component quoted, as both CLIs
    read it. Components quoted already stay as they are."""
    parts = re.findall(r'"[^"]*"|[^.]+', attr)
    return ".".join(c if c.startswith('"') or SIMPLE.match(c) else f'"{c}"' for c in parts)


def sample(data, top_file, wide):
    """The fixed sample: every name in nixpkgs-top.txt that this nixpkgs has,
    a seeded random sample of other top-level names and of python3Packages,
    and the first DARWIN_TOP of the top names for aarch64-darwin. With
    `wide`, sample-wide.tsv instead: every top-level name, a seeded random
    sample of WIDE_DARWIN for aarch64-darwin and of WIDE_NESTED names from
    each package set in NESTED."""
    nix, dirs = nix_setup(data, "x86_64-linux")
    if wide:
        return sample_wide(data, nix, dirs)
    names = nix_json(nix, dirs, data, ["eval", "--json", f"{run.FLAKE}#legacyPackages.x86_64-linux",
                                       "--apply", "builtins.attrNames"], "names")
    python = nix_json(nix, dirs, data, ["eval", "--json", f"{run.FLAKE}#legacyPackages.x86_64-linux",
                                        "--apply", "p: builtins.attrNames p.python3Packages"], "names-python")
    known = set(names)
    top = [n for n in top_file.read_text().split() if n in known]
    rng = random.Random(SEED)
    rest = sorted(known - set(top))
    picked = rng.sample(rest, min(RANDOM_TOP_LEVEL, len(rest)))
    py = rng.sample(sorted(python), min(RANDOM_PYTHON, len(python)))
    # An attribute path names one attribute per component: quote any name
    # with a dot or other unusual character.
    q = quoted_component
    rows = [("x86_64-linux", "top", q(n)) for n in top]
    rows += [("x86_64-linux", "random", q(n)) for n in sorted(picked)]
    rows += [("x86_64-linux", "python", f"python3Packages.{q(n)}") for n in sorted(py)]
    rows += [("aarch64-darwin", "darwin", q(n)) for n in top[:DARWIN_TOP]]
    out = data / PID / "sample.tsv"
    out.parent.mkdir(exist_ok=True)
    publish(out, "".join(f"{s}\t{k}\t{a}\n" for s, k, a in rows).encode())
    print(f"{len(top)} top, {len(picked)} random of {len(rest)}, {len(py)} python of {len(python)}, "
          f"{min(DARWIN_TOP, len(top))} darwin -> {out}", file=sys.stderr)


# Package sets with their own attribute names, sampled by `sample --wide`.
NESTED = ["haskellPackages", "perlPackages", "rPackages", "nodePackages", "ocamlPackages",
          "vimPlugins", "emacsPackages", "linuxPackages", "luaPackages", "rubyPackages",
          "python3Packages", "kdePackages", "gnome", "xorg", "texlivePackages",
          "coqPackages", "beamPackages", "lispPackages_new", "gst_all_1", "php.packages",
          "tclPackages", "idrisPackages", "chickenPackages", "akkuPackages"]
WIDE_DARWIN = 3000
WIDE_NESTED = 200


def sample_wide(data, nix, dirs):
    sets = " ".join(f'"{s}"' for s in NESTED)
    expr = (f"p: builtins.listToAttrs (map (s: {{ name = s; value = let v = builtins.tryEval "
            f"(let x = p.lib.attrByPath (p.lib.splitString \".\" s) null p; in "
            f"if builtins.isAttrs x then builtins.attrNames x else []); in "
            f"if v.success then v.value else []; }}) [ {sets} ])")
    nested = nix_json(nix, dirs, data, ["eval", "--json", f"{run.FLAKE}#legacyPackages.x86_64-linux",
                                        "--apply", expr], "names-nested")
    names = nix_json(nix, dirs, data, ["eval", "--json", f"{run.FLAKE}#legacyPackages.x86_64-linux",
                                       "--apply", "builtins.attrNames"], "names")
    darwin = nix_json(nix, dirs, data, ["eval", "--json", f"{run.FLAKE}#legacyPackages.aarch64-darwin",
                                        "--apply", "builtins.attrNames"], "names-darwin")
    rng = random.Random(SEED + "-wide")
    rows = [("x86_64-linux", "all", quoted_component(n)) for n in sorted(names)]
    rows += [("aarch64-darwin", "darwin-random", quoted_component(n))
             for n in sorted(rng.sample(sorted(darwin), min(WIDE_DARWIN, len(darwin))))]
    for name in NESTED:
        members = sorted(nested.get(name, []))
        picked = sorted(rng.sample(members, min(WIDE_NESTED, len(members))))
        rows += [("x86_64-linux", name, f"{name}.{quoted_component(m)}") for m in picked]
        print(f"{name}: {len(picked)} of {len(members)}", file=sys.stderr)
    out = data / PID / "sample-wide.tsv"
    out.parent.mkdir(exist_ok=True)
    publish(out, "".join(f"{s}\t{k}\t{a}\n" for s, k, a in rows).encode())
    print(f"{len(rows)} rows -> {out}", file=sys.stderr)


def quoted_component(name):
    return name if SIMPLE.match(name) else f'"{name}"'


def slug(system, attr):
    """A log directory per attribute. The digest keeps distinct attributes
    apart after unusual characters are replaced and long names cut."""
    safe = re.sub(r"[^A-Za-z0-9_.+-]", "_", attr)
    digest = hashlib.sha256(attr.encode()).hexdigest()[:12]
    return f"{system}/{safe[:120]}-{digest}"


def native(data, binary, system, attr, out):
    sandbox, inner = run.native_command(data, binary, PID, "package", quoted(attr),
                                        out / "native.json", system)
    with open(out / "native.out", "wb") as so, open(out / "native.err", "wb") as se:
        rc, secs, rss = run.measured(sandbox, inner, so, se, timeout=TIMEOUT, mounts=[])
    try:
        row = json.loads((out / "native.out").read_text().splitlines()[-1])
    except (IndexError, json.JSONDecodeError):
        tail = (out / "native.err").read_text(errors="replace")[-1500:]
        row = {"status": "error", "stage": "timeout" if rc == 124 else "crash", "error": f"exit {rc}: {tail}"}
    # The closure document is large; keep only what a mismatch needs.
    row.update(exit=rc, seconds=secs, rss_mib=rss)
    return row


def official(nix, dirs, data, system, attr, out):
    installable = f"{run.FLAKE}#legacyPackages.{system}.{quoted(attr)}"
    sandbox, inner = nix.command(dirs, data / "git" / PID, ["eval", "--json", installable, "--apply", NIX_APPLY])
    with open(out / "nix.json", "wb") as so, open(out / "nix.err", "wb") as se:
        rc, secs, rss = run.measured(sandbox, inner, so, se, timeout=TIMEOUT)
    row = {"exit": rc, "seconds": secs, "rss_mib": rss}
    if rc:
        row.update(status="error", error=(out / "nix.err").read_text(errors="replace")[-12000:])
        if rc == 124:
            row["stage"] = "timeout"
        return row
    drv, path, output = json.loads((out / "nix.json").read_text())
    row.update(status="ok", drv_path=drv, out_path=path, output_name=output)
    return row


def show_official(nix, dirs, data, drv, out):
    """The official closure of a mismatching derivation, for run.compare."""
    sandbox, inner = nix.command(dirs, data / "git" / PID, ["derivation", "show", "--recursive", drv])
    with open(out / "nix.show.json", "wb") as so, open(out / "nix.show.err", "wb") as se:
        rc, *_ = run.measured(sandbox, inner, so, se, timeout=TIMEOUT)
    return None if rc else json.loads((out / "nix.show.json").read_text())


def verdict(n, x):
    if n.get("status") != "ok" and x.get("status") != "ok":
        return "both-error"
    if n.get("status") != "ok":
        return "native-error"
    if x.get("status") != "ok":
        return "nix-error"
    # Both the derivation and the output each side selects, with its path.
    selected = n.get("output_name")
    same = (n.get("drv_path") == x["drv_path"] and selected == x["output_name"]
            and selected is not None and n.get("outputs", {}).get(selected) == x["out_path"])
    return "match" if same else "mismatch"


def evaluate(data, binary, nixes, results, system, kind, attr):
    """Evaluates in a staging directory. run_sweep moves its logs into
    place only if it keeps the row, so a failed retry leaves the evidence
    of the row it keeps."""
    out = results / ".staging" / slug(system, attr)
    shutil.rmtree(out, ignore_errors=True)
    out.mkdir(parents=True, exist_ok=True)
    nix, dirs = nixes[system]
    n = native(data, binary, system, attr, out)
    x = official(nix, dirs, data, system, attr, out)
    row = {"system": system, "set": kind, "attr": attr, "native": n, "nix": x, "verdict": verdict(n, x),
           "rule": RULE}
    if row["verdict"] == "mismatch":
        document = show_official(nix, dirs, data, x["drv_path"], out)
        if document is not None and (out / "native.json").exists():
            native_doc = json.loads((out / "native.json").read_text())
            row["diff"] = run.compare(native_doc, document, run.strip(x["drv_path"]))
    else:
        for name in ("native.json", "nix.json", "native.out"):
            (out / name).unlink(missing_ok=True)
        if row["verdict"] == "match":
            shutil.rmtree(out, ignore_errors=True)
    return row


def sha256_file(path):
    digest = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def publish(path, data):
    """Write `path` whole or not at all."""
    staged = path.with_name(f".{path.name}.{os.getpid()}")
    staged.write_bytes(data)
    os.replace(staged, path)


def claim(results, binary, sample):
    """Take the results directory for this run. Fails if another run holds
    it, or if its rows came from a different binary or sample: resuming
    would then keep verdicts this binary never produced. Returns the lock,
    held while the file stays open, the binary staged in the directory and
    the sample's text: the run evaluates exactly what it hashed, even if
    either is rebuilt meanwhile."""
    lock = open(results / "lock", "w")
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        sys.exit(f"{results} is in use by another run")
    staged = results / "real-flakes"
    publish(staged, binary.read_bytes())
    staged.chmod(0o555)
    text = sample.read_bytes()
    # Check the whole sample before binding the directory to it.
    for number, line in enumerate(text.decode().splitlines(), 1):
        if len(line.split("\t")) != 3:
            sys.exit(f"{sample}:{number}: expected system, set and attribute")
    inputs = {"binary": sha256_file(staged), "sample": sample.name,
              "sample_sha256": hashlib.sha256(text).hexdigest()}
    meta = results / "inputs.json"
    if meta.exists():
        if json.loads(meta.read_text()) != inputs:
            sys.exit(f"{results} holds rows from another binary or sample; pass a new --results name")
    else:
        publish(meta, (json.dumps(inputs, indent=2) + "\n").encode())
    return lock, staged, text.decode()


def settled(row):
    # A mismatch whose closure diff failed (a timeout, say) runs again.
    return row.get("rule") == RULE and not (row["verdict"] == "mismatch" and "diff" not in row)


def run_sweep(data, binary, args):
    results = data / PID / args.results
    results.mkdir(parents=True, exist_ok=True)
    lock, binary, sample = claim(results, binary, data / PID / args.sample)  # noqa: F841 (lock held until return)
    rows_file = results / "rows.jsonl"
    # As in load_rows, the last row for a key is the one that counts.
    latest = {(row["system"], row["attr"]): row for row in read_rows(rows_file, repair=True)}
    done = {key for key, row in latest.items() if settled(row)}
    todo = []
    for line in sample.splitlines():
        system, kind, attr = line.split("\t")
        if (system, attr) in done or (args.only_set and kind not in args.only_set):
            continue
        todo.append((system, kind, attr))
    if args.limit:
        todo = todo[: args.limit]
    nixes = {s: nix_setup(data, s) for s in sorted({t[0] for t in todo})}
    counts = collections.Counter()
    with run.interruptible(args.jobs) as pool, open(rows_file, "a") as sink:
        futures = [pool.submit(evaluate, data, binary, nixes, results, *t) for t in todo]
        for i, future in enumerate(concurrent.futures.as_completed(futures), 1):
            row = future.result()
            counts[row["verdict"]] += 1
            prior = latest.get((row["system"], row["attr"]), {})
            # A retried mismatch whose diff failed keeps its row if Nix now
            # fails: the binary is the same, so that error is transient.
            staged = results / ".staging" / slug(row["system"], row["attr"])
            if not (prior.get("rule") == RULE and prior.get("verdict") == "mismatch"
                    and row["verdict"] in ("nix-error", "both-error")):
                final = results / slug(row["system"], row["attr"])
                shutil.rmtree(final, ignore_errors=True)
                if staged.exists():
                    final.parent.mkdir(parents=True, exist_ok=True)
                    os.replace(staged, final)
                sink.write(json.dumps(row) + "\n")
                sink.flush()
            shutil.rmtree(staged, ignore_errors=True)
            n, x = row["native"], row["nix"]
            print(f"[{i}/{len(todo)}] {row['system']} {row['attr']:40} {row['verdict']:12}"
                  f" native={n.get('seconds')}s/{n.get('rss_mib')}MiB nix={x.get('seconds')}s/{x.get('rss_mib')}MiB",
                  file=sys.stderr, flush=True)
    print(dict(counts), file=sys.stderr)


# Normalize an error to a bucket key: drop store paths, quoted names and
# numbers so that the same failure in different packages groups together.
def bucket(error):
    if not error:
        return ""
    # Nix prints its trace first and the message after the last `error:`,
    # which may start on the next line. Each side's prefix is not part of it.
    start = error.rfind("error:")
    text = error[start + len("error:"):] if start >= 0 else error
    text = re.sub(r"^\s*(invalid build input: )?(flake package: |flake\.lock: )?", "", text)
    lines = [l.strip() for l in text.splitlines() if l.strip()]
    text = lines[0] if lines else ""
    text = re.sub(r"/nix/store/[a-z0-9]{32}-[^\s'\"`]*", "<path>", text)
    text = re.sub(r"(['\"`‘])(?:(?!\1).){0,200}\1", "<q>", text)
    text = re.sub(r"\b\d+(\.\d+)*\b", "N", text)
    text = re.sub(r"«[^»]*»", "<v>", text)
    return text[:160]


def cell(text):
    return text.replace("|", "\\|")


def read_rows(path, repair=False):
    """The complete records in a rows.jsonl. An interrupted append can leave
    a partial last line: it is skipped, and with `repair` cut off so that
    later appends start on a fresh line. Any other bad line is an error."""
    if not path.exists():
        return []
    data = path.read_bytes()
    complete, _, tail = data.rpartition(b"\n")
    if tail.strip():
        try:
            json.loads(tail)
            complete = data
            if repair:
                with open(path, "ab") as f:
                    f.write(b"\n")
        except json.JSONDecodeError:
            print(f"{path}: dropping an incomplete last record", file=sys.stderr)
            if repair:
                with open(path, "r+b") as f:
                    f.truncate(len(complete) + (1 if complete else 0))
    return [json.loads(line) for line in complete.decode().splitlines() if line.strip()]


def load_rows(results):
    return {(row["system"], row["attr"]): row for row in read_rows(results / "rows.jsonl")}


def report(data, args):
    results = data / PID / args.results
    rows = load_rows(results)
    baseline = load_rows(data / PID / args.baseline) if args.baseline else None
    unsettled = sum(not settled(r) for r in rows.values())
    if unsettled:
        print(f"{unsettled} rows predate the current rule or lack a mismatch diff; "
              f"`run` evaluates them again.\n")
    sets = sorted({(r["system"], r["set"]) for r in rows.values()}, key=lambda s: (s[0] != "x86_64-linux", s[1]))
    verdicts = ["match", "mismatch", "native-error", "nix-error", "both-error"]
    print("| system | set | attrs | " + " | ".join(verdicts) + " | native coverage |")
    print("|---|---|---:|" + "---:|" * len(verdicts) + "---:|")
    for system, kind in sets + [("all", "all")]:
        chosen = [r for r in rows.values() if (system, kind) == ("all", "all") or (r["system"], r["set"]) == (system, kind)]
        c = collections.Counter(r["verdict"] for r in chosen)
        nix_ok = c["match"] + c["mismatch"] + c["native-error"]
        coverage = f"{100 * c['match'] / nix_ok:.1f}%" if nix_ok else "–"
        print(f"| {system} | {kind} | {len(chosen)} | " + " | ".join(str(c[v]) for v in verdicts) + f" | {coverage} |")
    print("\nNative coverage is match / attributes official Nix evaluates.\n")

    native_errors = collections.Counter()
    examples = {}
    for r in rows.values():
        if r["verdict"] == "native-error":
            key = bucket(r["native"].get("error"))
            native_errors[key] += 1
            examples.setdefault(key, f"{r['system']}.{r['attr']}")
    print(f"### Native-only failures ({sum(native_errors.values())})\n")
    print("| count | error | example |\n|---:|---|---|")
    for key, count in native_errors.most_common(args.top):
        print(f"| {count} | {cell(key)} | {examples[key]} |")

    nix_errors = collections.Counter()
    for r in rows.values():
        if r["verdict"] == "nix-error":
            key = bucket(r["nix"].get("error"))
            nix_errors[key] += 1
            examples.setdefault(("nix", key), f"{r['system']}.{r['attr']}")
    print(f"\n### Native succeeds, Nix fails ({sum(nix_errors.values())})\n")
    print("| count | Nix error | example |\n|---:|---|---|")
    for key, count in nix_errors.most_common(args.top):
        print(f"| {count} | {cell(key)} | {examples[('nix', key)]} |")

    differing = collections.Counter()
    not_derivation = 0
    for r in rows.values():
        if r["verdict"] == "both-error":
            a, b = bucket(r["native"].get("error")), bucket(r["nix"].get("error"))
            # The `--apply` probe, not the Nix CLI, reports these for Nix.
            if a == "expected derivation package" and (
                    b == "attribute <q> missing" or b.startswith("expected a set but found")):
                not_derivation += 1
            elif a != b:
                differing[(a, b)] += 1
    both = sum(1 for r in rows.values() if r["verdict"] == "both-error")
    print(f"\n### Both fail ({both}); not a derivation ({not_derivation}); "
          f"different messages ({sum(differing.values())})\n")
    print("| count | native | Nix |\n|---:|---|---|")
    for (a, b), count in differing.most_common(args.top):
        print(f"| {count} | {cell(a)} | {cell(b)} |")

    print("\n### Mismatches\n")
    for r in rows.values():
        if r["verdict"] == "mismatch":
            d = r.get("diff", {})
            print(f"- {r['system']}.{r['attr']}: native {r['native'].get('drv_path')} nix {r['nix']['drv_path']}"
                  f" differing={d.get('differing_count')} only_native={d.get('only_native_count')}"
                  f" only_nix={d.get('only_nix_count')} first={(d.get('differing') or d.get('only_native') or [''])[0]}")

    timed = [r for r in rows.values() if r["verdict"] == "match"
             and r["native"].get("seconds") is not None and r["nix"].get("seconds")]
    if timed:
        ratio = sorted(r["native"]["seconds"] / max(r["nix"]["seconds"], 0.01) for r in timed)
        rss = sorted(r["native"]["rss_mib"] / max(r["nix"]["rss_mib"], 1) for r in timed)
        med = lambda xs: xs[len(xs) // 2]
        print(f"\n### Performance ({len(timed)} matches)\n")
        print(f"Median native/Nix time {med(ratio):.2f}x, p90 {ratio[int(len(ratio) * 0.9)]:.2f}x; "
              f"median RSS {med(rss):.2f}x, p90 {rss[int(len(rss) * 0.9)]:.2f}x.\n")
        print("| attr | native s | Nix s | native MiB | Nix MiB |\n|---|---:|---:|---:|---:|")
        outliers = [r for r in timed if r["native"]["seconds"] > 3 * r["nix"]["seconds"] + 2
                    or r["native"]["rss_mib"] > 3 * r["nix"]["rss_mib"] + 500]
        outliers.sort(key=lambda r: -r["native"]["seconds"] / max(r["nix"]["seconds"], 0.01))
        for r in outliers[: args.top]:
            print(f"| {r['system']}.{r['attr']} | {r['native']['seconds']} | {r['nix']['seconds']}"
                  f" | {r['native']['rss_mib']} | {r['nix']['rss_mib']} |")
        timeouts = [r for r in rows.values() if r["native"].get("stage") == "timeout"]
        if timeouts:
            print(f"\nNative timeouts ({len(timeouts)}): " + ", ".join(f"{r['system']}.{r['attr']}" for r in timeouts[:30]))

    if baseline:
        print("\n### Changed verdicts\n")
        changed = collections.Counter()
        for key, r in rows.items():
            before = baseline.get(key)
            if before and before["verdict"] != r["verdict"]:
                changed[(before["verdict"], r["verdict"])] += 1
        for (a, b), count in changed.most_common():
            print(f"- {a} -> {b}: {count}")


def top(data, analytics, out):
    """nixpkgs-top.txt: Homebrew's install-on-request ranking (a proxy for
    which command-line packages people use), keeping the formulae whose name
    is also a top-level nixpkgs attribute, in rank order, up to 1000."""
    nix, dirs = nix_setup(data, "x86_64-linux")
    names = set(nix_json(nix, dirs, data, ["eval", "--json", f"{run.FLAKE}#legacyPackages.x86_64-linux",
                                           "--apply", "builtins.attrNames"], "names"))
    ranked = json.loads(Path(analytics).read_text())["items"]
    ranked.sort(key=lambda item: int(item["number"]))
    picked = []
    for item in ranked:
        name = item["formula"].split("@")[0]
        if name in names and name not in picked:
            picked.append(name)
        if len(picked) == 1000:
            break
    out.write_text("\n".join(picked) + "\n")
    print(f"{len(picked)} names -> {out}", file=sys.stderr)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("data", type=Path)
    parser.add_argument("binary", type=Path)
    parser.add_argument("command", choices=["prepare", "sample", "run", "report", "top"])
    parser.add_argument("analytics", nargs="?", help="for top: Homebrew install-on-request JSON")
    parser.add_argument("--jobs", type=int, default=os.cpu_count())
    parser.add_argument("--results", default="results")
    parser.add_argument("--sample", default="sample.tsv", help="for run: the sample file in DATA/nixpkgs")
    parser.add_argument("--wide", action="store_true", help="for sample: write sample-wide.tsv")
    parser.add_argument("--baseline")
    parser.add_argument("--only-set", nargs="*")
    parser.add_argument("--limit", type=int)
    parser.add_argument("--top", type=int, default=40)
    args = parser.parse_args()
    for sig in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(sig, run.interrupt)
    data = args.data.resolve()
    binary = args.binary.resolve()
    if args.command == "prepare":
        prepare(data, binary)
    elif args.command == "sample":
        sample(data, HERE / "nixpkgs-top.txt", args.wide)
    elif args.command == "run":
        run_sweep(data, binary, args)
    elif args.command == "report":
        report(data, args)
    else:
        top(data, args.analytics, HERE / "nixpkgs-top.txt")


if __name__ == "__main__":
    main()
