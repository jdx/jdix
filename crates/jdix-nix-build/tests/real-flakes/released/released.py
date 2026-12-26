#!/usr/bin/env python3
"""Measure the released jdix command and make the page. run.sh calls all but
`report`; `build` and `eval` run inside its containers.

    released.py tasks WORK nix|jdix large|small [ID...]
    released.py plan WORK
    released.py build | eval
    released.py report WORK [--page SCOREBOARD.md]

Nothing here prints Nix's messages: results name only its verdicts."""

import argparse
import json
import os
import shlex
import subprocess
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
WORK, OUT = Path("/work"), Path("/out")
JDIX, HOME, PROJECT = WORK / "jdix", WORK / "home", WORK / "p"
SMOKE_TIMEOUT, SHELL_SMOKE_TIMEOUT, EVAL_TIMEOUT = 60, 600, 900
# These download or build the most, so they start first and few run at once.
LARGE = "42 29 76 22 33 36 20 34 32 37 102 106 23".split()
# One container would need too much disk space or time for all their selections.
SPLIT = {"22", "23", "29", "36", "42", "76", "106"}


def read(path):
    with open(path) as file:
        return json.load(file)


def write(path, value):
    new = path.with_name(path.name + ".new")
    new.write_text(json.dumps(value, indent=1))
    new.replace(path)


def read_cohort(path):
    rows = (line.split("\t") for line in path.read_text().splitlines())
    return {row[0]: row for row in rows if len(row) > 2 and row[0].isdigit()}


def results(work, name):
    """The rows of every finished task's NAME.json, by selection. A task counts
    only for its own project, and one of jdix only if it isn't older than the
    result of Nix that it was planned from, as in run.sh."""
    part = {"build": "build", "eval": "eval"}.get(name, "nix")
    rows = {}
    for marker in sorted((work / "done").glob(f"{part}-*")):
        pid = marker.name.split("-")[1]
        nix = work / "done" / f"nix-{pid}"
        if part != "nix" and nix.exists() and marker.stat().st_mtime_ns < nix.stat().st_mtime_ns:
            continue
        path = work / marker.read_text().strip() / "out" / f"{name}.json"
        if path.is_file():
            rows.update({key: row for key, row in read(path).items() if key.split("/")[0] == pid})
    return rows


# --- On the host -------------------------------------------------------------


def list_tasks(work, part, size, only):
    """Task names in the order to start them."""
    ids = [i for i in read_selections() if (i in LARGE) == (size == "large") and (not only or i in only)]
    ids.sort(key=lambda i: (LARGE.index(i) if i in LARGE else 0, int(i)))
    if part == "nix":
        return [f"nix-{i}" for i in ids]
    tasks = read(work / "in" / "tasks.json")
    names = []
    for i in ids:
        names += [name for name in tasks if name.split("-")[1] == i]
        names.append(f"eval-{i}")
    return names


def harness():
    # `python3 -I` leaves the script's directory off the path. Only the host has
    # the harness beside this file.
    if str(HERE.parent) not in sys.path:
        sys.path.insert(0, str(HERE.parent))
    import scoreboard

    return scoreboard


def read_selections():
    return harness().read_selections(HERE.parent / "selections.tsv")


def plan(compared, selections, cohort):
    """What `build` and `eval` need to know, from Nix's evaluations."""
    tasks, expected = {}, {}
    for pid, chosen in selections.items():
        for selection in chosen:
            row = compared.get(selection.key)
            if row is None:
                continue
            project = {"slug": cohort[pid][1], "commit": cohort[pid][2]}
            nix = row.get("nix") or {}
            leaf = "program" if selection.kind == "app" else "drvPath"
            value = nix.get("program" if selection.kind == "app" else "drv_path")
            if row.get("nix_attribute"):
                expected[selection.key] = dict(project, attribute=row["nix_attribute"], leaf=leaf, value=value)
            if selection.realize:
                name = f"build-{pid}-{selection.tag}" if pid in SPLIT else f"build-{pid}"
                tasks.setdefault(name, []).append(
                    dict(project, key=selection.key, tag=selection.tag, kind=selection.kind,
                         fragment=selection.fragment, smoke=selection.smoke, program=row.get("mainProgram")))
    return tasks, expected


def write_plan(work):
    tasks, expected = plan(results(work, "compare"), read_selections(), read_cohort(HERE.parent / "cohort.tsv"))
    write(work / "in" / "tasks.json", tasks)
    write(work / "in" / "expected.json", expected)


# --- In a container ----------------------------------------------------------


