"""Propose new catalog tools that passed native checks on both platforms.

Input is every successful first-attempt run of the main verification
workflow whose receipts may still be current, or one run given by ID. Each
run is checked on its own; the newest current pass wins for a tool and
platform. Receipts are unauthenticated observations: they only choose
which candidates enter a proposal. The proposal adds unsigned rows for
review. Buildkite installs every proposed row natively on both platforms
before the PR can merge, and the publisher signs only reviewed rows on main.
"""

from datetime import datetime
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
from tempfile import TemporaryDirectory, TemporaryFile
import time
import unicodedata
from zipfile import ZipFile

from catalog import refresh
from catalog.discovery import candidates, listed, native_plan, scheduled
from catalog.discovery.capture import decode, digest, read
from catalog.discovery.discover import SYSTEMS, require
from catalog.discovery.release import BASE, RELEASE, RELEASE_FILES
from catalog.rows import resolution
from tools import native_batches as native

WORKFLOW = ".github/workflows/nix-native.yml"
WORKER = re.compile(r"native-(x86_64-linux|aarch64-darwin)-([0-9]+)-1")
MAX_ARTIFACT = 64 << 20
DOCUMENTS = ("summary", "plan", "policy", "receipts")
# Receipts expire a day after the check, so older runs cannot contribute.
RECEIPT_SECONDS = 86400
# GitHub ends every workflow run within 35 days, so a run created earlier
# than this cannot have finished, or checked anything, inside the window.
RUN_LIFETIME_SECONDS = 35 * 86400
# The API returns at most 1,000 results for one query, in pages of 100.
MAX_RUN_PAGES = 10


def usable(run):
    return (
        run["path"] == WORKFLOW
        and run["repository"]["full_name"] == run["head_repository"]["full_name"] == scheduled.REPO
        and run["head_branch"] == "main" and run["event"] in {"workflow_run", "workflow_dispatch"}
        and run["run_attempt"] == 1 and run["conclusion"] == "success"
    )


def verified_run(run_id):
    if scheduled.is_own(run_id):
        return scheduled.own_run()
    run = scheduled.api(f"runs/{run_id}")
    require(run["id"] == run_id and usable(run), "expected a successful first-attempt main verification run")
    return run


def recent_runs(now):
    """Usable verification runs whose receipts may still be current, newest first.

    Every check ends before its run does, so a run that finished more than a
    receipt lifetime ago holds only expired receipts. A run that queued or ran
    for long may have been created earlier; passes() still checks each expiry.
    """
    def at(run, field):
        return datetime.fromisoformat(run[field].replace("Z", "+00:00")).timestamp()

    since = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(now - RECEIPT_SECONDS - RUN_LIFETIME_SECONDS))

    def listing():
        seen, total = {}, 0
        for page in range(1, MAX_RUN_PAGES + 1):
            runs = scheduled.api(f"workflows/nix-native.yml/runs?branch=main&status=success&created=%3E%3D{since}"
                                 f"&per_page=100&page={page}")
            # Past the result cap the API answers an empty page with a zero
            # count, so keep the largest count any page reported.
            total = max(total, runs["total_count"])
            if total > MAX_RUN_PAGES * 100:
                break
            for run in runs["workflow_runs"]:
                seen.setdefault(run["id"], run)
            if len(runs["workflow_runs"]) < 100:
                break
        if total > MAX_RUN_PAGES * 100:
            raise ValueError("too many verification runs to read; dispatch with a native_run ID")
        return seen, total

    # Offset pages can shift while they are read: a run that finishes moves
    # later ones down a page, and runs created in the same second may swap.
    # Duplicates are dropped; a listing that saw fewer runs than the API
    # counts is read again rather than trusted.
    for _ in range(3):
        seen, total = listing()
        if len(seen) >= total:
            return [run["id"] for run in seen.values()
                    if usable(run) and at(run, "updated_at") > now - RECEIPT_SECONDS]
    raise ValueError("the verification run listing kept changing while it was read")


