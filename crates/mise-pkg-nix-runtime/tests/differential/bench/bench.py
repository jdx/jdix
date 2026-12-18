#!/usr/bin/env python3
"""Local-only benchmark of the native evaluator against official Nix 2.36.

Builds the native probe in release mode outside the workspace graph, runs
each case with the native evaluator and (once, cached) with official Nix in
Bubblewrap, and prints peak RSS, wall time and derivation counts. A case
only passes when every `.drv` path and derivation JSON equals Nix's. See
README.md for the inputs.
"""
import argparse
import hashlib
import json
import os
import shutil
import statistics
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[4]
SYSTEM = "x86_64-linux"

NIXPKGS_42F17A57 = {
    "file": "nixpkgs-42f17a57.nar",
    "sri": "sha256-RaKngusl5I8pNi8RfrVvsHq3NZe7eFWzDlb01+hEVqY=",
}
FIXTURE_LOCK = {
    "version": 7,
    "root": "root",
    "nodes": {
        "root": {"inputs": {"nixpkgs": "nixpkgs"}},
        "nixpkgs": {
            "flake": False,
            "original": {"owner": "NixOS", "repo": "nixpkgs", "type": "github"},
            "locked": {
                "owner": "NixOS",
                "repo": "nixpkgs",
                "type": "github",
                "rev": "42f17a57f4f6e33b3de3dca0a2a5ea5233169d02",
                "narHash": NIXPKGS_42F17A57["sri"],
            },
        },
    },
}
PKGS = 'import nixpkgs { system = "x86_64-linux"; config = {}; overlays = []; }'
NIXOS_MINIMAL = (
    '(import (nixpkgs + "/nixos/lib/eval-config.nix") { system = "x86_64-linux"; '
    'modules = [ (nixpkgs + "/nixos/modules/installer/cd-dvd/installation-cd-minimal.nix") ]; })'
    ".config.system.build.isoImage"
)

# Each case is a flake, its installable and the NAR of every locked input.
CASES = {
    "hello": {"expr": f"({PKGS}).hello", "inputs": {"nixpkgs": NIXPKGS_42F17A57}},
    "helix-devshell": {
        "project": "helix-ffcec2ed",
        "installable": "devshell",
        "attribute": "devShells.x86_64-linux.default",
        "inputs": {
            "nixpkgs": {
                "file": "nixpkgs-6201e203.nar",
                "sri": "sha256-ZojAnPuCdy657PbTq5V0Y+AHKhZAIwSIT2cb8UgAz/U=",
            },
            "rust-overlay": {
                "file": "rust-overlay-20fd44bc.nar",
                "sri": "sha256-f2eC+WIfhjevCPQILuV08i/kmKZzYZpUvkom/33VxCA=",
            },
        },
    },
    "nixos-minimal-iso": {"expr": NIXOS_MINIMAL, "inputs": {"nixpkgs": NIXPKGS_42F17A57}},
    "wine": {
        "expr": f"({PKGS}).wineWowPackages.stable",
        "inputs": {"nixpkgs": NIXPKGS_42F17A57},
    },
    "texlive-full": {
        "expr": f"({PKGS}).texlive.combined.scheme-full",
        "inputs": {"nixpkgs": NIXPKGS_42F17A57},
        "optional": True,
    },
}

NIX_STORE_PATH = "/nix/store/wmva6d5hsanyh2lbl08fcc5a3xhn1szq-nix-2.36.0"


def log(*args):
    print(*args, file=sys.stderr, flush=True)


def build_probe(target: Path) -> Path:
    pkg = target / "pkg"
    pkg.mkdir(parents=True, exist_ok=True)
    crates = REPO / "crates"
    (pkg / "Cargo.toml").write_text(
        f"""[workspace]

[package]
name = "nix-bench"
version = "0.0.0"
edition = "2024"
publish = false

[[bin]]
name = "nix-bench"
path = "{HERE / 'probe.rs'}"

[dependencies]
mise-pkg-nix-build = {{ path = "{crates / 'mise-pkg-nix-build'}" }}
serde_json = "1"

[profile.release]
debug = "line-tables-only"
"""
    )
    shutil.copy(REPO / "Cargo.lock", pkg / "Cargo.lock")
    env = dict(os.environ, CARGO_TARGET_DIR=str(target / "cargo"))
    subprocess.run(
        ["cargo", "build", "--offline", "--release", "--manifest-path", str(pkg / "Cargo.toml")],
        check=True,
        env=env,
        stdout=sys.stderr,
    )
    return target / "cargo" / "release" / "nix-bench"


def project(case: str, spec: dict, inputs: Path, out: Path) -> Path:
    if "project" in spec:
        return inputs / spec["project"]
    root = out / "projects" / case
    root.mkdir(parents=True, exist_ok=True)
    (root / "flake.nix").write_text(
        '{inputs.nixpkgs = {url = "github:NixOS/nixpkgs"; flake = false;}; '
        "outputs = {self, nixpkgs}: {packages.x86_64-linux.default = "
        + spec["expr"]
        + ";};}\n"
    )
    (root / "flake.lock").write_text(json.dumps(FIXTURE_LOCK))
    return root


