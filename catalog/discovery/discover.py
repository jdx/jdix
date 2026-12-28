"""Propose new releases for approved Hydra jobs. Never build, install or sign."""

import os
import base64
import http.client
import json
import re
import sys
from collections import Counter, defaultdict
from datetime import datetime
from hashlib import sha256
from pathlib import Path
from urllib.parse import quote

from cryptography.exceptions import InvalidSignature
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PublicKey

from catalog import SYSTEMS as CATALOG_SYSTEMS
from catalog.rows import resolution

HYDRA = "hydra.nixos.org"
GITHUB = "api.github.com"
# Attribute -> (official release repository, tag prefix, executable output).
PROJECTS = {
    "age": ("FiloSottile/age", "v", "out"),
    "alejandra": ("kamadorueda/alejandra", "", "out"),
    "astroterm": ("da-luce/astroterm", "v", "out"),
    "atlantis": ("runatlantis/atlantis", "v", "out"),
    "aws-rotate-key": ("stefansundin/aws-rotate-key", "v", "out"),
    "boltbrowser": ("br0xen/boltbrowser", "", "out"),
    "brig": ("sahib/brig", "v", "out"),
    "brush": ("reubeno/brush", "brush-shell-v", "out"),
    "bttf": ("BurntSushi/bttf", "", "out"),
    "c3-lsp": ("pherrymason/c3-lsp", "v", "out"),
    "certinfo": ("pete911/certinfo", "v", "out"),
    "cloudfox": ("BishopFox/cloudfox", "v", "out"),
    "crd2pulumi": ("pulumi/crd2pulumi", "v", "out"),
    "csview": ("wfxr/csview", "v", "out"),
    "dcm2niix": ("rordenlab/dcm2niix", "v", "out"),
    "devpod": ("loft-sh/devpod", "v", "out"),
    "diego": ("kent-tokyo/diego", "v", "out"),
    "diffoci": ("reproducible-containers/diffoci", "v", "out"),
    "diffyml": ("szhekpisov/diffyml", "v", "out"),
    "dts-lsp": ("igor-prusov/dts-lsp", "", "out"),
    "essh": ("matthart1983/essh", "v", "out"),
    "ferretdb": ("FerretDB/FerretDB", "v", "out"),
    "flawz": ("orhun/flawz", "v", "out"),
    "flux9s": ("dgunzy/flux9s", "v", "out"),
    "fw": ("brocode/fw", "v", "out"),
    "gatus-cli": ("TwiN/gatus-cli", "v", "out"),
    "gci": ("daixiang0/gci", "v", "out"),
    "gh-eco": ("jrnxf/gh-eco", "v", "out"),
    "ghalint": ("suzuki-shunsuke/ghalint", "v", "out"),
    "gitcs": ("hrtsegv/gitcs", "v", "out"),
    "gleam": ("gleam-lang/gleam", "v", "out"),
    "goblob": ("Macmod/goblob", "v", "out"),
    "godns": ("TimothyYe/godns", "v", "out"),
    "golangci-lint": ("golangci/golangci-lint", "v", "out"),
    "grimoire": ("DataDog/grimoire", "v", "out"),
    "gum": ("charmbracelet/gum", "v", "out"),
    "haven": ("barrydeen/haven", "v", "out"),
    "http-nu": ("cablehead/http-nu", "v", "out"),
    "hugo": ("gohugoio/hugo", "v", "out"),
    "hyprls": ("hyprland-community/hyprls", "v", "out"),
    "jq": ("jqlang/jq", "jq-", "bin"),
    "jsonwatch": ("dbohdan/jsonwatch", "v", "out"),
    "kestrel": ("finfet/kestrel", "v", "out"),
    "kratos": ("ory/kratos", "v", "out"),
    "kubectl": ("kubernetes/kubernetes", "v", "out"),
    "kubergrunt": ("gruntwork-io/kubergrunt", "v", "out"),
    "kubernetes-helm": ("helm/helm", "v", "out"),
    "matterircd": ("42wim/matterircd", "v", "out"),
    "meilisearch": ("meilisearch/meilisearch", "v", "out"),
    "miasma": ("austin-weeks/miasma", "v", "out"),
    "miller": ("johnkerl/miller", "v", "out"),
    "mollysocket": ("mollyim/mollysocket", "", "out"),
    "neocmakelsp": ("neocmakelsp/neocmakelsp", "v", "out"),
    "nixpkgs-track": ("uncenter/nixpkgs-track", "v", "out"),
    "nsc": ("nats-io/nsc", "v", "out"),
    "oauth2-proxy": ("oauth2-proxy/oauth2-proxy", "v", "out"),
    "onetun": ("aramperes/onetun", "v", "out"),
    "opentofu": ("opentofu/opentofu", "v", "out"),
    "papilo": ("scipopt/papilo", "v", "out"),
    "pg_flame": ("mgartner/pg_flame", "v", "out"),
    "pnpm": ("pnpm/pnpm", "v", "out"),
    "pnpm-shell-completion": ("g-plane/pnpm-shell-completion", "v", "out"),
    "protobuf-language-server": ("lasorda/protobuf-language-server", "v", "out"),
    "pspg": ("okbob/pspg", "", "out"),
    "pulumictl": ("pulumi/pulumictl", "v", "out"),
    "qrencode": ("fukuchi/libqrencode", "v", "bin"),
    "rancher": ("rancher/cli", "v", "out"),
    "regex-tui": ("vitor-mariano/regex-tui", "v", "out"),
    "ripgrep": ("BurntSushi/ripgrep", "", "out"),
    "s3scanner": ("sa7mon/s3scanner", "v", "out"),
    "serve-d": ("Pure-D/serve-d", "v", "out"),
    "shellcheck": ("koalaman/shellcheck", "v", "bin"),
    "shfmt": ("mvdan/sh", "v", "out"),
    "sloth": ("slok/sloth", "v", "out"),
    "sshping": ("spook/sshping", "v", "out"),
    "stackwhere": ("cilium/stackwhere", "v", "out"),
    "starboard": ("aquasecurity/starboard", "v", "out"),
    "surgescript": ("alemart/surgescript", "v", "out"),
    "syft": ("anchore/syft", "v", "out"),
    "taskim": ("RohanAdwankar/taskim", "v", "out"),
    "tbls": ("k1LoW/tbls", "v", "out"),
    "tdl": ("iyear/tdl", "v", "out"),
    "tea-dash": ("gbarany/tea-dash", "v", "out"),
    "teip": ("greymd/teip", "v", "out"),
    "terminalmap": ("psmux/TerminalMap", "v", "out"),
    "tflint": ("terraform-linters/tflint", "v", "out"),
    "the-way": ("out-of-cheese-error/the-way", "v", "out"),
    "theattyr": ("orhun/theattyr", "v", "out"),
    "tinyproxy": ("tinyproxy/tinyproxy", "", "out"),
    "tokstat": ("pbek/tokstat", "v", "out"),
    "tuxedo": ("webstonehq/tuxedo", "v", "out"),
    "uni-sync": ("EightB1ts/uni-sync", "", "out"),
    "url-parser": ("thegeeklab/url-parser", "v", "out"),
    "uv": ("astral-sh/uv", "", "out"),
    "vgrep": ("vrothberg/vgrep", "v", "out"),
    "vpxtool": ("francisdb/vpxtool", "v", "out"),
    "xcaddy": ("caddyserver/xcaddy", "v", "out"),
    "yatas": ("padok-team/YATAS", "v", "out"),
    "yq-go": ("mikefarah/yq", "v", "out"),
}
NIXPKGS = {"type": "github", "owner": "NixOS", "repo": "nixpkgs"}
SYSTEMS = set(CATALOG_SYSTEMS)
ROW_FIELDS = {"tool", "attr", "system", "version", "output", "store_path"}
BASE32 = "[0123456789abcdfghijklmnpqrsvwxyz]"
STORE = re.compile(r"/nix/store/(" + BASE32 + r"{32})-[a-zA-Z0-9+._?=-]{1,211}")
CACHE_KEY = Ed25519PublicKey.from_public_bytes(
    base64.b64decode("6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=")
)