def fetch(run_id, destination, *, required=True):
    """Download each worker's evidence after checking the API digest.

    A run that started no workers (a seed or an empty selection) leaves
    nothing behind unless it was asked for by ID. Returns whether it had any.
    """
    run = verified_run(run_id)
    items = scheduled.api(f"runs/{run_id}/artifacts?per_page=100")
    require(items["total_count"] == len(items["artifacts"]), "too many verification artifacts")
    workers = [item for item in items["artifacts"] if WORKER.fullmatch(item["name"])]
    if not workers and not required:
        return False
    require(workers, "verification run has no worker evidence")
    destination.mkdir(mode=0o700)
    for item in workers:
        require(item["expired"] is False and item["workflow_run"]["id"] == run_id
                and item["workflow_run"]["head_sha"] == run["head_sha"]
                and 0 < item["size_in_bytes"] <= MAX_ARTIFACT, f"unusable artifact {item['name']}")
        target = destination / item["name"]
        target.mkdir(mode=0o700)
        with TemporaryFile() as archive:
            subprocess.run(["gh", "api", f"repos/{scheduled.REPO}/actions/artifacts/{item['id']}/zip"],
                           stdout=archive, check=True)
            require(archive.tell() == item["size_in_bytes"], "wrong artifact length")
            archive.seek(0)
            checksum = hashlib.sha256()
            for block in iter(lambda: archive.read(1 << 20), b""):
                checksum.update(block)
            require("sha256:" + checksum.hexdigest() == item["digest"], "wrong artifact digest")
            archive.seek(0)
            with ZipFile(archive) as bundle:
                require(sorted(bundle.namelist()) == sorted(f"{name}.json" for name in DOCUMENTS),
                        "unexpected worker evidence")
                for name in DOCUMENTS:
                    (target / f"{name}.json").write_bytes(bundle.read(f"{name}.json"))
    scheduled.daily_scan.document(destination / "run.json", dict(run=run_id, commit=run["head_sha"]))
    return True


def runs(evidence):
    """Fetched run directories, newest first."""
    return sorted((p for p in evidence.iterdir() if p.is_dir() and p.name.isdecimal()),
                  key=lambda p: int(p.name), reverse=True)


def passes(evidence, now):
    """Return {(tool, system): job} for current passes, checking each binding."""
    found = {}
    origins = set()
    workers = sorted(p for p in evidence.iterdir() if p.is_dir() and WORKER.fullmatch(p.name))
    require(workers, "no worker evidence")
    for directory in workers:
        summary, plan, policy, receipts = (decode(read(directory / f"{n}.json", MAX_ARTIFACT)) for n in DOCUMENTS)
        origins.add((summary["origin"]["run"], summary["manifest"]))
        policy_sha = native.sha(json.dumps(policy, sort_keys=True).encode())
        require(plan["policy_sha256"] == policy_sha and summary["system"] == policy["system"], "worker policy mismatch")
        context = native.test_context(plan["policy_sha256"], plan["installer_sha256"])
        jobs = [job for batch in plan["batches"] for job in batch]
        require(len(jobs) == len(receipts), "receipts do not match the plan")
        for job, receipt in zip(jobs, receipts):
            record = {key: value for key, value in job.items() if key != "test_sha256"}
            require(receipt["test_sha256"] == job["test_sha256"] == native.test_key(context, record),
                    "receipt does not bind its job")
            pin = job["resolution"]
            require(pin["system"] == summary["system"], "job for another system")
            if receipt["passed"] is True and receipt["status"] == 0 and receipt["expires_at"] > now:
                require((pin["tool"], pin["system"]) not in found, "duplicate pass")
                found[(pin["tool"], pin["system"])] = dict(job, checked_until=receipt["expires_at"])
    # Within a run, never combine passes from different discovery checkpoints.
    require(len(origins) == 1, "workers verified different discovery checkpoints")
    return found, origins.pop()


def reasons(evidence):
    """Why each failed installation failed, by tool and system. Only for messages."""
    failed = {}
    for directory in evidence.iterdir():
        if directory.is_dir() and WORKER.fullmatch(directory.name):
            plan, receipts = (decode(read(directory / f"{n}.json", MAX_ARTIFACT)) for n in ("plan", "receipts"))
            for job, receipt in zip((job for batch in plan["batches"] for job in batch), receipts):
                if receipt["passed"] is not True:
                    pin = job["resolution"]
                    failed.setdefault(pin["tool"], []).append(
                        f"{pin['system']} {str(receipt.get('reason') or receipt['status'])[:80]!a}")
    return failed


