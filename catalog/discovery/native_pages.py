"""Apply the same eligibility and page budgets in discovery and independent replay."""

from catalog.discovery.discover import SYSTEMS
from catalog.discovery.native_worker import costs, within_budget
from tools import native_batches


AUTO_PAGES = 2


def select(records):
    # Stable pages make deferred jobs addressable without a second cursor.
    groups, group, held = [], [], []
    for row in sorted(records, key=lambda r: r["resolution"]["attr"]):
        if not within_budget(costs([row])):
            held.append(row["resolution"]["attr"])
            continue
        if not within_budget(costs([*group, row])):
            groups.append(group)
            group = []
        group.append(row)
    if group:
        groups.append(group)
    return groups, dict(pages=len(groups), oversized=held)


def eligible_pages(tree, manifest, selected):
    files = native_batches.checked(tree / "manifest.json", manifest)["files"]
    comparison = native_batches.checked(tree / "comparison.json", files["comparison.json"])
    new = set(comparison.get("new_platform", []) + comparison.get("new_tool", []))
    for system in sorted(SYSTEMS):
        eligible = []
        for row in native_batches.candidates(tree, manifest, system):
            attr = row["resolution"]["attr"]
            if f"rows/{attr}-{system}.json" in new and (selected is None or f"{attr}.{system}" in selected):
                eligible.append(row)
        groups, limits = select(eligible)
        yield system, len(eligible), groups, limits


def coverage(plans):
    # Names only. A later discovery must replay the capture and apply its
    # own verified approval before offering any overflow to the planner.
    offered, deferred = set(), set()
    for system, _, groups, limits in plans:
        print(system, "native coverage", limits)
        for i, group in enumerate(groups):
            bucket = offered if i < AUTO_PAGES else deferred
            bucket.update(f"{r['resolution']['attr']}.{system}" for r in group)
    # Paired review requires the same discovery origin on both hosts.
    # Keep both sides for the next run if either fell beyond page one.
    # Stable attribute order always offers at least the first fitting tool.
    waiting = {job.rsplit(".", 1)[0] for job in deferred}
    deferred.update(job for job in offered if job.rsplit(".", 1)[0] in waiting)
    return offered - deferred, deferred