def require(condition, message):
    if not condition:
        raise ValueError(message)


def unique(entries):
    result = {}
    for key, value in entries:
        require(key not in result, "duplicate metadata key")
        result[key] = value
    return result


def fetch(host, path, limit=512 * 1024, *, anonymous=False):
    """Only the exact Hydra latest redirect is data. Never follow a redirect."""
    conn = http.client.HTTPSConnection(host, timeout=20)
    try:
        headers = {"User-Agent": "mise-pkg-discovery", "Accept": "application/json"}
        if not anonymous and host == GITHUB and os.environ.get("GH_TOKEN"):
            headers["Authorization"] = "Bearer " + os.environ["GH_TOKEN"]
        conn.request("GET", path, headers=headers)
        response = conn.getresponse()
        if host == HYDRA and path.endswith("/latest"):
            location = response.getheader("Location", "")
            match = re.fullmatch(r"https://hydra\.nixos\.org/build/([1-9][0-9]{0,10})", location)
            require(response.status == 302 and match, "unexpected Hydra redirect")
            return int(match[1])
        require(response.status == 200, f"{host}{path} returned HTTP {response.status}")
        expected = response.length
        data = response.read(limit + 1)
        require(expected is None or len(data) == expected, f"incomplete response at {host}{path}")
        require(len(data) <= limit, f"oversized metadata at {host}{path}")
        if host == "cache.nixos.org":
            return data.decode("utf-8")
        return json.loads(data, object_pairs_hook=unique)
    finally:
        conn.close()