def gather(evidence, now, without=()):
    """Current passes across runs, the most recently checked per tool and platform, with their origin run.

    Passes planned from an origin in `without` never count.

    Every receipt expires a fixed time after its check, so the latest expiry
    is the latest check, whatever order the runs were numbered or finished in.
    """
    found, origins = {}, {}
    for directory in runs(evidence):
        require(decode((directory / "run.json").read_bytes())["run"] == int(directory.name), "run directory mismatch")
        jobs, (origin, _) = passes(directory, now)
        if origin in without:
            continue
        for key, job in jobs.items():
            if key not in found or job["checked_until"] > found[key]["checked_until"]:
                found[key], origins[key] = job, origin
    for key, job in found.items():
        found[key] = {k: v for k, v in job.items() if k != "checked_until"}
    return found, origins


def select(found, approved):
    """New tools with passes on every catalog system for one exact version and source."""
    existing = {resolution(row)["tool"] for row in approved}
    tools = sorted({tool for tool, _ in found})
    added, skipped = [], {}
    for tool in tools:
        jobs = [found.get((tool, system)) for system in sorted(SYSTEMS)]
        if tool in existing:
            skipped[tool] = "already approved"
        elif None in jobs:
            skipped[tool] = "passed on one platform only"
        elif len({(j["resolution"]["version"], j["resolution"]["attr"], json.dumps(j["resolution"]["flake"], sort_keys=True))
                  for j in jobs}) != 1:
            skipped[tool] = "platforms differ in version, attribute or source"
        else:
            added.append(jobs)
    return added, skipped


class ReplayChanged(ValueError):
    """Current rules make other candidates from this checkpoint than its own run did."""


def exactly(wanted, added, skipped, failed):
    """Require that a list is proposed as a whole and brings nothing else."""
    chosen = {jobs[0]["resolution"]["tool"] for jobs in added}
    problems = {}
    for tool in set(wanted) - chosen:
        why = [skipped.get(tool, "did not pass the installation check")]
        problems[tool] = "; ".join(why + sorted(failed.get(tool, [])))
    problems.update({tool: "is not on the list" for tool in (chosen | skipped.keys()) - set(wanted)})
    listed.refuse(problems)


def replayed(jobs, package):
    """The same jobs as this job derived them itself from the metadata.

    The receipts and plans come from machines that installed packages. They
    may choose among these pins, never supply one, nor any text.
    """
    own = []
    for job in jobs:
        pin = job["resolution"]
        row = package.get("rows", {}).get(pin["system"])
        require(row is not None and row["resolution"] == pin, f"{pin['tool']} on {pin['system']} differs from the replay")
        own.append({key: row[key] for key in ("resolution", "program", "closure", "evidence")})
    return own


def sheet(jobs, package, facts):
    """What a reviewer should know about one tool beyond the table."""
    pin = jobs[0]["resolution"]
    notes = []
    if pin["output"] != "out":
        notes.append(f"installs the output {pin['output']}")
    if jobs[0]["program"] != pin["tool"]:
        notes.append(f"the program is called {jobs[0]['program']}")
    if not facts["maintainers"]:
        notes.append("no maintainer in nixpkgs")
    if not package.get("homepage"):
        notes.append("no homepage")
    size = {job["resolution"]["system"]: job["closure"]["nar_bytes"] for job in jobs}
    return dict(licences=facts["licences"], notes=notes, sizes=size,
                builds={job["resolution"]["system"]: job["evidence"]["build_url"] for job in jobs})


def inventory(discovery):
    """Replay the discovery checkpoint and return its package inventory by attribute."""
    checkpoint = decode((discovery / "checkpoint.json").read_bytes())
    result = checkpoint["result"]
    release = result["source"]["release"].removeprefix(BASE)
    require(RELEASE.fullmatch(release), "invalid discovery release")
    workspace = discovery / "workspace"
    approval = result["approval_sha256"]
    with TemporaryDirectory() as temp:
        tree = Path(temp) / "candidates"
        candidates.run(workspace / release / "capture", tree, workspace / "baselines" / f"{approval}.json", approval)
        raw = read(tree / "manifest.json", 16 << 20)
        if digest(raw) != result["candidate_manifest_sha256"]:
            raise ReplayChanged("discovery replay differs from checkpoint")
        packages = {package["attr"]: package for package in decode(read(tree / "inventory.json", 64 << 20))}
        if result.get("listed"):
            capture = workspace / release / "capture" / "inputs"
            listed.aged(capture, time.time())
            attrs = {job.rpartition(".")[0] for job in checkpoint["signed_jobs"]}
            require(attrs <= packages.keys(), "a listed tool is missing from the replay")
            facts = listed.licences(read(capture / "packages.json.br", RELEASE_FILES["packages.json.br"]), attrs)
            for attr in attrs:
                packages[attr]["facts"], rows = facts[attr], {}
                for system in SYSTEMS:
                    shard = decode(read(tree / "shards" / system / f"{digest(attr.encode())[:2]}.json", 64 << 20))
                    rows.update({system: row for row in shard if row["attr"] == attr and row["stage"] == "signed_closure"})
                packages[attr]["rows"] = rows
    return packages, result["source"]