def checkout(slug, commit):
    git = ["git", "-c", "core.hooksPath=/dev/null", "-c", "advice.detachedHead=false"]
    subprocess.run([*git, "init", "-q", str(PROJECT)], check=True)
    fetch = [*git, "-C", str(PROJECT), "fetch", "-q", "--depth=1", f"https://github.com/{slug}", commit]
    for _ in range(3):
        if subprocess.run(fetch).returncode == 0:
            break
        time.sleep(20)
    else:
        sys.exit("could not fetch the project")
    subprocess.run([*git, "-C", str(PROJECT), "checkout", "-q", "FETCH_HEAD"], check=True)


def execute(name, command, limit, cwd=PROJECT, home=HOME):
    """Run a command with its output in files: exit code and seconds."""
    logs = OUT / "logs"
    logs.mkdir(exist_ok=True)
    start = time.monotonic()
    with open(logs / f"{name}.out", "wb") as out, open(logs / f"{name}.err", "wb") as err:
        code = subprocess.run(
            ["timeout", "-k", "10", str(limit), *map(str, command)], cwd=cwd, stdin=subprocess.DEVNULL,
            stdout=out, stderr=err, env=dict(os.environ, HOME=str(home), CI="1")).returncode
    return code, round(time.monotonic() - start, 1)


def error_line(name):
    """jdix's own error, not a builder's log."""
    text = (OUT / "logs" / f"{name}.err").read_text(errors="replace").replace("\r", "\n")
    return next((line[:400] for line in reversed(text.splitlines()) if line.startswith("error: ")), "")


def main_program(paths, declared):
    """As scoreboard.py's: the declared program, else a lone one."""
    for path in paths:
        directory = Path(path) / "bin"
        if declared is not None:
            if isinstance(declared, str) and os.access(directory / declared, os.X_OK):
                return directory / declared
        elif directory.is_dir():
            programs = [p for p in directory.iterdir() if p.is_file() and os.access(p, os.X_OK)]
            if len(programs) == 1:
                return programs[0]
    return None


def confined(program, arguments):
    """As scoreboard.py's smoke command: no network, an empty home, and only
    jdix's store."""
    store = str(HOME / ".jdix")
    return ["/usr/bin/bwrap", "--unshare-all", "--die-with-parent", "--new-session", "--clearenv",
            "--ro-bind", store, store, "--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp",
            "--setenv", "HOME", "/tmp", "--setenv", "PATH", str(program.parent), "--", str(program), *arguments]


def build_selection(job, limit):
    reference = f".#{job['fragment']}" if job["fragment"] else "."
    tag, plain = job["tag"], job["smoke"] in ("", "-")
    arguments = [] if plain else shlex.split(job["smoke"]) if job["kind"] != "shell" else []
    result = {"kind": job["kind"], "smoke": job["smoke"], "version": os.environ["VERSION"]}
    if job["kind"] == "app":
        code, seconds = execute(f"{tag}.run", [JDIX, "run", reference, "--", *arguments], limit)
        error = error_line(f"{tag}.run")
        # A failure of the program itself has no error line of jdix.
        built = code == 0 or (not error and code != 124)
        result["build"] = {"rc": 0 if built else code, "seconds": seconds, "error": error}
        if built:
            result["run"] = {"status": "ok" if code == 0 else "error", "rc": code}
        return result
    command = ["build", reference] if job["kind"] == "package" else ["dev", "--no-hook", reference, "--", "true"]
    code, seconds = execute(f"{tag}.build", [JDIX, *command], limit)
    result["build"] = {"rc": code, "seconds": seconds, "error": error_line(f"{tag}.build")}
    if code != 0:
        return result
    if job["kind"] == "shell":
        script = "echo dev-shell-ok" if plain else job["smoke"]
        code, _ = execute(f"{tag}.smoke", [JDIX, "dev", reference, "--", "bash", "-c", script], SHELL_SMOKE_TIMEOUT)
        result["run"] = {"status": "ok" if code == 0 else "error", "rc": code, "error": error_line(f"{tag}.smoke")}
    elif plain:
        result["run"] = {"status": "build only"}
    else:
        paths = (OUT / "logs" / f"{tag}.build.out").read_text().split()
        program = main_program(paths, job["program"])
        if program is not None:
            code, _ = execute(f"{tag}.smoke", confined(program, arguments), SMOKE_TIMEOUT, WORK)
            result["run"] = {"status": "ok" if code == 0 else "error", "rc": code}
        else:
            # As scoreboard.py: a declared program that doesn't exist is a failure.
            result["run"] = {"status": "no program" if job["program"] is None else "error"}
    return result