def validate_shape(row):
    require(
        isinstance(row, dict)
        and set(row) == ROW_FIELDS | {"flake"}
        and all(isinstance(row[field], str) for field in ROW_FIELDS)
        and isinstance(row["flake"], dict),
        "unexpected resolution fields",
    )


def validate(row):
    validate_shape(row)
    tool, version = row["tool"], row["version"]
    require(tool in PROJECTS and row["attr"] == tool, "unsupported package attribute")
    require(row["system"] in SYSTEMS, "unsupported system")
    output = PROJECTS[tool][2]
    require(row["output"] == output, "unexpected package output")
    rev = row["flake"]["rev"]
    require(
        re.fullmatch("[0-9a-f]{40}", rev) and row["flake"] == dict(NIXPKGS, rev=rev),
        "expected a pinned NixOS/nixpkgs revision",
    )
    require(re.fullmatch(r"[0-9][a-zA-Z0-9.+_-]{0,99}", version), "invalid release version")
    name = f"{tool}-{version}" + ("" if output == "out" else f"-{output}")
    path = row["store_path"]
    require(STORE.fullmatch(path) and path.split("-", 1)[1] == name, "output path mismatch")


def latest(row):
    job = f"{row['attr']}.{row['system']}"
    build_id = fetch(HYDRA, f"/job/nixpkgs/unstable/{job}/latest")
    build = fetch(HYDRA, f"/build/{build_id}")
    require(
        type(build["id"]) is int and build["id"] == build_id
        and build["project"] == "nixpkgs"
        and build["jobset"] == "unstable"
        and build["job"] == job
        and build["system"] == row["system"]
        and type(build["finished"]) is int and build["finished"] == 1
        and type(build["buildstatus"]) is int and build["buildstatus"] == 0,
        f"unexpected build for {job}",
    )
    return build


def snapshot(eid):
    # All new proposals must share a snapshot. Check membership both ways.
    evaluation = fetch(HYDRA, f"/eval/{eid}", 4_000_000)
    src = evaluation["jobsetevalinputs"]["nixpkgs"]
    require(
        type(evaluation["id"]) is int and evaluation["id"] == eid
        and src["type"] == "git"
        and isinstance(src["uri"], str)
        and src["uri"].lower() == "https://github.com/nixos/nixpkgs.git"
        and re.fullmatch("[0-9a-f]{40}", src["revision"]),
        "unexpected Hydra evaluation",
    )
    builds = evaluation["builds"]
    require(isinstance(builds, list) and all(type(i) is int and i > 0 for i in builds),
            "invalid evaluation build IDs")
    members = set(builds)
    print(f"Hydra evaluation {eid}, nixpkgs {src['revision']}", file=sys.stderr)
    return src["revision"], members


def release_time(release):
    require(
        release["draft"] is False and release["prerelease"] is False,
        "expected a stable upstream release",
    )
    return datetime.strptime(release["published_at"], "%Y-%m-%dT%H:%M:%SZ")


def release_tag_segment(tag):
    require(
        tag not in {"", ".", ".."} and all(ch not in "/\\" and ch.isprintable() for ch in tag)
        and not re.search(r"%[0-9A-Fa-f]{2}", tag),
        "unsupported release tag",
    )
    encoded = quote(tag, safe="")
    require(len(encoded) <= 512, "oversized release tag")
    return encoded


def release_tag_observation(repository, tag):
    return f"releases/{repository}/tags/{sha256(tag.encode()).hexdigest()}.json"