def fetch_checkpoint(origin, checkout):
    """Fetch a discovery checkpoint, or return False if GitHub has expired it.

    Receipts can outlive the checkpoint they were planned from. Only a
    checkpoint the API lists as expired, or no longer lists, is skipped;
    any other problem still fails the whole proposal.
    """
    if scheduled.is_own(origin):
        native_plan.fetch(origin, checkout)
        return True
    items = scheduled.api(f"runs/{origin}/artifacts")["artifacts"]
    if not any(item["name"] == f"discovery-{origin}" and item["expired"] is False for item in items):
        return False
    native_plan.fetch(origin, checkout)
    return True


def propose(evidence, discovery, approved_path, output, now, fetch_discovery=fetch_checkpoint, wanted=None):
    """Write the proposal. Fetches the discovery checkpoint of every current pass.

    A tool whose discovery checkpoint has expired is skipped with that
    reason; the other tools are still proposed. Checkpoints that current rules
    replay differently lose all their passes, and the report names them.

    With `wanted`, a dispatched list, the proposal is exactly these tools or fails.
    """
    approved = json.loads(approved_path.read_bytes())
    inventories, changed = {}, set()

    def origins_of(jobs):
        # Each platform's pass may come from a different checkpoint; any of
        # them describes the same pin. Try the newest first.
        return sorted({origins[(job["resolution"]["tool"], job["resolution"]["system"])] for job in jobs},
                      reverse=True)

    def load(origin):
        if origin not in inventories:
            checkout = discovery / str(origin)
            if not checkout.exists() and fetch_discovery(origin, checkout) is False:
                inventories[origin] = None
                return None
            require(decode((checkout / "origin.json").read_bytes())["run"] == origin, "discovery run mismatch")
            try:
                inventories[origin] = inventory(checkout)
            except ReplayChanged:
                print(f"Leaving out discovery run {origin}: current rules replay it differently", file=sys.stderr)
                changed.add(origin)
                inventories[origin] = None
        return inventories[origin]

    # Check every checkpoint before choosing. The newest pass of a tool can
    # come from a changed one and hide an older pass that still counts.
    for directory in runs(evidence):
        jobs, (origin, _) = passes(directory, now)
        require(wanted is None or scheduled.is_own(origin), "the installation used metadata of another run")
        if jobs:
            load(origin)
    found, origins = gather(evidence, now, changed)
    added, skipped = select(found, approved)
    if wanted is not None:
        require(not changed, "nothing was proposed, because current rules replay this run's metadata differently; "
                             "dispatch the list again")
        exactly(wanted, added, skipped, {tool: why for run in runs(evidence) for tool, why in reasons(run).items()})

    kept, chosen = [], {}
    for jobs in added:
        tool = jobs[0]["resolution"]["tool"]
        origin = next((origin for origin in origins_of(jobs) if load(origin) is not None), None)
        if origin is None:
            skipped[tool] = "discovery checkpoint expired"
        else:
            chosen[tool] = origin
            kept.append(jobs)
    added = kept
    if wanted is not None:
        exactly(wanted, added, skipped, {})
        added = [replayed(jobs, inventories[chosen[jobs[0]["resolution"]["tool"]]][0].get(jobs[0]["resolution"]["attr"], {}))
                 for jobs in added]

    def describe(jobs):
        pin = jobs[0]["resolution"]
        origin = chosen[pin["tool"]]
        packages, source = inventories[origin]
        package = packages.get(pin["attr"], {})
        extra = {} if wanted is None else dict(sheet=sheet(jobs, package, package["facts"]))
        return dict(**extra, tool=pin["tool"], version=pin["version"], attr=pin["attr"], program=jobs[0]["program"],
                    homepage=package.get("homepage"), position=package.get("position"), discovery_run=origin,
                    release=source.get("release"), evaluation=source.get("evaluation"), revision=source.get("revision", ""),
                    store_paths={job["resolution"]["system"]: job["resolution"]["store_path"] for job in jobs})

    proposed = approved + [job["resolution"] for jobs in added for job in jobs]
    output.mkdir(mode=0o700)
    (output / "proposed.json").write_text(json.dumps(proposed, indent=2, sort_keys=True) + "\n")
    report = dict(
        verification_runs=[int(p.name) for p in runs(evidence)], approved_rows=len(approved),
        proposed_rows=len(proposed), changed_origins=sorted(changed), added=[describe(jobs) for jobs in added], skipped=skipped,
    )
    scheduled.daily_scan.document(output / "report.json", report)
    return report