def build():
    """Build and run a task's selections with jdix."""
    jobs = read(WORK / "tasks.json")[os.environ["TASK"]]
    JDIX.chmod(0o755)
    HOME.mkdir()
    checkout(jobs[0]["slug"], jobs[0]["commit"])
    rows = {}
    for job in jobs:
        rows[job["key"]] = build_selection(job, int(os.environ["LIMIT"]))
        write(OUT / "build.json", rows)
    (OUT / "finished").write_text("ok\n")


def evaluate():
    """Compare the derivation that jdix finds for each selection of a project
    with Nix's. Evaluation builds only what it asks for itself."""
    expected = {k: v for k, v in read(WORK / "expected.json").items() if k.split("/")[0] == os.environ["ID"]}
    JDIX.chmod(0o755)
    HOME.mkdir()
    rows = {}
    if expected:
        first = next(iter(expected.values()))
        checkout(first["slug"], first["commit"])
    for number, (key, row) in enumerate(expected.items()):
        name = f"eval.{number}"
        code, seconds = execute(name, [JDIX, "eval", "--raw", f".#{row['attribute']}.{row['leaf']}"], EVAL_TIMEOUT)
        value = (OUT / "logs" / f"{name}.out").read_text(errors="replace").strip()
        rows[key] = {"rc": code, "seconds": seconds, "error": error_line(name),
                     "same": value == row["value"] if row["value"] else None}
        write(OUT / "eval.json", rows)
    (OUT / "finished").write_text("ok\n")


# --- The page ----------------------------------------------------------------

# What jdix's error or the smoke result means, for a table cell. First match.
REASONS = [
    ("nobody can tell whose", "asks for trust (dangling link)"),
    ("network access", "needs `/dev/net/tun` in the test container"),
    ("ocaml", "relocation: OCaml"),
    ("binary format", "relocation: binary test file in a source"),
    ("static archive", "relocation: static library"),
    ("libpgcommon", "relocation: static library"),
    ("emscripten", "relocation: static library"),
    ("go.mod requires", "a fixed output needs a newer Go than its builder has"),
    ("zigtools", "download refused by the test proxy"),
    ("smoke: ", "smoke command"),
    ("builder failed", "a build fails"),
    ("evaluation", "doesn't evaluate"),
    ("invalid build input", "doesn't evaluate"),
    ("No such file", "the app's program doesn't exist"),
]


def combine(compared, nix, built, evaluated):
    """One row of verdicts per selection."""
    rows = {}
    for key, compare in compared.items():
        evaluation = evaluated.get(key) or {}
        row = rows[key] = {
            "nix evaluates": (compare.get("nix") or {}).get("status") == "ok",
            "jdix evaluates": evaluation.get("rc") == 0,
            "same derivation": evaluation.get("rc") == 0 and evaluation.get("same") is True,
        }
        theirs, ours = nix.get(key), built.get(key)
        if theirs is None and ours is None:
            continue
        row["realized"] = True
        cold, warm, smoke = ((theirs or {}).get(part) or {} for part in ("cold", "warm", "smoke"))
        row["nix works"] = (cold.get("status") == "ok" and warm.get("status") == "ok"
                            and smoke.get("status") in ("ok", "skipped", "no-program", None))
        row["nix tried"] = theirs is not None
        row["harness failed"] = cold.get("status") != "ok" and cold.get("stage") in ("prime", "cache", "seed", "setup")
        build, run = ((ours or {}).get(part) or {} for part in ("build", "run"))
        row["jdix works"] = build.get("rc") == 0 and run.get("status") in ("ok", "build only", "no program")
        if row["jdix works"]:
            row["stop"] = ""
        elif ours is None:
            row["stop"] = "no result"
        elif build.get("rc") == 124:
            row["stop"] = "time limit"
        else:
            row["stop"] = build.get("error") or run.get("error") or f"smoke: {run.get('status')}"
    return rows


def current(nix, compared):
    """Nix's rows that belong to the comparison as it is now, not to an earlier
    derivation, smoke command or list of selections."""
    identity = harness().comparison_id
    return {s.key: nix[s.key] for chosen in read_selections().values() for s in chosen
            if s.realize and s.key in nix and s.key in compared
            and nix[s.key].get("comparison") == identity(s, compared[s.key], "nix")}


def reason(stop):
    return next((text for needle, text in REASONS if needle in stop), stop.replace("|", "\\|")[:60])