def newer_release(row, version):
    # Never impose a version ordering. Only propose the project's designated
    # latest stable release if it was published after the approved tag.
    repo, prefix, _ = PROJECTS[row["tool"]]
    base = f"/repos/{repo}/releases"
    new = fetch(GITHUB, f"{base}/latest")
    if new["tag_name"] != prefix + version:
        return False
    tag = prefix + row["version"]
    old = fetch(GITHUB, f"{base}/tags/{tag}")
    require(old["tag_name"] == tag, "upstream release tag mismatch")
    return release_time(new) > release_time(old)


def cache_record(text, path):
    fields, signatures = [], []
    for line in text.splitlines():
        key, value = line.split(": ", 1)
        if key == "Sig":
            signatures.append(value)
        else:
            fields.append((key, value))
    info = unique(fields)
    require(info["StorePath"] == path, "cache path mismatch")
    refs = sorted("/nix/store/" + x for x in info.get("References", "").split())
    require(
        len(set(refs)) == len(refs) and all(STORE.fullmatch(p) for p in refs),
        "invalid cache references",
    )
    for prefix in ("Nar", "File"):
        size = info[prefix + "Size"]
        require(
            re.fullmatch("[1-9][0-9]{0,9}", size)
            and int(size) <= 1 << 30
            and re.fullmatch("sha256:[01]" + BASE32 + "{51}", info[prefix + "Hash"]),
            "invalid cache size or digest",
        )
    suffix = {"zstd": ".nar.zst", "none": ".nar"}.get(info["Compression"])
    require(
        suffix and re.fullmatch("nar/[01]" + BASE32 + "{51}" + re.escape(suffix), info["URL"]),
        "unsupported cache transport",
    )
    message = ";".join(["1", path, info["NarHash"], info["NarSize"], ",".join(refs)])
    require(len(signatures) <= 16, "too many cache signatures")
    for signature in signatures:
        name, _, value = signature.partition(":")
        if name == "cache.nixos.org-1":
            try:
                CACHE_KEY.verify(base64.b64decode(value, validate=True), message.encode())
                return dict(
                    references=refs,
                    nar_hash=info["NarHash"],
                    nar_bytes=int(info["NarSize"]),
                    file_bytes=int(info["FileSize"]),
                )
            except (ValueError, InvalidSignature):
                continue
    raise ValueError(f"missing trusted signature for {path}")


def references(text, path):
    return cache_record(text, path)["references"]


def walk_cache(root, records):
    pending, seen = [root], set()
    while pending:
        path = pending.pop()
        if path in seen:
            continue
        seen.add(path)
        if path not in records:
            require(len(records) < 256, "cache metadata budget exceeded")
            # A failed fetch counts against the budget too. Every proposal
            # sharing that dependency must also fail verification.
            records[path] = None
            key = STORE.fullmatch(path)[1]
            records[path] = references(fetch("cache.nixos.org", f"/{key}.narinfo", 65536), path)
        require(records[path] is not None, "unverified cache dependency")
        pending.extend(records[path])
        yield


def verified_roots(paths):
    # Share requests and interleave walks so a large closure can't exhaust
    # the whole run before smaller proposals have had a chance to finish.
    records, verified = {}, set()
    walks = {path: walk_cache(path, records) for path in paths}
    failure = None
    while walks:
        for path, walk in list(walks.items()):
            try:
                next(walk)
                continue
            except StopIteration:
                verified.add(path)
            except METADATA_ERRORS as error:
                failure = error
                print(f"Holding {path}: cache check failed ({type(error).__name__})", file=sys.stderr)
            del walks[path]
    if failure and not verified:
        raise failure
    return verified


def approved_groups(rows):
    require(isinstance(rows, list) and rows, "expected a nonempty approved array")
    groups, keys = defaultdict(list), set()
    for index, item in enumerate(rows):
        row = resolution(item)
        validate_shape(row)
        group = row["tool"], row["system"]
        key = (*group, row["attr"], row["version"], row["output"])
        require(key not in keys, "duplicate approved resolution")
        keys.add(key)
        groups[group].append((index, row))
    for pins in groups.values():
        preferred = [item for item in pins if "preferred" in rows[item[0]]]
        require(len(preferred) == 1 or len(pins) == 1, "expected one preferred approved row per tool and system")
        yield (preferred or pins)[0], {row["version"] for _, row in pins}


def managed_batch(rows):
    for (index, row), versions in approved_groups(rows):
        tool = row["tool"]
        if tool not in PROJECTS or row["system"] not in SYSTEMS:
            continue
        # Only official nixpkgs jobs are eligible. A manual or third-party
        # pin with the same short name must never be silently redirected.
        flake = row["flake"]
        if (row["attr"] == tool and row["output"] == PROJECTS[tool][2]
                and flake == dict(NIXPKGS, rev=flake.get("rev"))):
            validate(row)
            yield index, row, versions