def budget(proposed_path):
    """Fail unless the publisher's capture fits the whole proposed catalog.

    Install checks budget each page or batch on its own; the publisher caps
    the union across every reviewed row. Reads public cache metadata only.
    """
    rows = json.loads(proposed_path.read_bytes())
    with TemporaryDirectory() as temp:
        refresh.capture([resolution(row) for row in rows], Path(temp) / "capture")
        return len(list((Path(temp) / "capture").iterdir()))


def title(tools):
    return "feat(catalog): add " + (", ".join(tools) if len(tools) <= 5 else f"{len(tools)} listed tools")


def code(text):
    """Text from package metadata, as code. GitHub acts on nothing in there: no
    mention, no issue reference, no closing word, no link and no HTML."""
    plain = "".join(" " if unicodedata.category(c)[0] in "CZ" else c for c in str(text)).replace("`", "'").strip()
    # A bar ends a table cell even inside code, and an escaped one still does
    # after a backslash from the text.
    plain = plain.replace("|", "¦")
    plain = plain if len(plain) <= 200 else plain[:199] + "…"
    return f"`{plain}`" if plain else "—"


def link(text, url):
    # A link to an issue or pull request would leave a reference there.
    url = str(url or "")
    known = re.fullmatch(r"https://[A-Za-z0-9.-]+(?:/[A-Za-z0-9._~/+%#?=&-]*)?", url) and (
        not re.match(r"https://(?:www\.)?github\.com(?:/|$)", url, re.I)
        or re.fullmatch(r"https://github\.com/[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+/?", url)
        or re.fullmatch(r"https://github\.com/NixOS/nixpkgs/blob/[0-9a-f]{40}/[A-Za-z0-9._/+-]+(?:#L[0-9]+)?", url))
    return f"[{code(text)}]({url})" if known else code(text)