def native(probe: Path, case: str, spec: dict, inputs: Path, out: Path, reference: Path | None):
    cmd = [
        str(probe),
        "--project",
        str(project(case, spec, inputs, out)),
        "--installable",
        spec.get("installable", "package:default"),
    ]
    for pin in spec["inputs"].values():
        cmd += ["--nar", pin["sri"], str(inputs / pin["file"])]
    if reference is not None and reference.exists():
        cmd += ["--expect", str(reference)]
    p = subprocess.run(cmd, capture_output=True, text=True)
    if p.stderr:
        log(p.stderr.rstrip())
    try:
        return json.loads(p.stdout.strip().splitlines()[-1])
    except (IndexError, json.JSONDecodeError):
        return {"error": f"probe exited {p.returncode}: {p.stdout[-500:]}"}


def sandbox(nix_store: Path, binds: list[str], work: Path) -> list[str]:
    return [
        "/usr/bin/bwrap",
        "--die-with-parent",
        "--unshare-all",
        "--new-session",
        "--clearenv",
        "--ro-bind",
        str(nix_store),
        "/nix/store",
        *binds,
        "--proc",
        "/proc",
        "--dev",
        "/dev",
        "--bind",
        str(work),
        "/work",
        "--chdir",
        "/work",
        "--setenv",
        "HOME",
        "/work",
        "--setenv",
        "TMPDIR",
        "/work",
        "--setenv",
        "NIX_REMOTE",
        "/work/root",
        "--",
    ]


NIX_OPTIONS = [
    "--extra-experimental-features",
    "nix-command flakes",
    "--offline",
    "--no-substitute",
    "--option",
    "substituters",
    "",
    "--option",
    "builders",
    "",
    "--option",
    "max-jobs",
    "0",
    "--option",
    "allow-import-from-derivation",
    "false",
]


def timer_binds() -> list[str]:
    """Bind GNU time and the shared objects `ldd` reports for it."""
    time = Path(shutil.which("time", path="/usr/bin:/bin") or "/usr/bin/time")
    if not time.is_file():
        sys.exit("GNU time is required; see README.md")
    binds = ["--ro-bind", str(time.resolve()), "/usr/bin/time"]
    p = subprocess.run(["ldd", str(time)], capture_output=True, text=True)
    for line in p.stdout.splitlines():
        # "libc.so.6 => /path (0x...)" or "/lib64/ld-linux-x86-64.so.2 (0x...)"
        path = line.split("=>")[-1].split("(")[0].strip()
        if path.startswith("/"):
            binds += ["--ro-bind", str(Path(path).resolve()), path]
    return binds


def writable(root: Path):
    """Let a temporary directory holding Nix's read-only store be removed."""
    for parent, dirs, _ in os.walk(root):
        for name in dirs:
            path = Path(parent) / name
            if not path.is_symlink():
                path.chmod(0o755)


def official(case: str, spec: dict, inputs: Path, out: Path) -> dict:
    """Run `nix derivation show --recursive` once and cache the result."""
    reference = out / "official" / f"{case}.json"
    metrics = out / "official" / f"{case}.metrics.json"
    # Reuse a cached result only for the same case definition and Nix.
    key = hashlib.sha256(
        json.dumps([spec, NIX_STORE_PATH], sort_keys=True).encode()
    ).hexdigest()
    if reference.exists() and metrics.exists():
        cached = json.loads(metrics.read_text())
        if cached.get("key") == key:
            return cached
        log(f"official {case}: case or Nix changed, evaluating again")
        metrics.unlink()
    reference.parent.mkdir(parents=True, exist_ok=True)
    nix_root = out / "nix-2.36.0"
    if not nix_root.exists():
        tmp = Path(tempfile.mkdtemp(dir=out))
        subprocess.run(
            [
                "tar",
                "-xf",
                str(inputs / "nix-2.36.0-x86_64-linux.tar.xz"),
                "--strip-components=1",
                "-C",
                str(tmp),
                "nix-2.36.0-x86_64-linux/store",
            ],
            check=True,
        )
        tmp.rename(nix_root)
    nix = f"{NIX_STORE_PATH}/bin/nix"
    binds = []
    overrides = []
    for name, pin in spec["inputs"].items():
        source = out / "sources" / pin["file"].removesuffix(".nar")
        if not source.exists():
            source.parent.mkdir(parents=True, exist_ok=True)
            tmp = Path(tempfile.mkdtemp(dir=source.parent))
            restore = sandbox(nix_root / "store", ["--bind", str(tmp), "/restore"], tmp)
            with open(inputs / pin["file"], "rb") as nar:
                subprocess.run(
                    restore + [f"{NIX_STORE_PATH}/bin/nix-store", "--restore", "/restore/source"],
                    stdin=nar,
                    check=True,
                )
            (tmp / "source").rename(source)
            tmp.rmdir()
        binds += ["--ro-bind", str(source), f"/inputs/{name}"]
        overrides += ["--override-input", name, f"path:/inputs/{name}?narHash={pin['sri']}"]
    root = project(case, spec, inputs, out)
    binds += ["--ro-bind", str(root), "/project"]
    attribute = spec.get("attribute", "packages.x86_64-linux.default")
    work = Path(tempfile.mkdtemp(dir=out))
    try:
        store = work / "store"
        store.mkdir()
        timing = store / "time"
        # Bubblewrap's PID namespace init hides the child's peak RSS from an
        # outside timer, so GNU time runs inside the sandbox around Nix.
        timer = timer_binds()
        cmd = [
            *sandbox(nix_root / "store", binds + timer, store),
            "/usr/bin/time",
            "-f",
            "%e %M",
            "-o",
            "/work/time",
            nix,
            *NIX_OPTIONS,
            "derivation",
            "show",
            "--recursive",
            "--no-write-lock-file",
            f"path:/project#{attribute}",
            *overrides,
        ]
        log(f"official {case}")
        with open(reference, "wb") as stdout:
            p = subprocess.run(cmd, stdout=stdout, stderr=subprocess.PIPE)
        if p.returncode:
            reference.unlink()
            raise RuntimeError(f"official Nix failed for {case}: {p.stderr.decode()[-2000:]}")
        secs, kib = timing.read_text().split()[-2:]
    finally:
        # Nix leaves its store objects read-only.
        writable(work)
        shutil.rmtree(work)
    graph = json.loads(reference.read_text())
    result = {
        "key": key,
        "secs": float(secs),
        "peak_rss_kib": int(kib),
        "derivations": len(graph["derivations"]),
    }
    metrics.write_text(json.dumps(result))
    return result