METADATA_ERRORS = (OSError, http.client.HTTPException, ValueError, KeyError, TypeError, RecursionError)


def eligible_updates(batch):
    updates = []
    coverage = Counter()
    available = 0
    for index, row, versions in batch:
        try:
            build = latest(row)
            evaluations = build["jobsetevals"]
            require(isinstance(evaluations, list) and evaluations
                    and all(type(eid) is int and eid > 0 for eid in evaluations), "invalid evaluations")
            prefix = row["attr"] + "-"
            name = build["nixname"]
            require(isinstance(name, str) and name.startswith(prefix), "unexpected derivation name")
            version = name[len(prefix):]
            path = build["buildoutputs"][row["output"]]["path"]
            candidate = dict(row, version=version, store_path=path)
            validate(candidate)
        except METADATA_ERRORS as error:
            print(f"Keeping {row['tool']} {row['system']}: Hydra check failed ({type(error).__name__})",
                  file=sys.stderr)
            continue
        available += 1
        if version in versions:
            continue
        try:
            if not newer_release(row, version):
                continue
        except METADATA_ERRORS as error:
            print(f"Keeping {row['tool']} {row['system']}: release check failed ({type(error).__name__})",
                  file=sys.stderr)
            continue
        updates.append((index, row, build, candidate))
        coverage.update(set(evaluations))
    require(available, "no usable Hydra jobs")
    if not updates:
        return
    # Prefer the most eligible updates, then the newest evaluation on ties.
    eid = max(coverage, key=lambda key: (coverage[key], key))
    revision, members = snapshot(eid)
    confirmed = False
    for index, row, build, candidate in updates:
        if eid not in build["jobsetevals"] or build["id"] not in members:
            print(f"Keeping {row['tool']} {row['system']}: outside evaluation {eid}", file=sys.stderr)
            continue
        confirmed = True
        yield index, row, build, dict(candidate, flake=dict(NIXPKGS, rev=revision))
    require(confirmed, "build missing from Hydra evaluation")


def verify_ancestry(comparison, old):
    require(
        comparison["status"] == "ahead" and comparison["base_commit"]["sha"] == old
        and comparison["merge_base_commit"]["sha"] == old,
        "nixpkgs release does not descend from approved revision",
    )


def discover(rows):
    batch = list(managed_batch(rows))
    print(
        f"Discovering {len(batch)} mapped rows out of {len(rows)} approvals",
        file=sys.stderr,
    )
    if not batch:
        return rows.copy()
    candidates, checked = [], {}
    for index, row, build, candidate in eligible_updates(batch):
        revision = candidate["flake"]["rev"]
        old = row["flake"]["rev"]
        pair = old, revision
        if pair not in checked:
            try:
                # Page two omits the potentially large file diff.
                comparison = fetch(
                    GITHUB, f"/repos/NixOS/nixpkgs/compare/{old}...{revision}?page=2&per_page=1"
                )
                verify_ancestry(comparison, old)
                checked[pair] = True
            except METADATA_ERRORS as error:
                checked[pair] = False
                print(f"Ancestry check failed for {old}...{revision} ({type(error).__name__})", file=sys.stderr)
        if not checked[pair]:
            print(f"Keeping {row['tool']} {row['system']}: unproven ancestry", file=sys.stderr)
            continue
        candidates.append((index, row, build, candidate))
    require(not checked or any(checked.values()), "no update has verified nixpkgs ancestry")
    # Rehearsal and signing still verify every historical pin.
    verified = verified_roots(candidate["store_path"] for _, _, _, candidate in candidates)
    proposed = rows.copy()
    for index, row, build, candidate in candidates:
        if candidate["store_path"] not in verified:
            continue
        print(
            f"{row['tool']} {row['system']} {row['version']} -> {candidate['version']}, build {build['id']}",
            file=sys.stderr,
        )
        proposed[index] = row
        proposed.append(dict(preferred=candidate))
    return proposed


def propose(approved: Path, output: Path):
    if output.exists():
        require(not output.samefile(approved), "output must differ from approved input")
    rows = json.loads(approved.read_bytes(), object_pairs_hook=unique)
    result = discover(rows)
    output.write_text(json.dumps(result, indent=2) + "\n", encoding="utf-8")
