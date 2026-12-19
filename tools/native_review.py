"""Review paired worker observations. Never approve, stage or run a package."""

import argparse
import base64
from collections import Counter, defaultdict
import hashlib
import http.client
from io import BytesIO
import json
from pathlib import Path
import re
import time
from zipfile import ZipFile

from catalog.discovery import discover, native_worker
from catalog.discovery.capture import decode, read
from catalog.discovery.discover import require
from tools import native_batches as native


def artifact(path, expected):
    data = read(path, 8 << 20)
    require(native.sha(data) == native.digest(expected), "artifact digest mismatch")
    with ZipFile(BytesIO(data)) as archive:
        names = ["policy.json", "summary.json", "plan.json", "receipts.json"]
        require(sorted(archive.namelist()) == sorted(names), "unexpected worker archive")
        require(sum(i.file_size for i in archive.infolist()) <= 16 << 20, "oversized evidence")
        return [decode(archive.read(name)) for name in names]


def observed(work, documents, now):
    policy, summary, plan, receipts = documents
    system = work["system"]
    require(system in discover.SYSTEMS and work["approved"] is False, "unexpected worker")
    require(policy["system"] == system and policy["budget"] == work["budget"] == native_worker.BUDGET
            and policy["workers"] == native_worker.WORKERS and policy["timeout"] == native_worker.POLICY_TIMEOUT
            and policy["fetcher"] == native.sha(native_worker.FETCHER.read_bytes())
            and policy["runner"] == native.sha(Path(native_worker.__file__).read_bytes())
            and (system != "aarch64-darwin" or policy["sandbox"] == native.sha(native_worker.PROFILE.read_bytes())),
            "worker policy mismatch")
    digest = native.sha(json.dumps(policy, sort_keys=True).encode())
    expected = native.plan(work["records"], digest, plan["installer_sha256"], set(), 10)
    require(plan == expected, "worker plan mismatch")
    # The plan sorts by attribute. Workers can return receipts in any order.
    context = native.test_context(digest, plan["installer_sha256"])
    jobs = {native.test_key(context, row): row for row in work["records"]}
    require(len(jobs) == len(work["records"]), "duplicate test key")
    passed = native.passes(receipts, now)
    require(jobs.keys() == {r["test_sha256"] for r in receipts}, "incomplete worker evidence")
    blocked = sum(r["status"] in ("worker_deadline", "archive_unavailable") for r in receipts)
    # Each failure carries the label the worker derives from it; the summary counts them.
    for r in receipts:
        require(r["passed"] or r.get("reason") == native_worker.reason(r), "inconsistent failure reason")
    counts = dict(checked=len(receipts) - blocked, blocked=blocked, native_passes=sum(r["passed"] for r in receipts),
                  reasons=native_worker.reason_counts(receipts))
    require(summary == dict({k: v for k, v in work.items() if k not in ("records", "metadata")}, **counts),
            "worker summary mismatch")
    for r in receipts:
        require(not r["passed"] or type(r["status"]) is int and r["status"] == 0, "inconsistent pass")
        require(r["expires_at"] <= now + 86500, "invalid expiry")
        key = r["test_sha256"]
        job = jobs[key]
        yield job, dict(pin=job["resolution"], program=job["program"], test_sha256=key,
                        policy_sha256=digest, installer_sha256=plan["installer_sha256"], status=r["status"],
                        passed=key in passed, expires_at=r["expires_at"])


class Evidence:
    """Read explicit public GitHub observations. Optionally fill a new private cache."""

    def __init__(self, directory, budget):
        self.directory = directory
        self.budget = budget
        self.requests = {}
        self.cached = {}

    def get(self, path, limit=512 << 10):
        if path in self.cached:
            return self.cached[path]
        key = native.sha(path.encode())
        target = self.directory / key
        if not target.exists() and self.budget:
            self.budget -= 1
            try:
                # Recipe authors control repository names. Never use a
                # maintainer's access to read or cache private metadata.
                doc = discover.fetch(discover.GITHUB, "/repos/" + path, limit, anonymous=True)
            except (ValueError, OSError, http.client.HTTPException) as error:
                if not str(error).endswith("HTTP 404"):
                    self.budget = 0
                raise ValueError("unavailable observation") from error
            with target.open("x") as file:
                json.dump(doc, file, separators=(",", ":"), ensure_ascii=False, allow_nan=False)
        if not target.exists():
            raise ValueError("missing observation")
        raw = read(target, limit)
        self.requests[path] = native.sha(raw)
        self.cached[path] = decode(raw)
        return self.cached[path]


def oid(kind, data):
    return hashlib.sha1(f"{kind} {len(data)}\0".encode() + data).hexdigest()