def positive(value: str) -> int:
    count = int(value)
    if count < 1:
        raise argparse.ArgumentTypeError("must be at least 1")
    return count


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cases", nargs="*", help="cases to run (default: all non-optional)")
    parser.add_argument("--repeat", type=positive, default=3, help="native runs per case")
    parser.add_argument("--no-official", action="store_true", help="skip official Nix")
    parser.add_argument("--label", default="native", help="name for this native build")
    args = parser.parse_args()
    inputs = Path(os.environ.get("MISE_PKG_BENCH_INPUTS", "")).resolve()
    if not os.environ.get("MISE_PKG_BENCH_INPUTS") or not inputs.is_dir():
        sys.exit("set MISE_PKG_BENCH_INPUTS to the directory described in README.md")
    out = Path(os.environ.get("MISE_PKG_BENCH_OUT", REPO / "target" / "nix-bench")).resolve()
    out.mkdir(parents=True, exist_ok=True)
    selected = args.cases or [name for name, spec in CASES.items() if not spec.get("optional")]
    for name in selected:
        if name not in CASES:
            sys.exit(f"unknown case {name}; choose from {', '.join(CASES)}")
    probe = build_probe(out)
    rows = []
    for name in selected:
        spec = CASES[name]
        # Without official Nix there is no comparison, even if an older
        # reference is cached.
        reference = None if args.no_official else out / "official" / f"{name}.json"
        nix = None if args.no_official else official(name, spec, inputs, out)
        runs = []
        for i in range(args.repeat):
            log(f"native {name} run {i + 1}/{args.repeat}")
            runs.append(native(probe, name, spec, inputs, out, reference))
            if "error" in runs[-1]:
                break
        row = {"case": name, "label": args.label, "nix": nix, "runs": runs}
        # A case only has a result when every requested run succeeded, and it
        # only matches when every run matched.
        if not any("error" in r for r in runs):
            row["native"] = {
                "eval_secs": statistics.median(r["eval_secs"] for r in runs),
                "total_secs": statistics.median(r["total_secs"] for r in runs),
                "peak_rss_kib": max(r["peak_rss_kib"] for r in runs),
                "derivations": runs[0]["derivations"],
                "drv_path": runs[0]["drv_path"],
                "match": None if reference is None else all(r.get("match") is True for r in runs),
            }
        rows.append(row)
        log(json.dumps(row.get("native") or runs[-1]))
    (out / f"results-{args.label}.json").write_text(json.dumps(rows, indent=2))
    print(
        "| Case | Derivations | Nix peak MiB | Nix s | Native peak MiB | Native eval s"
        " | Native total s | RSS ratio | Same graph |"
    )
    print("|---|---:|---:|---:|---:|---:|---:|---:|---|")
    for row in rows:
        nix, nat = row["nix"], row.get("native")
        if nat is None:
            print(f"| {row['case']} | | | | error: {row['runs'][-1]['error'][:80]} | | | | |")
            continue
        mib = lambda kib: f"{kib / 1024:,.0f}"
        ratio = f"{nat['peak_rss_kib'] / nix['peak_rss_kib']:.2f}" if nix else ""
        print(
            f"| {row['case']} | {nat['derivations']:,} | {mib(nix['peak_rss_kib']) if nix else ''}"
            f" | {nix['secs'] if nix else ''} | {mib(nat['peak_rss_kib'])} | {nat['eval_secs']:.2f}"
            f" | {nat['total_secs']:.2f} | {ratio} | {nat['match']} |"
        )


if __name__ == "__main__":
    main()
