"""Read package hints and store paths from one official nixpkgs channel release."""

from collections import defaultdict
import hashlib
import json
import lzma
import os
import re
import subprocess

from catalog.discovery.capture import Capture, decode, digest
from catalog.discovery.discover import HYDRA, STORE, SYSTEMS, require, unique

BASE = "https://releases.nixos.org/nixpkgs/"
RELEASE = re.compile(r"nixpkgs-[0-9.]+pre[0-9]+\.[a-f0-9]{12}")
TOKEN = re.compile(r"[A-Za-z0-9][A-Za-z0-9_+.-]{0,127}")
RELEASE_FILES = {"git-revision": 40, "packages.json.br": 32 << 20, "store-paths.xz": 32 << 20}
# Reviewed attributes whose package name differs from the derivation name
# only as listed here. Every other attribute must match exactly.
PNAMES = {"shellcheck": "ShellCheck"}
# Attributes that never become candidates, because people know another
# project by the same name. The installation check can't see that.
HELD = {"helm": "a synthesizer, while Helm for Kubernetes is kubernetes-helm"}
HINT_METADATA = {
    "available", "badPlatforms", "broken", "changelog", "homepage", "insecure", "mainProgram",
    "outputsToInstall", "platforms", "position", "unfree", "unsupported",
}


def commit_tree(commit, revision):
    verification = commit["verification"]
    require(
        commit["sha"] == revision
        and verification["verified"] is True
        and verification["reason"] == "valid",
        "unverified nixpkgs commit",
    )
    header, message = verification["payload"].split("\n\n", 1)
    tree = commit["tree"]["sha"]
    require(header.startswith(f"tree {tree}\n"), "wrong commit tree")
    signature = verification["signature"]
    for text in (signature, signature.rstrip("\n")):
        body = (header + "\ngpgsig " + text.replace("\n", "\n ") + "\n\n" + message).encode()
        if hashlib.sha1(f"commit {len(body)}\0".encode() + body).hexdigest() == revision:
            return tree
    raise ValueError("wrong nixpkgs commit identity")


def release_page(html, name):
    require(f"<title>nixpkgs-unstable release {name}</title>" in html, "wrong release title")
    evaluations = re.findall(r"https://hydra\.nixos\.org/eval/([1-9][0-9]{0,10})'", html)
    require(len(evaluations) == 1, "expected one channel evaluation")
    expected = {}
    for file in RELEASE_FILES:
        link = re.escape(f"href='/nixpkgs/{name}/{file}'>{file}</a>")
        hashes = re.findall(link + r"[^\n]*?<tt>([0-9a-f]{64})</tt>", html)
        require(len(hashes) == 1, f"missing release digest for {file}")
        expected[file] = hashes[0]
    return int(evaluations[0]), expected


def release_revision(raw, name):
    revision = raw.decode("ascii")
    require(
        re.fullmatch("[0-9a-f]{40}", revision) and name.endswith("." + revision[:12]),
        "wrong release revision",
    )
    return revision


def evaluation_members(raw, eid, revision):
    evaluation = decode(raw)
    source = evaluation["jobsetevalinputs"]["nixpkgs"]
    require(
        type(evaluation["id"]) is int and evaluation["id"] == eid
        and source["type"] == "git"
        and source["uri"].lower() == "https://github.com/nixos/nixpkgs.git"
        and source["revision"] == revision,
        "evaluation does not match the release",
    )
    require(all(type(i) is int and i > 0 for i in evaluation["builds"]), "invalid evaluation build IDs")
    return set(evaluation["builds"])


def release_inputs(root):
    capture = Capture(root, required=True)
    url = capture.records["release.html"]["url"]
    name = url.removeprefix(BASE)
    require(RELEASE.fullmatch(name), "unexpected release URL")
    html = capture.get("release.html", BASE + name, 128 << 10).decode()
    eid, expected = release_page(html, name)
    blobs = {}
    for file, limit in RELEASE_FILES.items():
        blobs[file] = capture.get(file, f"{url}/{file}", limit)
        require(digest(blobs[file]) == expected[file], f"bad release digest for {file}")
    revision = release_revision(blobs["git-revision"], name)
    members = evaluation_members(
        capture.get(f"eval-{eid}", f"https://{HYDRA}/eval/{eid}", 4 << 20), eid, revision,
    )
    commit = decode(capture.get(
        "commit.json", "https://api.github.com/repos/NixOS/nixpkgs/git/commits/" + revision,
        128 << 10,
    ))
    return (
        dict(release=url, evaluation=eid, revision=revision, tree=commit_tree(commit, revision)),
        members,
        blobs,
        capture.ledger,
    )