def body(report, before, after):
    repo = "https://github.com/" + scheduled.REPO
    verification = ", ".join(f"[{run}]({repo}/actions/runs/{run})" for run in report["verification_runs"])
    lines = [
        f"Adds **{len(report['added'])} tools** on Linux x64 and Apple Silicon. "
        f"The [current rows](https://nix.jdx.dev/rows/roots/{before}.json) ({report['approved_rows']}) stay unchanged in the "
        f"[proposed rows](https://nix.jdx.dev/rows/roots/{after}.json) ({report['proposed_rows']}).",
        "",
        f"Selected from verification runs {verification}. Each tool passed the hosted install check on both "
        "platforms. Those receipts are unauthenticated and only chose the candidates.",
        "",
        "| Tool | Version | Recipe | Homepage | Source |",
        "|---|---|---|---|---|",
    ]
    for item in report["added"]:
        revision = item.get("revision") or ""
        origin = item.get("discovery_run")
        position = item.get("position") or ""
        path, _, line = position.partition(":")
        recipe = (f"https://github.com/NixOS/nixpkgs/blob/{revision}/{path}" + (f"#L{line}" if line.isdecimal() else "")
                  if re.fullmatch(r"[0-9a-f]{40}", revision) and re.fullmatch(r"[A-Za-z0-9._/+-]+", path) else None)
        lines.append(f"| {link(item['tool'], None)} | {link(item['version'], None)} | "
                     f"{link(item['attr'], recipe)} | {link(item.get('homepage') or '', item.get('homepage'))} | "
                     f"Hydra evaluation {link(item.get('evaluation') or '', None)}, nixpkgs `{revision[:12]}`, "
                     f"[discovery]({repo}/actions/runs/{int(origin)}) |")
    if any("sheet" in item for item in report["added"]):
        lines += ["", "## Review sheet", ""]
        for item in report["added"]:
            facts = item["sheet"]
            builds = ", ".join(link(system, url) for system, url in facts["builds"].items())
            sizes = ", ".join(f"{code(system)} {size / (1 << 20):.0f} MiB" for system, size in sorted(facts["sizes"].items()))
            notes = ", ".join(map(code, facts["notes"])) or "nothing"
            lines.append(f"- **{link(item['tool'], None)}** {link(item['version'], None)}: "
                         f"licence {code(', '.join(facts['licences']) or 'unknown')}; builds {builds}; "
                         f"unpacked with all dependencies {sizes}; unusual: {notes}")
        lines += ["", "A maintainer listed exactly these tools. The version is the one in the pinned nixpkgs "
                  "release; the project may have a newer one."]
    if report["skipped"]:
        lines += ["", "<details><summary>Passed but not proposed</summary>", ""]
        lines += [f"- {code(tool)}: {why}" for tool, why in sorted(report["skipped"].items())]
        lines += ["", "</details>"]
    if os.environ.get("PROPOSAL_MERGES") == "true":
        lines += [
            "",
            "## This merges itself",
            "",
            "- A maintainer listed these tools. No job runs the packages.",
            "- Both platforms install the rows again on new machines. Another job works them out again from the "
            "nixpkgs release. If all of that and Buildkite pass, GitHub merges this. Otherwise it waits for a person.",
            "- To stop it, close this pull request or turn off its auto-merge.",
            "- The next scheduled publish installs the Apple Silicon rows once more and signs all of them.",
            "",
            "*Opened automatically by the Nix proposal workflow.*",
        ]
        return "\n".join(lines) + "\n"
    if report.get("changed_origins"):
        names = ", ".join(f"[{int(origin)}]({repo}/actions/runs/{int(origin)})" for origin in report["changed_origins"])
        lines += ["", f"Not counted, because current rules replay their metadata differently: discovery {names}. "
                  "The next runs collect and verify those tools again."]
    lines += [
        "",
        "## Before approving",
        "",
        "- Check each tool's upstream project and that the recipe builds the intended program. "
        "A matching name or homepage alone doesn't establish identity.",
        "- Buildkite must install every proposed Linux row. The Apple Silicon rows are installed again before "
        "publishing. No job runs the packages.",
        "- Merging approves these rows. The next scheduled publish signs them.",
        "",
        "*Opened automatically by the Nix proposal workflow.*",
    ]
    return "\n".join(lines) + "\n"


if __name__ == "__main__":
    os.umask(0o077)
    command, *args = sys.argv[1:]
    if command == "fetch" and len(args) == 2:
        # One run by ID, or every recent run with workers. With none, DEST stays absent.
        destination = Path(args[1])
        destination.mkdir(mode=0o700)
        if os.environ.get("TOOLS"):
            require(not args[0], "a list verifies its own tools; leave native_run empty")
            fetch(int(os.environ["GITHUB_RUN_ID"]), destination / os.environ["GITHUB_RUN_ID"])
        elif args[0]:
            fetch(int(args[0]), destination / args[0])
        else:
            for run_id in recent_runs(time.time()):
                fetch(run_id, destination / str(run_id), required=False)
        if not any(destination.iterdir()):
            destination.rmdir()
    elif command == "propose" and len(args) == 4:
        Path(args[1]).mkdir(mode=0o700, exist_ok=True)
        wanted = listed.names(os.environ["TOOLS"]) if os.environ.get("TOOLS") else None
        report = propose(Path(args[0]), Path(args[1]), Path(args[2]), Path(args[3]), int(time.time()), wanted=wanted)
        print(json.dumps(dict(added=[a["tool"] for a in report["added"]], skipped=report["skipped"]), sort_keys=True))
        if github := os.environ.get("GITHUB_OUTPUT"):
            with open(github, "a") as stream:
                print(f"added={len(report['added'])}", file=stream)
                if wanted is not None:
                    print(f"title={title(wanted)}", file=stream)
                    release = report["added"][0]["release"].removeprefix(BASE)
                    require(RELEASE.fullmatch(release), "invalid discovery release")
                    print(f"release={release}", file=stream)
    elif command == "budget" and len(args) == 1:
        print(f"the proposed catalog captures {budget(Path(args[0]))} objects within the publisher's budget")
    elif command == "body" and len(args) == 3:
        sys.stdout.write(body(decode(Path(args[0]).read_bytes()), args[1], args[2]))
    else:
        sys.exit("usage: propose_new fetch [RUN] DEST | "
                 "propose EVIDENCE DISCOVERY APPROVED OUTPUT | budget PROPOSED | body REPORT BEFORE AFTER")