def totals_table(rows, version):
    count = lambda field, among: sum(row[field] for row in among)  # noqa: E731
    every = list(rows.values())
    realized = [row for row in every if row.get("realized")]
    known = [row for row in every if row["nix evaluates"]]
    works = [row for row in realized if row["nix works"]]
    both = count("jdix works", works)
    same = count("same derivation", known)
    other = count("jdix evaluates", known) - same
    share = f" ({100 * both / len(works):.0f}%)" if works else ""
    failed = count("harness failed", realized)
    harness = f", {failed} of them failed in the harness" if failed else ""
    return "\n".join([
        f"| Measure | jdix {version} | Nix 2.36.0 |",
        "|---|---|---|",
        f"| Selections that evaluate, of {len(every)} | {count('jdix evaluates', every)} | {len(known)} |",
        f"| Same derivation as Nix, of the {len(known)} that Nix evaluates | {same} | – |",
        f"| Other derivation than Nix | {other} | – |",
        f"| Built selections that work, of {len(realized)} | {count('jdix works', realized)} "
        f"| {len(works)} ({count('nix tried', realized)} tried{harness}) |",
        f"| **Of the {len(works)} that work with Nix, also work with jdix** | **{both}{share}** | – |",
        f"| Work with only one of the two | {count('jdix works', realized) - both} | {len(works) - both} |",
    ])


def projects_table(rows, cohort):
    lines = ["| # | Project | Evaluates, jdix / Nix | Works, jdix / Nix | What stops jdix |", "|---|---|---|---|---|"]
    for pid, project in sorted(cohort.items(), key=lambda item: int(item[0])):
        own = {key.split("/", 1)[1]: row for key, row in sorted(rows.items()) if key.split("/")[0] == pid}
        if not own:
            continue
        realized = {tag: row for tag, row in own.items() if row.get("realized")}
        stops = "; ".join(
            f"{tag.removesuffix('.-')}: {reason(row['stop'])}{'' if row['nix works'] else ' (Nix fails too)'}"
            for tag, row in realized.items() if not row["jdix works"])
        cells = [
            f"{sum(row[f'jdix {verb}'] for row in group)} / {sum(row[f'nix {verb}'] for row in group)} of {len(group)}"
            for verb, group in (("evaluates", own.values()), ("works", realized.values()))]
        lines.append(f"| {pid} | {project[1]} | {cells[0]} | {cells[1]} | {stops} |")
    return "\n".join(lines)


def replace_block(page, name, table):
    """Put a table between the comments that mark its place in the page."""
    begin, end = f"<!-- begin {name}: released.py report -->", f"<!-- end {name} -->"
    before, found, rest = page.partition(begin)
    _, closed, after = rest.partition(end)
    if not found or not closed:
        raise SystemExit(f"the page has no {name} block")
    return f"{before}{begin}\n{table}\n{end}{after}"


def report(work, page):
    compared = results(work, "compare")
    rows = combine(compared, current(results(work, "nix"), compared), results(work, "build"), results(work, "eval"))
    write(work / "verdicts.json", rows)
    version = (work / "version").read_text().strip()
    totals = totals_table(rows, version)
    projects = projects_table(rows, read_cohort(HERE.parent / "cohort.tsv"))
    if page is None:
        print(f"{totals}\n\n{projects}")
        return
    text = replace_block(page.read_text(), "totals", totals)
    page.write_text(replace_block(text, "projects", projects))


def main():
    parser = argparse.ArgumentParser(description="Measure the released jdix command.")
    commands = parser.add_subparsers(dest="command", required=True)
    tasks = commands.add_parser("tasks", help="list task names in order")
    tasks.add_argument("work", type=Path)
    tasks.add_argument("part", choices=["nix", "jdix"])
    tasks.add_argument("size", choices=["large", "small"])
    tasks.add_argument("only", nargs="*")
    commands.add_parser("plan", help="write the jdix tasks from Nix's evaluations").add_argument("work", type=Path)
    commands.add_parser("build", help="in a container: build and run a task's selections")
    commands.add_parser("eval", help="in a container: compare derivations with Nix's")
    page = commands.add_parser("report", help="print the tables, or put them into the page")
    page.add_argument("work", type=Path)
    page.add_argument("--page", type=Path)
    args = parser.parse_args()
    if args.command == "tasks":
        for name in list_tasks(args.work, args.part, args.size, args.only):
            print(name)
    elif args.command == "plan":
        write_plan(args.work)
    elif args.command == "build":
        build()
    elif args.command == "eval":
        evaluate()
    else:
        report(args.work, args.page)


if __name__ == "__main__":
    main()