def compact_package_metadata(pairs):
    value = unique(pairs)
    # The outer package map can itself have attributes named outputName and meta.
    # Even a malformed outputName sibling must leave a package named meta intact.
    metadata = value.get("meta")
    if isinstance(value.get("outputName"), str) and isinstance(metadata, dict) and "meta" not in metadata:
        # Keep only the fields used by package_hint before the decoder retains the package map.
        meta = {key: item for key, item in metadata.items() if key in HINT_METADATA}
        for field in ("platforms", "badPlatforms"):
            systems = meta.get(field)
            if isinstance(systems, list):
                meta[field] = [system for system in systems if isinstance(system, str) and system in SYSTEMS]
        value["meta"] = meta
    return value


def packages(blob):
    # Brotli is absent from the Python standard library. Run a fixed decoder.
    raw = subprocess.check_output(
        ["node", "-e", "process.stdout.write(require('node:zlib').brotliDecompressSync("
         "require('node:fs').readFileSync(0),{maxOutputLength:536870912}))"],
        input=blob, env={"PATH": os.environ.get("PATH", os.defpath)}, timeout=90,
    )
    document = json.loads(raw, object_pairs_hook=compact_package_metadata)
    require(document["version"] == "2", "unsupported package metadata")
    require(isinstance(document["packages"], dict), "invalid release package map")
    return document["packages"]


def store_paths(blob):
    decoder = lzma.LZMADecompressor(memlimit=128 << 20)
    try:
        raw = decoder.decompress(blob, max_length=128 << 20)
    except lzma.LZMAError as error:
        raise ValueError("invalid release store list") from error
    require(decoder.eof and not decoder.unused_data, "invalid release store list")
    paths = defaultdict(set)
    for path in raw.decode("ascii").splitlines():
        require(STORE.fullmatch(path), "invalid release store path")
        paths[path.split("-", 1)[1]].add(path)
    return paths


def package_hint(attr, package, paths):
    require(TOKEN.fullmatch(attr) and "." not in attr, "not_simple_top_level")
    require(attr not in HELD, "held_name")
    meta = package["meta"]
    require(package["system"] == "x86_64-linux", "unexpected_system")
    for key in ("broken", "insecure", "unfree", "unsupported"):
        require(meta.get(key) is False, key + "_or_unknown")
    require(meta.get("available") is True, "unavailable")
    program = meta.get("mainProgram")
    require(isinstance(program, str) and TOKEN.fullmatch(program), "no_simple_main_program")
    version = package.get("version")
    require(isinstance(version, str) and TOKEN.fullmatch(version), "no_simple_version")
    output = package.get("outputName")
    require(
        output in ("out", "bin")
        and output in package["outputs"]
        and output in meta.get("outputsToInstall", []),
        "review_output",
    )
    require(output == "bin" or "bin" not in package["outputs"], "review_bin")
    name = package["name"]
    pname = package.get("pname", "")
    if attr in PNAMES and pname == PNAMES[attr]:
        pname = attr
    require(name == pname + "-" + version, "name_mismatch")
    matches = paths.get(name if output == "out" else name + "-bin")
    require(matches, "no_release_path")
    systems = [s for s in sorted(SYSTEMS) if s in meta.get("platforms", []) and s not in meta.get("badPlatforms", [])]
    require(systems, "no_target_platform")
    homepage = meta.get("homepage")
    changelog = meta.get("changelog")
    position = meta.get("position")
    return dict(
        attr=attr, version=version, output=output, name=name, program=program,
        systems=systems, paths=sorted(matches),
        homepage=homepage if isinstance(homepage, str) and len(homepage) <= 2048 else None,
        changelog=changelog if isinstance(changelog, str) and len(changelog) <= 2048 else None,
        position=position if isinstance(position, str) and len(position) <= 512 else None,
    )