def recipe(api, tree, attr):
    require(re.fullmatch("[a-z0-9][a-z0-9_-]{1,127}", attr), "nonstandard attribute")
    for name in ("pkgs", "by-name", attr[:2], attr, "package.nix"):
        require(re.fullmatch("[0-9a-f]{40}", tree), "invalid tree id")
        doc = api.get("NixOS/nixpkgs/git/trees/" + tree, 4 << 20)
        entries = doc["tree"]
        data = b"".join(x["mode"].lstrip("0").encode() + b" " + x["path"].encode()
                        + b"\0" + bytes.fromhex(x["sha"]) for x in entries)
        require(doc["truncated"] is False and oid("tree", data) == tree, "recipe tree mismatch")
        matches = [x for x in entries if x["path"] == name]
        require(len(matches) == 1 and matches[0]["mode"] == ("100644" if name == "package.nix" else "040000"),
                "nonstandard recipe path")
        tree = matches[0]["sha"]
    require(re.fullmatch("[0-9a-f]{40}", tree), "invalid recipe id")
    doc = api.get("NixOS/nixpkgs/git/blobs/" + tree)
    raw = base64.b64decode(doc["content"].replace("\n", ""), validate=True)
    require(doc["encoding"] == "base64" and oid("blob", raw) == tree, "recipe digest mismatch")
    return raw


def source(text, attr, version):
    # Intentionally recognize a narrow prefix, before shell strings or comments.
    prefix, sep, rest = text.partition("src = fetchFromGitHub {")
    require(sep and text.count(sep) == 1 and text.count("src =") == 1
            and prefix.count('"') == 4 and "fetchFromGitHub," in prefix
            and not any(mark in prefix for mark in ("#", "/*", "''", "${", "\\"))
            and re.search(r'\(finalAttrs: \{\s+pname = "[^"]+";\s+version = "[^"]+";\s+'
                          r'(?:(?:strictDeps|__structuredAttrs|__darwinAllowLocalNetworking) = true;\s+)*$', prefix)
            and re.findall(r'^  pname = "([^"]+)";$', prefix, re.M) == [attr]
            and re.findall(r'^  version = "([^"]+)";$', prefix, re.M) == [version],
            "nonliteral recipe")
    block, end, _ = rest.partition("\n  };")
    require(end and re.fullmatch(r"[0-9]+(?:\.[0-9]+)*", version), "review release format")
    fields = {}
    for line in block.strip().splitlines():
        match = re.fullmatch(r'(owner|repo|tag|rev|hash|sha256) = (?:"([^"]+)"|(finalAttrs\.version));', line.strip())
        require(match and (match[2] or match[1] in ("tag", "rev")), "unsupported source field")
        key = "hash" if match[1] == "sha256" else match[1]
        require(key not in fields, "duplicate source field")
        fields[key] = match[2] or version
    require(set(fields) in ({"owner", "repo", "tag", "hash"}, {"owner", "repo", "rev", "hash"}),
            "ambiguous source")
    repo = fields["owner"] + "/" + fields["repo"]
    require(re.fullmatch(r"[a-zA-Z0-9-]+/[a-zA-Z0-9_-][a-zA-Z0-9_.-]*", repo), "invalid repository")
    tag = fields.get("tag", fields.get("rev")).replace("${finalAttrs.version}", version)
    require(re.fullmatch(r"(?:[a-zA-Z0-9_-]+-)?v?" + re.escape(version), tag), "non-release revision")
    fixed = fields["hash"]
    if re.fullmatch("sha256-[A-Za-z0-9+/]{43}=", fixed):
        binary = base64.b64decode(fixed[7:], validate=True)
        require(any(binary) and base64.b64encode(binary).decode() == fixed[7:], "invalid source hash")
    else:
        require(fixed != "0" * 52 and re.fullmatch("[01]" + discover.BASE32 + "{51}", fixed),
                "missing fixed source hash")
    return repo, tag, fields["hash"]


def corroborate(api, repo, tag, links):
    project = api.get(repo)
    require(project.get("private") is False and project.get("visibility") == "public",
            "expected a public repository")
    require(project["full_name"] == repo and project["archived"] is project["disabled"] is project["fork"] is False,
            "archived, renamed or forked repository")
    github = {"/".join(link.split("/")[3:5]) for link in links if link.startswith("https://github.com/")}
    homepage = (project.get("homepage") or "").rstrip("/")
    require(github == {repo} or (not github and homepage.startswith("https://")
                                and homepage == links[0].rstrip("/")), "no unique matching release metadata")
    ref = api.get(repo + "/git/ref/tags/" + tag)
    base = f"https://api.github.com/repos/{repo}/git/"
    require(ref["ref"] == "refs/tags/" + tag and ref["url"] == base + "refs/tags/" + tag, "wrong tag")
    obj = ref["object"]
    if obj["type"] == "tag":
        require(re.fullmatch("[a-f0-9]{40}", obj["sha"]), "invalid tag id")
        annotated = api.get(repo + "/git/tags/" + obj["sha"])
        require(annotated["sha"] == obj["sha"] and annotated["tag"] == tag, "wrong annotated tag")
        obj = annotated["object"]
    require(obj["type"] == "commit" and re.fullmatch("[a-f0-9]{40}", obj["sha"]), "expected tag commit")
    require(obj["url"] == base + "commits/" + obj["sha"], "wrong commit origin")
    release = api.get(repo + "/releases/tags/" + tag)
    require(release["tag_name"] == tag and release["html_url"] == f"https://github.com/{repo}/releases/tag/{tag}",
            "release mismatch")
    discover.release_time(release)
    return dict(commit=obj["sha"], release=release["html_url"], release_id=release["id"])


def inspect_pair(api, tree, hint, records):
    attr, version = hint["attr"], hint["version"]
    require(records.keys() == discover.SYSTEMS, "missing platform")
    require(all(r["passed"] for r in records.values()), "failed or expired receipt")
    require(all(r["pin"]["tool"] == r["program"] == attr and r["pin"]["version"] == version
                and r["pin"]["output"] == hint["output"] for r in records.values()), "ambiguous pair")
    expected = f"pkgs/by-name/{attr[:2]}/{attr}/package.nix"
    require((hint.get("position") or "").split(":")[0] == expected, "different recipe path")
    raw = recipe(api, tree, attr)
    repo, tag, fixed = source(raw.decode(), attr, version)
    links = [hint.get(k) or "" for k in ("homepage", "changelog")]
    return dict(recipe=expected, recipe_sha256=native.sha(raw), source_hash=fixed,
                repository=repo, tag=tag, **corroborate(api, repo, tag, links))


def report(tree, manifest, workers, api, now):
    doc = native.checked(tree / "manifest.json", manifest)
    files = doc["files"]
    hints = {h["attr"]: h for h in native.checked(tree / "inventory.json", files["inventory.json"])}
    comparison = native.checked(tree / "comparison.json", files["comparison.json"])
    new = set(comparison.get("new_tool", []))
    candidates = {(r["resolution"]["attr"], system): r for system in discover.SYSTEMS
                  for r in native.candidates(tree, manifest, system)}
    seen, pages, pairs = set(), [], defaultdict(dict)
    seen_jobs = set()
    origin = None
    for work, documents, digest, input_digest in workers:
        system = work["system"]
        if origin is None:
            origin = work["origin"]
        require(work["manifest"] == manifest and work["origin"] == origin, "mixed discovery evidence")
        require((system, work["page"]) not in seen, "duplicate worker")
        seen.add((system, work["page"]))
        pages.append(dict(system=system, page=work["page"], artifact_sha256=digest,
                          input_sha256=input_digest, image=documents[0]["image"],
                          jobs=len(work["records"]), passes=documents[1]["native_passes"], blocked=documents[1]["blocked"]))
        for row, observation in observed(work, documents, now):
            attr = row["resolution"]["attr"]
            require(candidates.get((attr, system)) == row and (attr, system) not in seen_jobs, "unexpected record")
            seen_jobs.add((attr, system))
            if f"rows/{attr}-{system}.json" in new:
                shard = f"shards/{system}/{native.sha(attr.encode())[:2]}.json"
                data = native.checked(tree / shard, files[shard], limit=4 << 20)
                record, = [obj for obj in data if obj["attr"] == attr]
                pairs[attr][system] = dict(observation, build=record["build_id"])
    results = []
    for attr, records in sorted(pairs.items()):
        item = dict(attr=attr, platforms=records, version=hints[attr]["version"])
        try:
            item["evidence"] = inspect_pair(api, doc["source"]["tree"], hints[attr], records)
            item["result"] = "corroborated"
        except (KeyError, TypeError, AttributeError, UnicodeError):
            item["result"] = "malformed observation"
        except ValueError as error:
            item["result"] = str(error)
        results.append(item)
    counts = Counter(item["result"] for item in results)
    passed_pairs = sum(set(pair) == discover.SYSTEMS and all(r["passed"] for r in pair.values())
                       for pair in pairs.values())
    return dict(approved=False, passed_pairs=passed_pairs, origin=origin, manifest=manifest,
                source=doc["source"], workers=pages,
                observations=api.requests, counts=counts, review=results)


def main():
    args = argparse.ArgumentParser(description=__doc__)
    args.add_argument("tree", type=Path)
    args.add_argument("manifest", type=native.digest)
    args.add_argument("evidence", type=Path)
    args.add_argument("--worker", action="append", nargs=4, required=True,
                      metavar=("INPUT", "INPUT_SHA256", "ZIP", "ZIP_SHA256"))
    args.add_argument("--requests", type=int, default=0, help="public metadata request budget (default offline)")
    opts = args.parse_args()
    require(0 <= opts.requests <= 256 and len(opts.worker) <= 4, "excessive review batch")
    workers = [(native.checked(Path(path), native.digest(key), limit=16 << 20),
                artifact(Path(zipfile), expected), expected, key) for path, key, zipfile, expected in opts.worker]
    data = report(opts.tree, opts.manifest, workers, Evidence(opts.evidence, opts.requests), int(time.time()))
    print(json.dumps(data, sort_keys=True, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
