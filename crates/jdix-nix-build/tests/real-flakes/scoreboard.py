#!/usr/bin/env python3
"""Real-project scoreboard: native mise-pkg against official Nix 2.36, per
project and per selection. Local only; see README.md ("Scoreboard").

It extends run.py, whose sandboxes, private Nix store and comparison it
reuses, from one default selection per kind to the selections listed in
`selections.tsv`, and adds realization on the Nix side. Each stage reads and
writes `DATA/<results>/`, by default `scoreboard` (or
`scoreboard-<system>` for another system):

  enumerate  list each project's outputs with Nix: substitution only, no builds
  select     draft selections.tsv rows from the enumeration, for review
  compare    evaluate every selection on both sides and compare the derivations
  native     realize each matching selection natively: prime, cold, warm, smoke
  nix        realize each selection with Nix: prime, cold, warm, smoke
  check      the checkouts are unchanged and no host Nix exists
  report     write the Markdown scoreboard and the ranked failure buckets

Third-party code runs only in sandboxes with no credentials and no network,
except hash-pinned fixed-output fetches during the Nix prime.
"""

import argparse
import base64
import collections
import concurrent.futures
import fcntl
import hashlib
import json
import os
import platform
import re
import shlex
import shutil
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
# `python3 -I` leaves the script's directory off the path; run.py is ours.
sys.path.insert(0, str(HERE))
import run as h  # noqa: E402

KINDS = ("package", "app", "shell")
FLAKE = h.FLAKE
# Each local build phase stops after this long; it is a timeout, not a verdict.
PHASE_TIMEOUT = int(os.environ.get("SCOREBOARD_PHASE_TIMEOUT", 1800))
SMOKE_TIMEOUT = 60
# Matching build parallelism on both sides: the tool asks the library for one
# job with one core too. released/ measures the jdix command, which uses every
# core for a build, so it raises Nix's.
NIX_BUILD = {"max-jobs": "1", "cores": os.environ.get("SCOREBOARD_NIX_CORES", "1")}


# --- Selections --------------------------------------------------------------


class Selection:
    """One thing a developer would run: `nix build`, `nix run` or `nix
    develop` with an optional fragment. The empty fragment is the CLI's
    default with its fallbacks."""

    def __init__(self, pid, kind, fragment, smoke, realize, note=""):
        if kind not in KINDS:
            raise ValueError(f"{pid}: unknown kind {kind}")
        self.pid, self.kind, self.fragment = pid, kind, fragment
        self.smoke, self.realize, self.note = smoke, realize, note

    @property
    def tag(self):
        label = f"{self.kind}.{self.fragment or '-'}"
        safe = re.sub(r"[^A-Za-z0-9._+-]", "_", label)
        if safe != label or len(safe) > 60:
            safe = safe[:48] + "." + hashlib.sha256(label.encode()).hexdigest()[:8]
        return safe

    @property
    def key(self):
        return f"{self.pid}/{self.tag}"

    def command(self):
        verb = {"package": "nix build", "app": "nix run", "shell": "nix develop"}[self.kind]
        return verb + (f" .#{self.fragment}" if self.fragment else "")

    def smoke_args(self):
        """The arguments for a package's or app's program, or None to only
        build it."""
        return None if self.smoke in ("", "-") else shlex.split(self.smoke)

    def smoke_script(self):
        """The `bash -c` script run in a dev shell."""
        return "echo dev-shell-ok" if self.smoke in ("", "-") else self.smoke


def read_selections(path):
    """`selections.tsv`: id, kind, fragment (- for the default), smoke
    command, realize (y/n), note. Lines starting with # are comments."""
    selections = collections.OrderedDict()
    for number, line in enumerate(path.read_text().splitlines(), 1):
        if not line.strip() or line.startswith("#"):
            continue
        fields = line.split("\t")
        if len(fields) < 5:
            sys.exit(f"{path}:{number}: expected at least 5 tab-separated fields")
        pid, kind, fragment, smoke, realize = fields[:5]
        note = fields[5] if len(fields) > 5 else ""
        selection = Selection(pid, kind, "" if fragment == "-" else fragment, smoke, realize == "y", note)
        selections.setdefault(pid, []).append(selection)
    return selections


def quote_attr(name):
    """Quote a single attribute name as Nix selectors expect."""
    if re.fullmatch(r"[A-Za-z_][A-Za-z0-9_'-]*", name):
        return name
    escaped = (
        name.replace("\\", "\\\\")
        .replace('"', '\\"')
        .replace("\n", "\\n")
        .replace("\r", "\\r")
        .replace("\t", "\\t")
        .replace("${", "\\${")
    )
    return f'"{escaped}"'


def native_fragment(fragment):
    """Format a selection's attribute fragment for real-flakes, keeping empty
    (default) fragments empty and wrapping dotted names in literal quotes."""
    if not fragment:
        return fragment
    if "." in fragment:
        if '"' in fragment:
            raise ValueError(
                f"native selector cannot quote attribute name containing both '.' and '\"': {fragment!r}"
            )
        return f'"{fragment}"'
    return fragment


def attr_path(category, name, system):
    if name is None:
        return f"{category}.{system}"
    return f"{category}.{system}.{quote_attr(name)}"


def resolve(names, selection, system):
    """The attribute path official Nix shows for a selection, as the CLI
    would find it: None when absent, "unknown: ..." when a category it
    would consult could not be enumerated."""
    if names is None:
        return "unknown: outputs were not enumerated"
    if not selection.fragment:
        attribute, fallback = h.nix_attribute(names, selection.kind, system)
        if fallback:
            # The CLI has no default here; run.py's first-name fallback
            # is a named selection.
            return None
        if attribute == "unknown":
            return "unknown: " + " | ".join(f"{k}: {v[-400:]}" for k, v in names.get("errors", {}).items())
        return attribute
    order = {"package": ["packages"], "shell": ["devShells", "packages"], "app": ["apps", "packages"]}
    for category in order[selection.kind]:
        known = names.get(category)
        if known is None:
            return f"unknown: {category} could not be enumerated"
        if selection.fragment in known:
            return attr_path(category, selection.fragment, system)
    return None


# --- Shared plumbing ---------------------------------------------------------


class Context:
    def __init__(self, args):
        self.data = args.data.resolve()
        self.system = args.system
        name = args.results or ("scoreboard" if args.system == "x86_64-linux" else f"scoreboard-{args.system}")
        self.results = self.data / name
        self.results.mkdir(parents=True, exist_ok=True)
        self.binary = self.data / "bin" / "real-flakes"
        self.binary_sha256 = file_sha256(self.binary) if self.binary.exists() else None
        self.redo = getattr(args, "redo", False)
        self.revision = getattr(args, "revision", None)
        self.done = set()
        self.cohort = collections.OrderedDict()
        for line in (self.data / "cohort.tsv").read_text().splitlines():
            if line.strip():
                fields = line.split("\t")
                self.cohort[fields[0]] = fields
        self.selections = read_selections(args.selections) if args.selections.exists() else {}
        self.jobs = args.jobs
        self.nix_cold = getattr(args, "nix_cold", COLD_MODES[0])

    def slug(self, pid):
        return self.cohort[pid][1]

    def names(self, pid):
        path = self.results / "names" / f"{pid}.json"
        return json.loads(path.read_text()) if path.exists() else None


def file_sha256(path):
    digest = hashlib.sha256()
    with open(path, "rb") as stream:
        while chunk := stream.read(1024 * 1024):
            digest.update(chunk)
    return digest.hexdigest()


def install_binary(data, binary):
    """Copy the tool into the data directory by rename, as run.py does."""
    target = data / "bin" / "real-flakes"
    target.parent.mkdir(exist_ok=True)
    staged = target.with_name(f".real-flakes.{os.getpid()}")
    shutil.copy2(binary, staged)
    os.replace(staged, target)


def publish(path, results):
    """Merge `results` (key -> record) into the JSON file at `path`."""
    path.parent.mkdir(parents=True, exist_ok=True)
    with open(path.with_name(path.name + ".lock"), "w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        current = json.loads(path.read_text()) if path.exists() else {}
        current.update(results)
        staged = path.with_name(f".{path.name}.{os.getpid()}")
        staged.write_text(json.dumps(current, indent=1, sort_keys=True))
        os.replace(staged, path)


def load(path):
    return json.loads(path.read_text()) if path.exists() else {}


def dirs_at(data, pid, base, ifd):
    """run.py's Dirs, rooted at `base` instead of its default place."""
    dirs = h.Dirs(data, pid, ifd)
    if ifd:
        dirs.base = base
        dirs.work, dirs.nix, dirs.trace, dirs.seed, dirs.own = (
            base / name for name in ("work", "nix", "trace", "seed", "own"))
    else:
        dirs.base = dirs.work = dirs.own = base
        dirs.seed = base / "tmp"
    dirs.seeded = dirs.own / "seeded"
    return dirs


def override(options, settings):
    """Replace `--option NAME VALUE` pairs in a Nix command line and add the
    settings it lacks. `substitute = true` also drops --no-substitute."""
    out, rest, seen = [], list(options), set()
    while rest:
        option = rest.pop(0)
        if option == "--no-substitute" and settings.get("substitute") == "true":
            continue
        if option == "--extra-experimental-features" and rest and "extra-experimental-features" in settings:
            # One flag: `nix develop` ignores a second one given as --option.
            out += [option, f"{rest.pop(0)} {settings['extra-experimental-features']}"]
            seen.add("extra-experimental-features")
            continue
        if option == "--option" and rest and rest[0] in settings:
            out += [option, rest[0], settings[rest[0]]]
            seen.add(rest[0])
            del rest[:2]
            continue
        out.append(option)
    for name, value in settings.items():
        if name not in seen:
            out += ["--option", name, value]
    return out


class Nix(h.Nix):
    """run.py's official Nix with per-phase settings. `net` shares the
    network (for substitution and hash-pinned fetches only), and `mounts`
    adds Bubblewrap mounts, such as a substituter for a cold run."""

    def __init__(self, data, system, ifd, net=False, settings=None, mounts=()):
        super().__init__(data, system, online=net, ifd=ifd)
        self.settings = dict(settings or {})
        self.mounts = list(mounts)
        self.path = None

    def store_mounts(self, dirs):
        return super().store_mounts(dirs) + self.mounts

    def command(self, dirs, project, args, extra_mounts=(), program=h.NIX):
        sandbox, inner = super().command(dirs, project, args, extra_mounts, program)
        if program == h.NIX and self.settings:
            inner = [inner[0], *override(inner[1:], self.settings)]
        if self.ifd and not self.online:
            # Nix's own build sandbox provides /bin/sh from this busybox
            # (`sandbox-paths`); with `sandbox = false` the outer one must.
            busybox = next(self.store.glob("*-busybox-*"), None)
            if busybox is not None:
                sandbox = [*sandbox, "--symlink", f"/nix/store/{busybox.name}/bin/busybox", "/bin/sh"]
        if self.path:
            sandbox = [*sandbox, "--setenv", "PATH", self.path]
        return sandbox, inner

    def timed(self, dirs, project, args, out, err, timeout):
        """Run Nix with a timeout of its own; (exit, seconds, peak MiB)."""
        with open(out, "wb") as stdout, open(err, "wb") as stderr:
            sandbox, inner = self.command(dirs, project, args)
            # Builds run unsandboxed here (`sandbox = false`). In Nix's own
            # sandbox a build user cannot create directories at the root,
            # such as its HOME, /homeless-shelter, which Nix refuses to
            # build with once a build left it behind. So offline phases,
            # which build, get a read-only root after every mount, and an
            # empty writable /tmp, as Nix's sandbox gives each build.
            building = self.ifd and not self.online
            if building:
                sandbox = [*sandbox, "--tmpfs", "/tmp"]
            final = ["--remount-ro", "/"] if building else []
            return h.measured(sandbox, inner, stdout, stderr, timeout=timeout, final=final)


def pool_map(jobs, function, items):
    with h.interruptible(jobs) as pool:
        futures = {pool.submit(function, item): item for item in items}
        for future in concurrent.futures.as_completed(futures):
            yield futures[future], future.result()


def tail(path, limit=3000):
    try:
        return Path(path).read_text(errors="replace")[-limit:]
    except OSError:
        return ""


LOG_TAIL_BYTES = 2048
LOG_TAIL_LINES = 40
LOG_TAIL_READ_BYTES = 64 * 1024
LOG_TAIL_MAX_READ_BYTES = 16 * LOG_TAIL_READ_BYTES
ANSI_ESCAPE = re.compile(r"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\)|[@-Z\\-_])")
CONTROL_CHARS = re.compile(r"[\x00-\x08\x0b-\x1f\x7f]")
DRV_PATH_RE = re.compile(r"/nix/store/[a-z0-9]{32}-[^\s:'\",)]+\.drv")
DRV_CONTEXT_LIMIT = 4
DRV_CONTEXT_ENV_KEYS = 64
DRV_CONTEXT_VALUE_CHARS = 512
DRV_CONTEXT_ARGS_LIMIT = 16
DRV_CONTEXT_PRIORITY_ENV_KEYS = (
    "name",
    "pname",
    "version",
    "builder",
    "src",
    "srcs",
    "url",
    "urls",
    "mirror",
    "outputHash",
    "outputHashAlgo",
    "outputHashMode",
    "predictedURL",
    "curlOpts",
    "curlOptsList",
    "postFetch",
    "downloadToTemp",
    "executable",
    "unpack",
    "stripRoot",
    "hash",
    "sha256",
    "sha512",
    "rev",
    "tag",
    "ref",
    "repo",
    "owner",
    "domain",
    "gitUrl",
    "fetchSubmodules",
    "leaveDotGit",
    "deepClone",
    "sparseCheckout",
    "system",
)


def sanitize_log_text(text):
    """Strip ANSI escapes, collapse carriage-return overwrites, and remove control bytes."""
    text = ANSI_ESCAPE.sub("", text)
    lines = []
    for raw in text.split("\n"):
        segments = [s for s in raw.split("\r") if s]
        line = segments[-1] if segments else ""
        lines.append(CONTROL_CHARS.sub("", line))
    return lines


def opens_unclear(data, partial):
    """Whether what comes before `data` decides if it opens with quoted source:
    its first whole line is numbered, or it has only blank whole lines."""
    if partial:
        data = data.partition(b"\n")[2]
    lines = sanitize_log_text(data.decode("utf-8", errors="replace"))
    if partial and not any(line.strip() for line in lines):
        return True
    return h.NUMBERED.match(lines[0]) is not None


def log_tail(path, max_bytes=LOG_TAIL_BYTES, max_lines=LOG_TAIL_LINES):
    """Return the sanitized last `max_lines` lines / `max_bytes` UTF-8 bytes of
    `path`, without the source lines that Nix quotes."""
    try:
        with open(path, "rb") as fh:
            fh.seek(0, os.SEEK_END)
            size = fh.tell()
            window = max(LOG_TAIL_READ_BYTES, max_bytes * 2)
            limit = max(LOG_TAIL_MAX_READ_BYTES, window)
            while True:
                read_from = max(0, size - window)
                fh.seek(max(0, read_from - 1))
                partial = read_from > 0 and fh.read(1) != b"\n"
                data = fh.read(size - read_from)
                unclear = read_from > 0 and opens_unclear(data, partial)
                if not unclear or window == limit:
                    break
                window = min(window * 2, limit)
    except OSError:
        return ""
    if partial:
        data = data.partition(b"\n")[2]
    lines = sanitize_log_text(data.decode("utf-8", errors="replace"))
    while lines and not lines[-1].strip():
        lines.pop()
    text = "\n".join(lines)
    if unclear:
        # Still unknown at the limit, so treat the numbered lines as quoted.
        opening = h.NUMBERED.match(text)
        text = text[opening.end():] if opening else text
    lines = h.NUMBERED.sub(h.drop_excerpt, text).rstrip("\n").split("\n")
    if lines == [""]:
        return ""
    text = "\n".join(lines[-max_lines:])
    encoded = text.encode("utf-8")
    if len(encoded) > max_bytes:
        cut = len(encoded) - max_bytes
        trimmed = encoded[cut:].decode("utf-8", errors="ignore")
        if encoded[cut - 1:cut] != b"\n":
            newline = trimmed.find("\n")
            if newline != -1 and trimmed[newline + 1:]:
                trimmed = trimmed[newline + 1:]
        text = trimmed
    return text


def _truncate_clean(value, limit=DRV_CONTEXT_VALUE_CHARS):
    text = "\n".join(sanitize_log_text(str(value)))
    if len(text) > limit:
        return text[:limit] + "...[truncated]"
    return text


def _error_drv_paths(value):
    texts = []
    if value.get("error"):
        texts.append(str(value["error"]))
    for nested_key in ("before", "warm", "smoke"):
        nested = value.get(nested_key)
        if isinstance(nested, dict):
            if nested.get("error"):
                texts.append(str(nested["error"]))
            smoke = nested.get("smoke")
            if isinstance(smoke, dict) and smoke.get("error"):
                texts.append(str(smoke["error"]))
    for run in value.get("runs", []) or []:
        if isinstance(run, dict):
            if run.get("error"):
                texts.append(str(run["error"]))
            smoke = run.get("smoke")
            if isinstance(smoke, dict) and smoke.get("error"):
                texts.append(str(smoke["error"]))
    if value.get("log_tail"):
        texts.append(str(value["log_tail"]))
    seen = []
    for text in texts:
        for match in DRV_PATH_RE.findall(text):
            if match not in seen:
                seen.append(match)
    return seen


def _summarize_drv(drv):
    if not isinstance(drv, dict):
        return None
    inputs = drv.get("inputs") if isinstance(drv.get("inputs"), dict) else {}
    srcs = inputs.get("srcs", drv.get("inputSrcs", []))
    drvs = inputs.get("drvs", drv.get("inputDrvs", {}))
    drvs_keys = sorted(drvs.keys()) if isinstance(drvs, dict) else list(drvs)
    summary = {
        "builder": drv.get("builder"),
        "args": [_truncate_clean(a) for a in (drv.get("args") or [])[:DRV_CONTEXT_ARGS_LIMIT]],
        "outputs": drv.get("outputs"),
        "inputs": {
            "srcs": list(srcs)[:DRV_CONTEXT_ARGS_LIMIT],
            "drvs": drvs_keys[:DRV_CONTEXT_ENV_KEYS],
        },
    }
    env = drv.get("env")
    if isinstance(env, dict):
        priority = [k for k in DRV_CONTEXT_PRIORITY_ENV_KEYS if k in env]
        priority_set = set(priority)
        others = [k for k in sorted(env.keys()) if k not in priority_set]
        env_out = {}
        for key in (priority + others)[:DRV_CONTEXT_ENV_KEYS]:
            env_out[key] = _truncate_clean(env[key])
        summary["env"] = env_out
    if "structuredAttrs" in drv:
        sa = drv["structuredAttrs"]
        encoded = json.dumps(sa, sort_keys=True)
        summary["structuredAttrs"] = sa if len(encoded) <= 2048 else _truncate_clean(encoded, 2048)
    return summary


def failing_drv_context(ctx, selection, value):
    """Return bounded .drv metadata from compare/ for derivations named in a failure.

    Preserves builder, args, outputs, inputs (srcs/drvs), and bounded env so
    ephemeral scoreboard runs still record enough context to classify
    unsupported fixed-output derivations (e.g. #642, #654) after work dirs are
    cleaned up.
    """
    paths = _error_drv_paths(value)
    if not paths:
        return {}
    compare_dir = ctx.results / "compare" / selection.pid / selection.tag
    candidates = [
        compare_dir / f"{selection.kind}.native.json",
        compare_dir / f"{selection.kind}.nix.json",
    ]
    found = {}
    for candidate in candidates:
        if len(found) >= DRV_CONTEXT_LIMIT or not candidate.exists():
            continue
        try:
            doc = json.loads(candidate.read_text())
        except (OSError, ValueError):
            continue
        derivations = doc.get("derivations", doc)
        if not isinstance(derivations, dict):
            continue
        for drv_path in paths:
            if len(found) >= DRV_CONTEXT_LIMIT:
                break
            name = h.strip(drv_path)
            if name in found or name not in derivations:
                continue
            summary = _summarize_drv(derivations[name])
            if summary is not None:
                found[name] = summary
    return found


# --- enumerate ---------------------------------------------------------------


def metadata_expressions(system):
    """Per category, what the selection heuristics need. Each value is
    wrapped in tryEval, so one broken output does not hide the others.
    Dev shells get none: forcing their inputs can fetch whole repositories
    (crane's Cargo git dependencies), and compare evaluates them anyway."""
    head = f"""
let
  o = (builtins.getFlake "{FLAKE}").outputs;
  s = "{system}";
  try = v: let r = builtins.tryEval v; in if r.success then r.value else null;
  label = x: if builtins.isAttrs x then (x.pname or (builtins.parseDrvName (x.name or "")).name) else "";
in
"""
    return {
        "packages": head + """
  if o ? packages && o.packages ? ${s} then builtins.mapAttrs (n: p: try (
    if builtins.isAttrs p && p ? meta && p.meta ? mainProgram then p.meta.mainProgram else null
  )) o.packages.${s} else { }
""",
        "apps": head + """
  if o ? apps && o.apps ? ${s} then builtins.mapAttrs (n: a: try (
    if builtins.isAttrs a && a ? program then builtins.unsafeDiscardStringContext (toString a.program) else null
  )) o.apps.${s} else { }
""",
    }


def enumerate_project(ctx, pid):
    """List the outputs with Nix. Nix may substitute from cache.nixos.org
    (for import from derivation) but builds nothing, so no project code
    runs; the network is shared only for that."""
    nix = Nix(ctx.data, ctx.system, ifd=False, net=True, settings={
        "substituters": "https://cache.nixos.org", "substitute": "true", "max-jobs": "0",
        "allow-import-from-derivation": "true",
    })
    base = ctx.results / "work" / "enumerate" / pid
    out = ctx.results / "names" / pid
    h.clear(base)
    out.mkdir(parents=True, exist_ok=True)
    dirs = dirs_at(ctx.data, pid, base, False)
    dirs.make()
    project = ctx.data / "git" / pid
    result = {"id": pid, "project": ctx.slug(pid), "errors": {}}
    # Nix fetches what the native side could not verify while preparing.
    error = h.seed(nix, ctx.data, pid, dirs, missing_ok=True)
    if error:
        result["errors"]["seed"] = error
        for category in ("packages", "apps", "devShells", "legacy"):
            result[category] = None
        return result
    # One evaluation for every category, else one each, so a category that
    # fails does not hide the others.
    expressions = expressions_all = h.enumerate_expressions(ctx.system)
    combined = "{ " + " ".join(f"{k} = ({v});" for k, v in expressions.items()) + " }"
    rc, *_ = nix.run(dirs, project, ["eval", "--impure", "--json", "--expr", combined],
                     out / "all.json", out / "all.err")
    if not rc:
        expressions = {}
        result.update(json.loads((out / "all.json").read_text()))
    for category, expr in expressions.items():
        rc, *_ = nix.run(dirs, project, ["eval", "--impure", "--json", "--expr", expr],
                         out / f"{category}.json", out / f"{category}.err")
        if rc:
            result[category] = None
            result["errors"][category] = h.error_tail(out / f"{category}.err", 2000)
        else:
            result[category] = json.loads((out / f"{category}.json").read_text())
    needs_build = [c for c, e in result["errors"].items() if BUILD_NEEDED.search(e)]
    if needs_build and ctx.system == "x86_64-linux" and not h.DARWIN:
        # Evaluation imports from a derivation cache.nixos.org lacks: list
        # these categories again with the imports obtained, as compare does.
        h.clear(base)
        dirs = dirs_at(ctx.data, pid, base, True)
        dirs.make()
        nix = Nix(ctx.data, ctx.system, ifd=True, net=True, settings={"substituters": CACHE, "max-jobs": "0"})
        h.ifd_cache(ctx.data)
        error = h.seed(nix, ctx.data, pid, dirs, missing_ok=True)
        if error:
            result["errors"]["seed"] = error
        for category in needs_build if not error else []:
            rc, imports = resolve_imports(ctx, dirs, project, ["eval", "--impure", "--json", "--expr",
                                                                expressions_all[category]],
                                          out / f"{category}.json", out / f"{category}.err")
            if not rc:
                result[category] = json.loads((out / f"{category}.json").read_text())
                result["errors"].pop(category)
                result.setdefault("imports_built", {})[category] = len(imports)
            else:
                result["errors"][category] = h.error_tail(out / f"{category}.err", 2000)
    for category, expr in metadata_expressions(ctx.system).items():
        if not result.get(category):
            continue
        rc, *_ = nix.run(dirs, project, ["eval", "--impure", "--json", "--expr", expr],
                         out / f"{category}.meta.json", out / f"{category}.meta.err")
        if not rc:
            result[f"{category}_meta"] = json.loads((out / f"{category}.meta.json").read_text())
    h.clear(base)
    return result


def stage_enumerate(ctx, ids):
    done = {}
    if ctx.system == "x86_64-linux" and not h.DARWIN:
        # A category that imports from a derivation is listed again with
        # the import-from-derivation store, which mounts this cache. Only
        # compare built it before, so a fresh data directory could not
        # enumerate such a project.
        h.ifd_cache(ctx.data)
    for pid, result in pool_map(ctx.jobs, lambda p: enumerate_project(ctx, p), ids):
        counts = {k: len(result[k]) if result.get(k) is not None else None for k in ("packages", "apps", "devShells")}
        print(pid, result["project"], counts, list(result["errors"]), file=sys.stderr, flush=True)
        (ctx.results / "names").mkdir(exist_ok=True)
        h.publish_text(ctx.results / "names" / f"{pid}.json", json.dumps(result, indent=1))
        done[pid] = counts
    return done


# --- select ------------------------------------------------------------------

# A dev shell's smoke command: the first tool the shell's inputs name.
# `node --version` exits before V8 starts, so it passes even when no script
# can run; `node -e 0` runs one.
SHELL_TOOLS = [
    ("cargo", "cargo --version"), ("rustc", "rustc --version"), ("rust-default", "cargo --version"),
    ("go", "go version"), ("ghc", "ghc --version"), ("cabal-install", "cabal --version"),
    ("stack", "stack --version"), ("zig", "zig version"), ("uv", "uv --version"),
    ("poetry", "poetry --version"), ("python3", "python3 --version"), ("python", "python --version"),
    ("nodejs", "node -e 0"), ("bun", "bun --version"), ("pnpm", "pnpm --version"),
    ("yarn", "yarn --version"), ("deno", "deno --version"), ("ocaml", "ocaml -version"),
    ("dune", "dune --version"), ("lean4", "lean --version"), ("elixir", "elixir --version"),
    ("clojure", "clojure -Sdescribe"), ("openjdk", "java -version"), ("jdk", "java -version"),
    ("sbt", "sbt --script-version"), ("lua", "lua -v"), ("luajit", "luajit -v"),
    ("cmake", "cmake --version"), ("meson", "meson --version"), ("ninja", "ninja --version"),
    ("gcc", "gcc --version"), ("clang", "clang --version"), ("nixfmt", "nixfmt --version"),
    ("treefmt", "treefmt --version"), ("just", "just --version"), ("git", "git --version"),
]
NAMED_LIMIT = {"shell": 3, "package": 3, "app": 2}
REALIZE_NAMED = {"shell": 1, "package": 1, "app": 0}


# Without a compared shell to read, the ecosystem's usual tool.
ECOSYSTEM_SMOKE = {
    "rust": "cargo --version", "go": "go version", "python": "python3 --version", "node": "node -e 0",
    "haskell": "ghc --version", "zig": "zig version", "cpp": "cc --version", "c": "cc --version",
    "ocaml": "ocaml -version", "lean": "cmake --version", "clojure": "java -version", "scala": "java -version",
    "android": "java -version", "lua": "lua -v",
}

# The defaults of projects whose program refuses `--version`, or whose shell
# has no tool listed above, by repository and kind.
PROJECT_SMOKE = {
    ("numtide/devshell", "package"): "mdbook --version",  # runs a command in the environment
    ("nix-community/poetry2nix", "app"): "--help",
    ("snowfallorg/frost", "package"): "--help",
    # The program is a server and never exits. `--help` runs only its launch
    # script, so the shell is what tests R.
    ("juliendiot42/IBC_2024_presentation", "app"): "--help",
    ("juliendiot42/IBC_2024_presentation", "shell"): "Rscript -e 'library(rmarkdown); library(shiny)'",
}


def drv_label(path):
    """`cargo` for `/nix/store/<hash>-cargo-1.80.0`, as parseDrvName does."""
    name = h.strip(path)[33:]
    match = re.match(r"^(.*?)-(?=\d)", name)
    return match.group(1) if match else name


def shell_inputs(ctx, pid, tag):
    """The names of a compared shell's inputs, from official Nix's
    derivation: its build inputs, else its direct input derivations."""
    try:
        document = json.loads((ctx.results / "compare" / pid / tag / "shell.nix.json").read_text())
    except (OSError, ValueError):
        return None
    derivations, roots = h.graph(document)
    if len(roots) != 1:
        return None
    drv = derivations[roots[0]]
    env, structured = drv.get("env", {}), drv.get("structuredAttrs") or {}
    paths = []
    for key in ("nativeBuildInputs", "buildInputs", "propagatedBuildInputs", "packages"):
        value = structured.get(key, env.get(key, ""))
        paths += value if isinstance(value, list) else value.split()
    paths = [p for p in paths if isinstance(p, str) and p.startswith("/nix/store/")]
    if not paths:
        paths = ["/nix/store/" + d for d in drv.get("inputs", {}).get("drvs", drv.get("inputDrvs", {}))]
    return [drv_label(p.removesuffix(".drv")) for p in paths]


# Package name suffixes that keep the tool's command name.
SAME_COMMAND = ("", "-wrapper", "-minimal", "-bin", "-full", "-interactive", "-unwrapped", "-slim", "-headless")


def shell_smoke(inputs):
    labels = {label for label in (inputs or []) if label}
    for tool, command in SHELL_TOOLS:
        if any(tool + suffix in labels for suffix in SAME_COMMAND):
            return command
    return "-"


def draft_project(ctx, pid, names, system):
    """Draft selections: the CLI default of each kind, then a few named
    outputs. Defaults are realized, and the first named shell or package
    when that kind has no default; the rest are compared only."""
    rows = []
    if names is None:
        return [(pid, kind, "-", "-", "y", "not enumerated") for kind in KINDS]
    ecosystem = ctx.cohort[pid][3]

    def smoke_for(fragment):
        inputs = shell_inputs(ctx, pid, Selection(pid, "shell", fragment, "-", False).tag)
        if inputs is not None:
            return shell_smoke(inputs)
        return ECOSYSTEM_SMOKE.get(ecosystem, "-")
    for kind in KINDS:
        attribute, fallback = h.nix_attribute(names, kind, system)
        if attribute is None or fallback:
            continue
        if kind == "app" and not attribute.startswith(("apps.", "defaultApp.")):
            # `nix run` would run the default package: the package row covers it.
            continue
        smoke = PROJECT_SMOKE.get((ctx.slug(pid), kind))
        if smoke is None:
            smoke = smoke_for("") if kind == "shell" else "--version"
        rows.append((pid, kind, "-", smoke, "y", attribute.split(".", 2)[0]))
    categories = {"shell": "devShells", "package": "packages", "app": "apps"}
    for kind in ("shell", "package", "app"):
        known = names.get(categories[kind]) or []
        named = [n for n in known if n != "default"][:NAMED_LIMIT[kind]]
        for index, name in enumerate(named):
            smoke = smoke_for(name) if kind == "shell" else "--version"
            has_default = any(row[1] == kind for row in rows if row[2] == "-")
            realize = "y" if index < REALIZE_NAMED[kind] and not has_default else "n"
            rows.append((pid, kind, name, smoke, realize, ""))
    return rows


def stage_select(ctx, ids, output):
    lines = ["# id\tkind\tfragment\tsmoke\trealize\tnote"]
    for pid in ids:
        for row in draft_project(ctx, pid, ctx.names(pid), ctx.system):
            lines.append("\t".join(row))
    output.write_text("\n".join(lines) + "\n")
    print(f"wrote {len(lines) - 1} selections to {output}", file=sys.stderr)



# --- Official Nix with cache.nixos.org and offline builds ---------------------

CACHE = "https://cache.nixos.org"
# The imports Nix stopped at because builds are disabled, and the imports
# waiting on them.
IMPORT_DRV = re.compile(r"Cannot build '(/nix/store/[0-9a-z]{32}-[^']+\.drv)'\.\s*\n\s*"
                        r"Reason: (?:local builds are disabled|\d+ dependenc(?:y|ies) failed)")


def obtain(ctx, dirs, project, targets, out, label, build=True, timeout=None, deadline=None):
    """Make targets valid in an import-from-derivation store as Nix with
    cache.nixos.org would, but with no project code run while there is a
    network: substitute what the cache has by store path (asked for the
    targets, Nix with builds disabled gives up on their inputs as soon as
    one target cannot be built), build the fixed-output derivations with
    the network (hash-pinned fetches) after building what they need
    offline, then, if `build`, build the rest offline."""
    if deadline is None and timeout is not None:
        deadline = time.monotonic() + timeout
    online = Nix(ctx.data, ctx.system, ifd=True, net=True, settings={"substituters": CACHE, "max-jobs": "0"})
    offline = Nix(ctx.data, ctx.system, ifd=True, settings={"substituters": "", **NIX_BUILD})
    summary = {}
    fods, fod_outputs = set(), set()

    def remaining(cap=PHASE_TIMEOUT):
        if deadline is None:
            return cap
        left = deadline - time.monotonic()
        return min(cap, left) if left > 0 else 0

    def out_of_time():
        summary["timed_out"] = True
        summary["error"] = f"phase timeout exceeded after {PHASE_TIMEOUT} s"
        summary["fod_outputs"] = sorted(fod_outputs)
        return summary

    limit = remaining()
    if limit <= 0:
        return out_of_time()
    online.timed(dirs, project, ["build", "--dry-run", *targets], out / f"{label}.plan.out",
                 out / f"{label}.plan.err", limit)
    will_build, cached = dry_run(tail(out / f"{label}.plan.err", 10 ** 7))
    summary["substituted"] = len(cached)
    if cached:
        limit = remaining()
        if limit <= 0:
            return out_of_time()
        rc, *_ = online.timed(dirs, project, ["build", "--no-link", "--keep-going", *cached],
                              out / f"{label}.substitute.out", out / f"{label}.substitute.err", limit)
        summary["substitute_exit"] = rc
    if will_build:
        limit = remaining(600)
        if limit <= 0:
            return out_of_time()
        offline.timed(dirs, project, ["derivation", "show", *will_build], out / f"{label}.drvs.json",
                      out / f"{label}.drvs.err", limit)
        try:
            fods, fod_outputs = fixed_outputs(json.loads((out / f"{label}.drvs.json").read_text()))
        except ValueError:
            pass
    summary["fixed_outputs"] = len(fods)
    if fods:
        wanted = [d + "^*" for d in sorted(fods)]
        limit = remaining(600)
        if limit <= 0:
            return out_of_time()
        rc, *_ = offline.timed(dirs, project, ["build", "--dry-run", *wanted], out / f"{label}.fdry.out",
                               out / f"{label}.fdry.err", limit)
        if rc:
            # Without the whole prerequisite list, the networked fetch step
            # could build a regular derivation: only fixed-output builders
            # may get the network.
            summary["deps_exit"] = rc
            summary["deps_limit"] = 600
            summary["error"] = ("listing fixed-output prerequisites offline failed: "
                                + h.error_tail(out / f"{label}.fdry.err", 1500))
            summary["fod_outputs"] = sorted(fod_outputs)
            return summary
        deps, _ = dry_run(tail(out / f"{label}.fdry.err", 10 ** 7))
        deps = sorted(set(deps) - fods)
        if deps:
            limit = remaining()
            if limit <= 0:
                return out_of_time()
            rc, *_ = offline.timed(dirs, project, ["build", "--no-link", "--keep-going", *[d + "^*" for d in deps]],
                                   out / f"{label}.deps.out", out / f"{label}.deps.err", limit)
            summary["fetcher_builds"] = len(deps)
            if rc:
                # The fetch step has the network and no sandbox: it must
                # find every regular prerequisite built, or it would build
                # project code with the network.
                summary["deps_exit"] = rc
                summary["error"] = ("building fixed-output prerequisites offline failed: "
                                    + h.error_tail(out / f"{label}.deps.err", 1500))
                summary["fod_outputs"] = sorted(fod_outputs)
                return summary
        limit = remaining()
        if limit <= 0:
            return out_of_time()
        fetch = Nix(ctx.data, ctx.system, ifd=True, net=True,
                    settings={"substituters": "", "max-jobs": "4", "cores": "1"})
        rc, *_ = fetch.timed(dirs, project, ["build", "--no-link", "--keep-going", *wanted],
                             out / f"{label}.fetch.out", out / f"{label}.fetch.err", limit)
        summary["fetch_exit"] = rc
        if rc:
            summary["fetch_error"] = h.error_tail(out / f"{label}.fetch.err", 1500)
    if build and set(will_build) - fods:
        limit = remaining()
        if limit <= 0:
            return out_of_time()
        rc, *_ = offline.timed(dirs, project, ["build", "--no-link", "--keep-going", *targets],
                               out / f"{label}.build.out", out / f"{label}.build.err", limit)
        summary["build_exit"] = rc
    summary["fod_outputs"] = sorted(fod_outputs)
    return summary


def resolve_imports(ctx, dirs, project, args, stdout, stderr, rounds=30):
    """Run a Nix evaluation that imports from derivations as a developer's
    Nix would: with the network and cache.nixos.org, and each import the
    cache lacks obtained as `obtain` does, until it succeeds or stops on
    something else. Returns (exit, imports obtained)."""
    online = Nix(ctx.data, ctx.system, ifd=True, net=True, settings={
        "substituters": CACHE, "max-jobs": "0", "allow-import-from-derivation": "true"})
    obtained = []
    deadline = time.monotonic() + PHASE_TIMEOUT
    rc = 124
    for index in range(rounds):
        left = deadline - time.monotonic()
        if left <= 0:
            # Counts as Nix's own failure: building the imports took longer
            # than a phase may.
            with open(stderr, "a") as err:
                err.write(f"\nerror: imports from derivation still unbuilt after {PHASE_TIMEOUT} s\n")
            return rc, obtained
        rc, *_ = online.timed(dirs, project, args, stdout, stderr, left)
        imports = sorted(set(IMPORT_DRV.findall(tail(stderr, 10 ** 6))) - set(obtained))
        if rc == 0 or not imports:
            return rc, obtained
        if time.monotonic() >= deadline:
            # Counts as Nix's own failure: building the imports took longer
            # than a phase may.
            with open(stderr, "a") as err:
                err.write(f"\nerror: imports from derivation still unbuilt after {PHASE_TIMEOUT} s\n")
            return rc, obtained
        obtained += imports
        obtain(ctx, dirs, project, [d + "^*" for d in imports], stderr.parent, f"{stderr.stem}.import{index}",
               deadline=deadline)
    return rc, obtained


# --- compare -----------------------------------------------------------------


def compare_project(ctx, pid, recorded=None):
    """Compare every selection of a project, as run.py does for one per kind.
    On Linux for this machine's system, import from derivation is allowed on
    both sides (run.py --ifd). For another system nothing can be built, so
    evaluation may only fetch (run.py --fetch). With `recorded`, only the
    native side runs, against official rows a Linux run recorded."""
    slug, selections = ctx.slug(pid), ctx.selections.get(pid, [])
    names = ctx.names(pid)
    base = ctx.results / "compare" / pid
    base.mkdir(parents=True, exist_ok=True)
    ifd = ctx.system == "x86_64-linux" and not h.DARWIN
    if recorded is not None:
        nix_root_hash = h.recorded_root_hash(base)
        rows = {}
        scratch = ctx.results / "work" / "native" / pid
        scratch.mkdir(parents=True, exist_ok=True)
        prepared = load(ctx.data / "fetch" / f"{pid}.json")
        for selection in selections:
            if selection.key not in recorded:
                continue
            row = dict(recorded[selection.key])
            for stale in ("diff", "program_mismatch", "outputs_match"):
                row.pop(stale, None)
            out = base / selection.tag
            # Fetching what evaluation locks itself, as official Nix did;
            # on Linux also importing from derivations, as compare does.
            row["native"] = h.native_eval(ctx.data, ctx.binary, pid, selection.kind,
                                          native_fragment(selection.fragment), out,
                                          ctx.system, nix_root_hash, not ifd,
                                          scratch / selection.tag if ifd else None)
            if prepared.get("status") == "error":
                native = row["native"]
                native.update(status="error", stage="inputs", error=prepared["error"],
                              eval_error=native.get("error"))
            native_outputs = root_outputs(out / f"{selection.kind}.native.json", row["native"].get("drv_path"))
            if native_outputs is not None and row["nix"].get("outputs") is not None:
                row["outputs_match"] = native_outputs == row["nix"]["outputs"]
            row["native_host"] = platform.system().lower() + "-" + platform.machine()
            row["verdict"] = "setup-error" if row["nix"].get("status") == "skipped" else h.verdict(
                row, out, selection.kind)
            rows[selection.key] = row
        try:
            h.clear(scratch)
        except OSError:
            pass
        return rows
    nix = h.Nix(ctx.data, ctx.system, online=not ifd, ifd=ifd)
    dirs = h.Dirs(ctx.data, pid, ifd) if ifd else dirs_at(ctx.data, pid, ctx.results / "work" / "compare" / pid,
                                                          False)
    rows = {}

    def setup_error(error):
        return {s.key: dict(base_row(s), native={"status": "error", "error": f"setup: {error}"},
                            nix={"status": "skipped"}, verdict="setup-error") for s in selections}

    def base_row(selection):
        return {"project": slug, "id": pid, "kind": selection.kind, "name": selection.fragment,
                "tag": selection.tag, "command": selection.command(), "ifd": ifd}

    (ctx.data / "ifd-state").mkdir(exist_ok=True)
    with open(ctx.data / "ifd-state" / f"{pid}.lock", "w") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return {k: dict(v, lock_busy=True) for k, v in
                    setup_error(f"another comparison is holding ifd-state/{pid}.lock").items()}
        try:
            if ifd:
                dirs.reset()
            else:
                h.clear(dirs.base)
                dirs.make()
        except OSError as error:
            return setup_error(f"preparing {dirs.work}: {error}")
        # Official Nix fetches what the native side could not verify.
        error = h.seed(nix, ctx.data, pid, dirs, missing_ok=True)
        if error:
            return setup_error(error)
        prepared = load(ctx.data / "fetch" / f"{pid}.json")
        project = ctx.data / "git" / pid
        nix.run(dirs, project, ["flake", "metadata", "--json", FLAKE], base / "metadata.json", base / "metadata.err")
        nix_root_hash = h.recorded_root_hash(base)
        online = Nix(ctx.data, ctx.system, ifd=ifd, net=True, settings={
            "substituters": "https://cache.nixos.org", "substitute": "true", "max-jobs": "0",
            "allow-import-from-derivation": "true"})
        for selection in selections:
            out = base / selection.tag
            h.clear(out)
            out.mkdir(parents=True)
            row = base_row(selection)
            attribute = resolve(names, selection, ctx.system)
            compare_selection(ctx, nix, online, dirs, pid, out, selection, attribute, nix_root_hash, row, ifd,
                              prepared)
            rows[selection.key] = row
        # Each comparison leaves a private store (and builds) behind.
        try:
            h.clear(dirs.base)
        except OSError:
            pass
    return rows


# Official Nix needs to build to go on: evaluation imports from a derivation
# that cache.nixos.org does not have.
BUILD_NEEDED = re.compile(r"unable to start any build|max-jobs|cannot build .* during evaluation|"
                          r"import from derivation", re.I)


def compare_selection(ctx, nix, online, dirs, pid, out, selection, attribute, nix_root_hash, row, ifd,
                      prepared=None):
    """run.py's compare_selection, with official Nix as a developer runs it:
    it fetches what evaluation locks itself and substitutes what it imports
    from derivations, building nothing (so no project code runs while it
    has the network). Only if an import needs a local build does it
    evaluate again offline, building in the outer sandbox (run.py --ifd)."""
    project = ctx.data / "git" / pid
    row["nix_attribute"] = "unknown" if attribute and attribute.startswith("unknown") else attribute
    native = h.native_eval(ctx.data, ctx.binary, pid, selection.kind, native_fragment(selection.fragment), out,
                           ctx.system, nix_root_hash, not ifd, dirs.own / f"native-{selection.tag}" if ifd else None)
    if (prepared or {}).get("status") == "error":
        # The locked inputs never reached the verified cache: the native
        # side's own fetch failed, and that is its first error.
        native.update(status="error", stage="inputs", error=prepared["error"], eval_error=native.get("error"))
    row["native"] = native
    if ifd:
        h.ifd_cache(ctx.data)
        # Before `seed` repairs it: a change from the previous selection's
        # official side still makes this row a setup error.
        if not native.get("setup_error") and not h.intact(nix, project, dirs):
            native["setup_error"] = "an import-from-derivation build changed a seeded input"
        error = h.seed(nix, ctx.data, pid, dirs, native.get("timing", {}).get("fetched_nar_hashes", []),
                       missing_ok=True)
        if error:
            native["setup_error"] = error
    if native.get("setup_error"):
        nix_row = {"status": "skipped"}
    elif attribute is None:
        nix_row = {"status": "absent"}
    elif attribute.startswith("unknown"):
        nix_row = {"status": "error", "error": "enumerating outputs: " + attribute[len("unknown: "):]}
    else:
        nix_row = h.official(online, dirs, project, out, selection.kind, attribute, row)
        if ifd and nix_row.get("status") == "error" and BUILD_NEEDED.search(nix_row.get("error", "")):
            # Obtain the imports the cache lacks, then evaluate again.
            first = nix_row
            _, imports = resolve_imports(ctx, dirs, project, eval_args(row), out / "imports.out",
                                         out / "imports.err")
            nix_row = h.official(online, dirs, project, out, selection.kind, attribute, row)
            nix_row["imports_built"] = len(imports)
            nix_row["online_seconds"] = first.get("seconds")
    row["nix"] = nix_row
    if ifd and not native.get("setup_error") and not h.intact(nix, project, dirs):
        native["setup_error"] = "an import-from-derivation build changed a seeded input"
    row["verdict"] = h.verdict(row, out, selection.kind)
    native_outputs = root_outputs(out / f"{selection.kind}.native.json", native.get("drv_path"))
    if native_outputs is not None and nix_row.get("outputs") is not None:
        row["outputs_match"] = native_outputs == nix_row["outputs"]
    return row


def root_outputs(path, drv_path):
    if not drv_path:
        return None
    try:
        document = json.loads(path.read_text())
    except (OSError, ValueError):
        return None
    derivations = document.get("derivations", document)
    drv = derivations.get(h.strip(drv_path))
    if drv is None:
        return None
    return {k: v.get("path") for k, v in drv.get("outputs", {}).items()}


def stage_compare(ctx, ids, recorded_only):
    path = ctx.results / "compare.json"
    recorded = load(path) if recorded_only else None
    if recorded_only and not recorded:
        sys.exit(f"{path} has no recorded official rows")
    if not recorded_only and ctx.system == "x86_64-linux":
        h.ifd_cache(ctx.data)
    for pid, rows in pool_map(ctx.jobs, lambda p: compare_project(ctx, p, recorded), ids):
        skip_publish = any(row.get("lock_busy") for row in rows.values())
        for key, row in rows.items():
            n, x = row["native"], row["nix"]
            print(f"{key:40} {row['verdict']:13} native={n.get('seconds')}s/{n.get('rss_mib')}MiB "
                  f"nix={x.get('seconds')}s/{x.get('rss_mib')}MiB", file=sys.stderr, flush=True)
        if rows and not skip_publish:
            publish(path, rows)
        elif skip_publish:
            print(f"{pid:40} skipped publish (ifd-state/{pid}.lock busy)", file=sys.stderr, flush=True)


# --- native ------------------------------------------------------------------

# Programs whose network use, or whose presence, the warm audit flags. A
# build in the library's sandbox runs from /nix/store paths there.
NETWORK_PROGRAMS = {"curl", "wget", "git", "ssh", "real-flakes"}
NIX_PROGRAMS = {"nix", "nix-store", "nix-build", "nix-instantiate", "nix-env", "nix-shell", "nix-daemon"}
CONNECT = re.compile(r"^(\d+)\s+connect\(\d+, \{sa_family=(AF_INET6?),(.*?)\}, \d+\)\s*=\s*(-?\d+)\s*(\w+)?")
EXECVE = re.compile(r'^(\d+)\s+execve\("([^"]*)"')
LOOPBACK = re.compile(r'inet_addr\("127\.|inet_pton\(AF_INET6, "::1"|"::ffff:127\.')


def audit(trace):
    """Read an strace log of the offline invocation. Any non-loopback
    internet connection that was not refused for lack of a route is network
    use: in the builds' sandbox there is no route, so only a process outside
    it could get further. A host Nix binary run by anything is ambient Nix."""
    connects, executed = [], []
    pending = {}
    try:
        lines = Path(trace).read_text(errors="replace").splitlines()
    except OSError as error:
        return {"status": "error", "error": f"no trace: {error}"}
    for line in lines:
        if "<unfinished ...>" in line and " connect(" in line:
            pending[line.split()[0]] = line.replace("<unfinished ...>", "")
            continue
        resumed = re.match(r"^(\d+)\s+<\.\.\. connect resumed>\s*(.*)$", line)
        if resumed and resumed.group(1) in pending:
            line = pending.pop(resumed.group(1)).rstrip() + " " + resumed.group(2)
        match = CONNECT.match(line)
        if match:
            pid, family, address, result, errno = match.groups()
            if LOOPBACK.search(address):
                continue
            if result == "-1" and errno == "ENETUNREACH":
                continue
            connects.append(line[:300])
            continue
        match = EXECVE.match(line)
        if match:
            path = match.group(2)
            name = path.rsplit("/", 1)[-1]
            if path.startswith("/nix/store/"):
                continue
            if name in NIX_PROGRAMS or name in NETWORK_PROGRAMS - {"real-flakes"}:
                executed.append(path)
    nix_used = [p for p in executed if p.rsplit("/", 1)[-1] in NIX_PROGRAMS]
    return {
        "status": "ok" if not connects and not executed else "error",
        "network_connects": len(connects), "connects": connects[:5],
        "network_programs": sorted(set(executed) - set(nix_used))[:5],
        "nix_programs": sorted(set(nix_used))[:5],
    }


def native_command(selection):
    """The tool command that realizes a selection. Shells build what the
    cache lacks on both systems: Bubblewrap on Linux, Seatbelt on macOS."""
    return "develop-local" if selection.kind == "shell" else "realize"


def native_selection(ctx, selection, row, work_root):
    """Prime (online: fills the mirror, may build), then offline: a cold run
    into empty directories and a warm run with the same directories, both
    from the mirror only. The offline invocation runs under strace."""
    pid = selection.pid
    project = ctx.data / "git" / pid
    rev, last_modified = (ctx.data / "git" / f"{pid}.meta").read_text().split()
    out = ctx.results / "native" / pid / selection.tag
    h.clear(out)
    out.mkdir(parents=True)
    command = native_command(selection)
    result = {"id": pid, "tag": selection.tag, "kind": selection.kind, "command": command,
              "warm_method": WARM_METHOD}
    # stage_native requires strace on Linux.
    linux_audit = not h.DARWIN
    # The library refuses directories others can write to, up to its own.
    work_root.mkdir(mode=0o700, exist_ok=True)
    os.chmod(work_root, 0o700)
    for mode in ("online", "offline"):
        work = work_root / f"{mode[:2]}"
        h.clear(work)
        work.mkdir(parents=True, mode=0o700)
        selection_args = [selection.kind, native_fragment(selection.fragment)]
        cmd = [str(ctx.binary), command, str(ctx.data / "nars"), str(ctx.data / "mirror"), mode, str(work),
               ctx.system, *selection_args, str(project), str(ctx.data / "git" / f"{pid}.tracked"), rev,
               last_modified]
        env = {"PATH": "/usr/bin:/bin", "HOME": str(work)}
        if mode == "online":
            # Never offline, which must reach nothing.
            env.update(h.proxy_env())
        if row.get("ifd") and not h.DARWIN:
            # Evaluate as compare did: with import from derivation, from the
            # same mirror, in this run's own directories.
            (work / "ifd").mkdir(mode=0o700)
            env["REAL_FLAKES_IFD"] = str(work / "ifd")
        if selection.kind == "shell":
            env["REAL_FLAKES_SMOKE"] = selection.smoke_script()
        trace = out / f"{mode}.strace"
        if mode == "offline" and linux_audit:
            cmd = ["strace", "-f", "-qq", "--seccomp-bpf", "-e", "trace=connect,execve", "-e", "signal=none",
                   "-o", str(trace), *cmd]
        start = time.monotonic()
        with tempfile.TemporaryDirectory() as report, \
                open(out / f"{mode}.out", "wb") as so, open(out / f"{mode}.err", "wb") as se:
            time_file = Path(report, "time")
            try:
                rc = h.run_limited([*h.time_command(time_file), *cmd], PHASE_TIMEOUT, 10, stdout=so, stderr=se,
                                   stdin=subprocess.DEVNULL, env=env)
            except OSError as error:
                rc = str(error)
            _, peak = h.read_time(time_file)
        try:
            value = json.loads((out / f"{mode}.out").read_text().splitlines()[-1])
        except (IndexError, ValueError):
            value = {"status": "error", "stage": "timeout" if rc == 124 else "crash",
                     "error": f"exit {rc}: {h.error_tail(out / f'{mode}.err', 1500)}"}
        if value.get("status") != "ok" and "log_tail" not in value:
            err_tail = log_tail(out / f"{mode}.err")
            if err_tail:
                value["log_tail"] = err_tail
        value["exit"] = rc
        value["wall_seconds"] = round(time.monotonic() - start, 2)
        value["peak_rss_mib"] = peak
        value["disk_mib"] = h.disk_mib(work)
        matched = row["native"].get("drv_path")
        if value.get("status") == "ok" and value.get("drv_path") != matched:
            value.update(status="error", stage="selection",
                         error=f"realized {value.get('drv_path')}, but {matched} matched")
        if value.get("status") != "ok" and "drv_context" not in value:
            drv_ctx = failing_drv_context(ctx, selection, value)
            if drv_ctx:
                value["drv_context"] = drv_ctx
        if mode == "offline" and linux_audit:
            value["audit"] = audit(trace)
            if trace.exists():
                trace.unlink()
        result[mode] = value
        if mode == "offline" and value.get("status") == "ok" and command == "realize":
            args = selection.smoke_args()
            result["smoke"] = h.smoke(value, row, args) if args is not None else {"status": "skipped"}
            declared = row.get("mainProgram") if selection.kind != "app" else None
            if result["smoke"]["status"] == "no-program" and declared is not None:
                result["smoke"] = h.missing_program(declared)
        h.clear(work)
        if value.get("status") != "ok":
            break
    return result


def comparison_id(selection, row, side, binary_sha256=None):
    """What a realization on `side` was realized from: the selection as
    listed (its smoke command included), the program a smoke check runs,
    the comparison's derivations, and (for native) the native binary digest.
    Recorded in each realization row; a row whose identity differs from the
    current comparison's is superseded, so resume redoes it and the report
    ignores it. Nix realizes from its own evaluation alone."""
    basis = {"selection": [selection.kind, selection.fragment, selection.smoke],
             "program": [row["nix"].get("program"), row.get("mainProgram")],
             "nix": [row["nix"].get("status"), row["nix"].get("drv_path")]}
    if side == "native":
        basis["native"] = [row.get("verdict"), row["native"].get("drv_path")]
        if binary_sha256 is not None:
            basis["binary"] = binary_sha256
    return hashlib.sha256(json.dumps(basis, sort_keys=True).encode()).hexdigest()[:16]


# What a native warm run measures: a second build, run or develop that
# reuses the cold run's store, build directories and prefix. Rows from the
# earlier method, which relocated into a fresh second prefix, are superseded.
WARM_METHOD = "same-prefix"


def current(ctx, results, compared, side):
    """The realization rows in `results` that belong to the current
    comparison of their selection. A native row realized with another
    command, such as a Darwin shell staged from the cache only by `develop`,
    is superseded too."""
    binary_sha256 = getattr(ctx, "binary_sha256", None) if side == "native" else None
    rows = {}
    for selections in ctx.selections.values():
        for selection in selections:
            result, row = results.get(selection.key), compared.get(selection.key)
            if not (result and row and result.get("comparison") == comparison_id(selection, row, side, binary_sha256)):
                continue
            if side == "native" and result.get("command") != native_command(selection):
                continue
            if side == "native" and result.get("warm_method") != WARM_METHOD:
                continue
            if side == "nix" and result.get("cold_from", "local-store") != ctx.nix_cold:
                continue
            rows[selection.key] = result
    return rows


def realized(ctx, pid, compared, side):
    """(index, selection, row) for each selection to realize on one side:
    marked for realizing, evaluated (by both sides for native, by Nix for
    nix), and not the same derivation and smoke command as an earlier one."""
    seen, chosen = set(), []
    for index, selection in enumerate(ctx.selections.get(pid, [])):
        row = compared.get(selection.key)
        if not selection.realize or row is None:
            continue
        if side == "native" and row.get("verdict") != "match":
            continue
        if side == "nix" and row.get("nix", {}).get("status") != "ok":
            continue
        # `nix run` builds what `nix build` of the same derivation does, but
        # an app may run another program from it.
        # Serialized: a declaration may be a list or a set, which no tuple
        # can hash.
        program = json.dumps([row["nix"].get("program"), row.get("mainProgram")], sort_keys=True)
        identity = (selection.kind == "shell", row["nix"].get("drv_path"), selection.smoke, program)
        if identity in seen:
            continue
        seen.add(identity)
        if selection.key not in ctx.done:
            chosen.append((index, selection, row))
    return chosen


def native_project(ctx, pid, compared):
    results = {}
    root = h.SHORT_ROOT
    root.mkdir(mode=0o700, parents=True, exist_ok=True)
    for index, selection, row in realized(ctx, pid, compared, "native"):
        # Relocation needs a private prefix shorter than every store path.
        work_root = root / f"{pid}s{index}"
        with open(root / f"{pid}s{index}.lock", "w") as lock:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                continue
            result = native_selection(ctx, selection, row, work_root)
            result["started"] = time.time()
            result["comparison"] = comparison_id(selection, row, "native", getattr(ctx, "binary_sha256", None))
        results[selection.key] = result
    return results


def stage_native(ctx, ids):
    if not h.DARWIN and not shutil.which("strace"):
        sys.exit("the Linux offline audit needs strace on PATH")
    compared = load(ctx.results / "compare.json")
    if not ctx.redo:
        # Results already recorded for the current comparison stay, so a
        # stopped run can resume.
        ctx.done = set(current(ctx, load(ctx.results / "native.json"), compared, "native"))
    for pid, results in pool_map(ctx.jobs, lambda p: native_project(ctx, p, compared), ids):
        for key, result in results.items():
            off = result.get("offline", {})
            print(f"{key:40} online={result.get('online', {}).get('status')} offline={off.get('status')} "
                  f"smoke={result.get('smoke', off.get('smoke', {})).get('status')} "
                  f"audit={off.get('audit', {}).get('status')}", file=sys.stderr, flush=True)
        if results:
            publish(ctx.results / "native.json", results)


# --- nix ---------------------------------------------------------------------


def dry_run(text):
    """(will build, will fetch) store paths from `nix build --dry-run`."""
    built, fetched, current = [], [], None
    for line in text.splitlines():
        if "will be built" in line:
            current = built
        elif "will be fetched" in line:
            current = fetched
        elif line.startswith("  /nix/store/") and current is not None:
            current.append(line.strip())
        elif not line.startswith(" "):
            current = None
    return built, fetched


def fixed_outputs(document):
    """The fixed-output derivations of a `derivation show` document, and
    their output paths."""
    derivations = document.get("derivations", document)
    drvs, outputs = set(), set()
    for name, drv in derivations.items():
        outs = drv.get("outputs", {})
        if any("hash" in o or "hashAlgo" in o for o in outs.values()):
            drvs.add("/nix/store/" + h.strip(name))
            outputs.update(o["path"] if o["path"].startswith("/") else "/nix/store/" + o["path"]
                           for o in outs.values() if o.get("path"))
    return drvs, outputs


def installable(selection, row):
    """What official Nix builds for a selection: the output of the app's
    program context that holds the program, else its attribute."""
    nix_row = row["nix"]
    if row.get("kind") == "app" and nix_row.get("drv_path"):
        program = nix_row.get("program") or ""
        outputs = nix_row.get("outputs") or {}
        name = next((n for n, p in outputs.items() if p and program.startswith(f"/nix/store/{h.strip(p)}")),
                    None)
        # `^*` would also want outputs such as `debug` that the cache does
        # not keep, so Nix would build everything.
        return nix_row["drv_path"] + "^" + (name or "*")
    return f"{FLAKE}#{row['nix_attribute']}"


ENV_DRV = re.compile(r"Cannot build '(/nix/store/[0-9a-z]{32}-[^']*-env\.drv)'")


def realize_targets(nix, dirs, project, selection, row, out, label):
    """What a selection needs realized, as store-path targets where Nix
    needs them. `nix develop` builds an environment derivation from the
    shell, with bashInteractive; evaluating `nix develop` with builds
    disabled writes it and names it. The rest need the installable."""
    if selection.kind != "shell":
        return [installable(selection, row)]
    nix.timed(dirs, project, ["develop", installable(selection, row), "--command", "true"],
              out / f"{label}.out", out / f"{label}.err", PHASE_TIMEOUT)
    found = ENV_DRV.findall(tail(out / f"{label}.err", 10 ** 6))
    targets = [found[-1] + "^out"] if found else [installable(selection, row)]
    # The interactive bash `nix develop` starts, from the flake's nixpkgs
    # input, with the outputs a build of it would install.
    expr = (f'let p = (builtins.getFlake "{FLAKE}").inputs.nixpkgs.legacyPackages.{nix.system}.bashInteractive; '
            'in p.drvPath + "^" + builtins.concatStringsSep "," (p.meta.outputsToInstall or [ p.outputName ])')
    rc, *_ = nix.timed(dirs, project, ["eval", "--raw", "--impure", "--expr", expr], out / f"{label}.bash.out",
                       out / f"{label}.bash.err", PHASE_TIMEOUT)
    if rc == 0:
        targets.append((out / f"{label}.bash.out").read_text().strip())
    return targets


def eval_args(row):
    """A Nix evaluation that writes a selection's derivations to the store."""
    attribute = row["nix_attribute"]
    if row.get("kind") == "app":
        return ["eval", "--json", f"{FLAKE}#{attribute}", "--apply", h.APP_PROGRAM]
    return ["eval", "--raw", f"{FLAKE}#{attribute}.drvPath"]


def instantiate(nix, dirs, project, row, out, label):
    """Evaluate a selection so its derivations are in the store, which
    building them by store path needs. Returns the exit code."""
    rc, *_ = nix.timed(dirs, project, eval_args(row), out / f"{label}.out", out / f"{label}.err", PHASE_TIMEOUT)
    return rc


def nix_prime(ctx, pid, chosen, out):
    """Fill a private store P that cold runs substitute from: everything
    cache.nixos.org has (network, no builds), then the fixed-output
    derivations that would otherwise be built. Their builders get the
    network, as hash-pinned fetches; anything else they need is built
    first, without network."""
    base = ctx.results / "work" / "nix" / pid / "p"
    h.clear(base)
    dirs = dirs_at(ctx.data, pid, base, True)
    dirs.make()
    project = ctx.data / "git" / pid
    online = Nix(ctx.data, ctx.system, ifd=True, net=True, settings={"substituters": CACHE, "max-jobs": "0"})
    error = h.seed(online, ctx.data, pid, dirs, missing_ok=True)
    if error:
        return dirs, {"status": "error", "stage": "seed", "error": error}
    start = time.monotonic()
    targets = set()
    for selection, row in chosen:
        # Imports the cache lacks are built here, so the cold runs start
        # with them (they substitute them from this store).
        resolve_imports(ctx, dirs, project, eval_args(row), out / f"prime.eval.{selection.tag}.out",
                        out / f"prime.eval.{selection.tag}.err")
        targets.update(realize_targets(online, dirs, project, selection, row, out, f"prime.env.{selection.tag}"))
    targets = sorted(targets)
    summary = {"status": "ok", **obtain(ctx, dirs, project, targets, out, "prime", build=False)}
    if summary.get("deps_exit"):
        # The exit status too, so a prime that ran out of time is listed.
        summary.update(status="error", stage="prime", exit=summary["deps_exit"],
                       limit=summary.get("deps_limit", PHASE_TIMEOUT))
    summary["seconds"] = round(time.monotonic() - start, 2)
    return dirs, summary


# The key cache.nixos.org signs with, which the native side checks too.
CACHE_KEY = "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY="
COLD_CACHE = "/cold-cache"
# Where Nix's cold run substitutes from: `binary-cache` is a file:// cache
# of compressed NARs with signatures checked, as the native side reads its
# mirror; `local-store` is the earlier unpacked, trusted store.
COLD_MODES = ("binary-cache", "local-store")


def public_key(secret):
    """The public key of a Nix secret signing key: `name:base64(seed ||
    public key)` in libsodium's layout, so the last 32 bytes."""
    name, _, key = secret.strip().partition(":")
    return f"{name}:{base64.b64encode(base64.b64decode(key)[32:]).decode()}"


def path_infos(document):
    """(store path, info) pairs from `nix path-info --json`, a map or a
    list depending on the Nix version."""
    if isinstance(document, dict):
        items = document.items()
    else:
        items = ((info.get("path"), info) for info in document)
    for path, info in items:
        if path and info:
            yield path if path.startswith("/") else "/nix/store/" + path, info


def cold_cache(ctx, pid, prime_dirs, out):
    """Copy the prime store into a file:// binary cache of zstd-compressed
    NARs, the compression cache.nixos.org serves most paths in, so Nix's
    cold run decompresses and checks signatures as the native side does
    with its mirror. Paths from cache.nixos.org keep its signatures and
    fixed outputs their content address. The few paths built offline for
    the fetchers have neither, so a key made for this prime signs them.
    Returns (cache directory, public key, summary)."""
    root = prime_dirs.base.parent
    cache, keys = root / "k", root / "keys"
    project = ctx.data / "git" / pid
    nix = Nix(ctx.data, ctx.system, ifd=True, settings={"substituters": ""},
              mounts=["--bind", str(cache), COLD_CACHE, "--ro-bind", str(keys), "/keys"])
    summary = {}

    def run(label, args, stdout=None):
        rc, seconds, _ = nix.timed(prime_dirs, project, args, stdout or out / f"cache.{label}.out",
                                   out / f"cache.{label}.err", PHASE_TIMEOUT)
        summary[f"{label}_seconds"] = seconds
        if rc:
            # A timeout keeps its exit status, so the report lists it.
            summary["exit"] = rc
            raise RuntimeError(f"{label}: {h.error_tail(out / f'cache.{label}.err', 1500)}")

    result = None
    try:
        for path in (cache, keys):
            h.clear(path)
        (cache / h.TRACE).mkdir(parents=True)
        keys.mkdir(mode=0o700)
        run("paths", ["path-info", "--json", "--all", "--sigs"])
        infos = list(path_infos(json.loads((out / "cache.paths.out").read_text())))
        unsigned = sorted(path for path, info in infos if not info.get("ca") and not any(
            str(sig).startswith(CACHE_KEY.split(":")[0] + ":") for sig in info.get("signatures") or ()))
        summary.update(paths=len(infos), signed_here=len(unsigned))
        # Straight into the private key directory, which is cleared below
        # whatever happens, never among the output files.
        run("key", ["key", "generate-secret", "--key-name", f"real-flakes-prime-{pid}"], keys / "secret")
        public = public_key((keys / "secret").read_text())
        if unsigned:
            run("sign", ["store", "sign", "--key-file", "/keys/secret", *unsigned])
        run("copy", ["copy", "--all", "--to", f"file://{COLD_CACHE}?compression=zstd"])
        result = cache, public, dict(summary, status="ok")
    except (RuntimeError, OSError, ValueError) as error:
        result = None, None, dict(summary, status="error", stage="cache", error=str(error))
    finally:
        # The signing key goes whatever happened, an interrupt included; if
        # it cannot, the cache is not used.
        try:
            h.clear(keys)
        except OSError as error:
            result = None, None, dict(summary, status="error", stage="cache",
                                      error=f"removing the prime key: {error}")
    return result


def nix_smoke(store_nix, program, args):
    """Run a program from a Nix store, mounted read-only at /nix: no
    network, empty home, no credentials."""
    # A build-only selection is skipped whether or not it has a program.
    if args is None:
        return {"status": "skipped"}
    if not program:
        return {"status": "no-program"}
    cmd = ["/usr/bin/bwrap", "--unshare-all", "--die-with-parent", "--new-session", "--clearenv",
           "--ro-bind", str(store_nix / "store"), "/nix/store", "--proc", "/proc", "--dev", "/dev",
           "--tmpfs", "/tmp", "--setenv", "HOME", "/tmp", "--setenv", "PATH", str(Path(program).parent),
           "--", program, *args]
    with tempfile.TemporaryFile() as output:
        rc = h.run_limited(cmd, SMOKE_TIMEOUT, 5, stdout=output, stderr=output, stdin=subprocess.DEVNULL)
        output.seek(0)
        text = output.read().decode(errors="replace").strip()
    return {"status": "ok" if rc == 0 else "error", "exit": rc, "program": program, "output": text[-300:]}


def in_store(store_nix, path):
    """Where `path`, a `/nix/store/...` path as a program in the smoke
    sandbox sees it, is on the host: every link along it followed inside
    Nix's store mounted at `store_nix`, never the host's /nix. None if it
    leaves the store or loops."""
    root = store_nix / "store"
    if not path.startswith("/nix/store/"):
        return None
    pending, resolved, links = path[len("/nix/store/"):].split("/"), [], 0
    while pending:
        part = pending.pop(0)
        if part in ("", "."):
            continue
        if part == "..":
            if not resolved:
                return None
            resolved.pop()
            continue
        candidate = root.joinpath(*resolved, part)
        if not candidate.is_symlink():
            resolved.append(part)
            continue
        links += 1
        if links > 40:
            return None
        target = os.readlink(candidate)
        if target.startswith("/"):
            if not target.startswith("/nix/store/"):
                return None
            resolved = []
            target = target[len("/nix/store/"):]
        pending = target.split("/") + pending
    return root.joinpath(*resolved)


def store_executable(store_nix, path):
    """Whether `path` (`/nix/store/...`) is an executable file in the store."""
    found = in_store(store_nix, path)
    return found is not None and found.is_file() and os.access(found, os.X_OK)


def main_program(store_nix, out_paths, row):
    """The program `nix run` would pick from the built outputs: the first
    output with `bin/<mainProgram>`, else a single executable in `bin`.
    `nix build` prints every output it installs, such as a `man` output
    before `out`, so the first path alone is not where the program is."""
    name = row.get("mainProgram")
    for out_path in out_paths:
        bin_dir = in_store(store_nix, f"{out_path}/bin")
        try:
            names = os.listdir(bin_dir) if bin_dir is not None else []
        except OSError:
            continue
        programs = sorted(n for n in names if store_executable(store_nix, f"{out_path}/bin/{n}"))
        if name is not None:
            # Any path under bin, as `nix run` takes it, not only an entry.
            # A declaration that is not a path (false, 0, a list) names no
            # program.
            if isinstance(name, str) and store_executable(store_nix, f"{out_path}/bin/{name}"):
                return f"{out_path}/bin/{name}"
        elif len(programs) == 1:
            return f"{out_path}/bin/{programs[0]}"
    return None


def nix_selection(ctx, selection, row, prime_dirs, prime, out, cache=None):
    pid = selection.pid
    project = ctx.data / "git" / pid
    base = ctx.results / "work" / "nix" / pid / "c"
    h.clear(base)
    dirs = dirs_at(ctx.data, pid, base, True)
    dirs.make()
    if cache is None:
        # Nix skips this store as a substituter unless it is trusted. Its
        # paths are cache.nixos.org's (signed), fixed outputs (checked by
        # hash) and the few builds those fetchers needed.
        settings = {"substituters": "local?root=/prime&read-only=true&trusted=true",
                    "extra-experimental-features": "read-only-local-store"}
        mounts = ["--ro-bind", str(prime_dirs.nix), "/prime/nix"]
    else:
        # Untrusted, so every path needs a signature from one of these keys
        # or a valid content address. Nix skips a file:// substituter it
        # cannot write a build trace to: only this run's trace is writable.
        directory, public = cache
        trace = base / "cache-trace"
        trace.mkdir(parents=True)
        settings = {"substituters": f"file://{COLD_CACHE}", "require-sigs": "true",
                    "trusted-public-keys": f"{CACHE_KEY} {public}"}
        mounts = ["--ro-bind", str(directory), COLD_CACHE, "--bind", str(trace), f"{COLD_CACHE}/{h.TRACE}"]
    nix = Nix(ctx.data, ctx.system, ifd=True, settings={**settings, **NIX_BUILD}, mounts=mounts)
    result = {"id": pid, "tag": selection.tag, "kind": selection.kind,
              "cold_from": "local-store" if cache is None else "binary-cache"}
    error = h.seed(nix, ctx.data, pid, dirs, missing_ok=True)
    if error:
        result["cold"] = {"status": "error", "stage": "seed", "error": error}
        return result
    target = installable(selection, row)
    # Setup, untimed: evaluate once with the network but no substituters
    # and no builds, so Nix fetches the sources evaluation locks itself, as
    # the native side has them in its verified cache before it is timed.
    fetcher = Nix(ctx.data, ctx.system, ifd=True, net=True,
                  settings={"substituters": "", "max-jobs": "0", "cores": "1"})
    if instantiate(fetcher, dirs, project, row, out, "setup") and \
            not BUILD_NEEDED.search(tail(out / "setup.err", 4000)):
        # An import that needs a build is left for the timed run.
        result["cold"] = {"status": "error", "stage": "setup", "error": h.error_tail(out / "setup.err", 2000)}
        h.clear(base)
        return result
    targets = realize_targets(fetcher, dirs, project, selection, row, out, "setup.env")
    if selection.kind == "shell" and targets[0].endswith("-env.drv^out"):
        # Without a nixpkgs input, `nix develop` runs the `bash` on PATH,
        # which a developer has. Here that is the environment's builder.
        fetcher.timed(dirs, project, ["derivation", "show", targets[0][:-len("^out")]], out / "env.json",
                      out / "env.err", 600)
        try:
            document = json.loads((out / "env.json").read_text())
            builder = next(iter(document.get("derivations", document).values()))["builder"]
            nix.path = str(Path(builder).parent)
        except (ValueError, StopIteration, KeyError, TypeError):
            pass
    nix.timed(dirs, project, ["build", "--dry-run", *targets], out / "dry.out", out / "dry.err", 600)
    built, fetched = dry_run(tail(out / "dry.err", 10 ** 7))
    fod_outputs = set(prime.get("fod_outputs", []))
    result["plan"] = {"builds": len(built), "cached": len([p for p in fetched if p not in fod_outputs]),
                      "fetches": len([p for p in fetched if p in fod_outputs])}
    if selection.kind == "shell":
        args = ["develop", target, "--command", "bash", "-c", selection.smoke_script()]
    else:
        args = ["build", "--no-link", "--print-out-paths", target]
    for phase in ("cold", "warm"):
        rc, seconds, peak = nix.timed(dirs, project, args, out / f"{phase}.out", out / f"{phase}.err",
                                      PHASE_TIMEOUT)
        value = {"status": "ok" if rc == 0 else "error", "exit": rc, "seconds": seconds, "peak_rss_mib": peak}
        if rc:
            value["stage"] = "timeout" if rc == 124 else phase
            value["error"] = h.error_tail(out / f"{phase}.err", 2000)
        result[phase] = value
        if rc:
            break
    if result["cold"]["status"] == "ok":
        result["disk_mib"] = h.disk_mib(dirs.nix).get("store")
        if selection.kind == "shell":
            result["smoke"] = {"status": result["cold"]["status"],
                               "output": tail(out / "cold.out", 300).strip()}
        else:
            paths = [p for p in tail(out / "cold.out", 10 ** 6).split() if p.startswith("/nix/store/")]
            program = row["nix"].get("program") if selection.kind == "app" else (
                main_program(dirs.nix, paths, row))
            result["smoke"] = nix_smoke(dirs.nix, program, selection.smoke_args())
            declared = row.get("mainProgram") if selection.kind != "app" else None
            if result["smoke"]["status"] == "no-program" and declared is not None:
                result["smoke"] = h.missing_program(declared)
    h.clear(base)
    return result


def nix_project(ctx, pid, compared):
    chosen = [(s, row) for _, s, row in realized(ctx, pid, compared, "nix")]
    if not chosen:
        return {}
    out_root = ctx.results / "nix" / pid
    h.clear(out_root)
    out_root.mkdir(parents=True)
    prime_dirs, prime = nix_prime(ctx, pid, chosen, out_root)
    cache = None
    if prime.get("status") == "ok" and ctx.nix_cold == "binary-cache":
        directory, public, prime["cache"] = cold_cache(ctx, pid, prime_dirs, out_root)
        if directory is None:
            prime.update(status="error", stage="cache", error=prime["cache"]["error"])
            if "exit" in prime["cache"]:
                prime["exit"] = prime["cache"]["exit"]
        cache = (directory, public)
    results = {}
    for selection, row in chosen:
        out = out_root / selection.tag
        out.mkdir()
        if prime.get("status") != "ok":
            results[selection.key] = {"id": pid, "tag": selection.tag, "kind": selection.kind,
                                      "cold": dict(prime, stage=prime.get("stage", "prime")),
                                      "cold_from": ctx.nix_cold,
                                      "comparison": comparison_id(selection, row, "nix")}
            continue
        result = nix_selection(ctx, selection, row, prime_dirs, prime, out, cache)
        result["prime"] = {k: v for k, v in prime.items() if k != "fod_outputs"}
        result["comparison"] = comparison_id(selection, row, "nix")
        results[selection.key] = result
    h.clear(prime_dirs.base)
    try:
        h.clear(prime_dirs.base.parent / "k")
    except OSError as error:
        # Public NARs only (the key went with cold_cache): keep the results.
        print(f"{pid}: could not remove the cold cache: {error}", file=sys.stderr, flush=True)
    return results


def stage_nix(ctx, ids):
    if h.DARWIN:
        sys.exit("official Nix runs on Linux only")
    # The --ifd store mounts include this cache, which these phases replace.
    h.ifd_cache(ctx.data)
    # Primes, cold caches and stores share one work tree per results
    # directory, which a second `nix` stage would clear under this one.
    ctx.results.mkdir(parents=True, exist_ok=True)
    lock = open(ctx.results / "nix.lock", "w")
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        sys.exit(f"another nix stage is running on {ctx.results}")
    # A prime key left by an earlier run that was killed, whichever
    # projects or cold mode this run has.
    for keys in (ctx.results / "work" / "nix").glob("*/keys"):
        h.clear(keys)
    compared = load(ctx.results / "compare.json")
    if not ctx.redo:
        # Except where turning the prime into the cold run's binary cache
        # failed: the recorded error stays until the retry replaces it.
        recorded = load(ctx.results / "nix.json")
        ctx.done = {key for key in current(ctx, recorded, compared, "nix")
                    if ((recorded.get(key) or {}).get("cold") or {}).get("stage") != "cache"}
    for pid, results in pool_map(ctx.jobs, lambda p: nix_project(ctx, p, compared), ids):
        for key, result in results.items():
            print(f"{key:40} cold={result.get('cold', {}).get('status')}/{result.get('cold', {}).get('seconds')}s "
                  f"warm={result.get('warm', {}).get('status')}/{result.get('warm', {}).get('seconds')}s "
                  f"smoke={result.get('smoke', {}).get('status')} plan={result.get('plan')}",
                  file=sys.stderr, flush=True)
        if results:
            publish(ctx.results / "nix.json", results)


# --- check -------------------------------------------------------------------


def git_env():
    return {"PATH": "/usr/bin:/bin", "HOME": "/nonexistent", "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_CONFIG_GLOBAL": "/dev/null", "GIT_TERMINAL_PROMPT": "0", **h.proxy_env()}


def check_project(ctx, pid):
    """The checkout is the recorded commit with no edits, untracked or
    ignored files, and the same index as when it was fetched."""
    project = ctx.data / "git" / pid
    git = ["git", "-c", "core.hooksPath=/dev/null", "-C", str(project)]
    commit = ctx.cohort[pid][2]
    outputs = []
    status = ["status", "--porcelain", "--ignored", "--untracked-files=all", "--ignore-submodules=none"]
    # `ignore` in a submodule's own .gitmodules hides edits from a parent's
    # status, so each submodule reports its own.
    for args in (["rev-parse", "HEAD"], status, ["ls-files", "-s", "-z", "--recurse-submodules"],
                 ["submodule", "--quiet", "foreach", "--recursive", " ".join(["git", *status])]):
        done = subprocess.run([*git, *args], capture_output=True, env=git_env())
        if done.returncode != 0:
            # An inspection that failed shows nothing, which is not "unchanged".
            return {"status": "error", "problems": [
                f"git {args[0]} exited {done.returncode}: {done.stderr.decode(errors='replace')[-500:]}"]}
        outputs.append(done.stdout)
    head = outputs[0].decode().strip()
    status = (outputs[1] + outputs[3]).decode(errors="replace")
    tracked = outputs[2]
    recorded = (ctx.data / "git" / f"{pid}.tracked").read_bytes()
    hooks = sorted(p.name for p in (project / ".git" / "hooks").glob("*") if not p.name.endswith(".sample"))
    problems = []
    if head != commit:
        problems.append(f"HEAD is {head}, not {commit}")
    if status.strip():
        problems.append("changed or extra files: " + " ".join(status.split()[:10]))
    if tracked != recorded:
        problems.append("the index changed")
    if hooks:
        problems.append("git hooks installed: " + " ".join(hooks))
    return {"status": "ok" if not problems else "error", "problems": problems}


# Where an installed Nix puts its `nix`, besides PATH.
NIX_BINARIES = ["/nix/var/nix/profiles/default/bin/nix", "/run/current-system/sw/bin/nix",
                str(Path.home() / ".nix-profile" / "bin" / "nix"),
                str(Path.home() / ".local" / "state" / "nix" / "profile" / "bin" / "nix")]


def stage_check(ctx, ids):
    """`/nix` alone proves nothing: mise-pkg's own opt-in system store
    (`mise-pkg store setup`) lives there too. What matters is whether a
    Nix binary exists that a run could have used."""
    found = [path for path in [shutil.which("nix"), *NIX_BINARIES] if path and os.path.lexists(path)]
    host = {"nix_binary": sorted(set(found)), "nix_dir": os.path.lexists("/nix"),
            "mise_pkg_store": os.path.lexists("/nix/.mise-pkg-store"),
            "nix_on_path": shutil.which("nix") is not None,
            "nix_env": sorted(k for k in os.environ if k.startswith("NIX_"))}
    results = {pid: check_project(ctx, pid) for pid in ids}
    bad = {pid: r for pid, r in results.items() if r["status"] != "ok"}
    for pid, result in bad.items():
        print(pid, ctx.slug(pid), result["problems"], file=sys.stderr)
    publish(ctx.results / "checks.json", {"host": host, "projects": results})
    print(f"{len(results) - len(bad)}/{len(results)} checkouts unchanged; host {host}", file=sys.stderr)


# --- report ------------------------------------------------------------------

STORE_PATH = re.compile(r"/nix/store/[0-9a-z]{32}-")
NOISE = [
    (re.compile(r"(/[^\s'\"`:]*)?/nix/store/[0-9a-z]{32}-[^\s'\"`:,)]*"), "<store-path>"),
    (re.compile(r"sha256-[A-Za-z0-9+/=]{20,}"), "<hash>"),
    (re.compile(r"\b[0-9a-f]{40,64}\b"), "<hash>"),
    (re.compile(r"\b[0-9a-z]{32}\b"), "<hash>"),
    (re.compile(r"(?:/home|/Users|/tmp|/private)/[^\s'\"`:]+"), "<path>"),
    (re.compile(r"\x1b\[[0-9;]*m"), ""),
    (re.compile(r"\b\d+(\.\d+)?\b"), "N"),
]
# Named buckets for common shapes of the same root cause, checked in order
# against the exact error.
NAMED = [
    ("timeout", re.compile(r"^timeout|exit 124")),
    ("native: offline mirror lacks a key", re.compile(r"offline mirror lacks")),
    ("native: dev-shell staging takes no fetched sources", re.compile(r"dev-shell staging takes no sources")),
    ("native: unsupported builtin", re.compile(r"(unsupported|unknown|not implemented)[^\n]*builtin", re.I)),
    ("native: import from derivation refused", re.compile(r"import from derivation|derivation output.*during evaluation",
                                                          re.I)),
    ("both: fetch outside the root lock", re.compile(r"(cannot|refus|not allowed)[^\n]*(fetch|download)", re.I)),
    ("native: relocation failed", re.compile(r"relocat", re.I)),
    ("native: local build failed", re.compile(r"builder for .* failed|build of .* failed|exited with status", re.I)),
]


# Wording that names where an error happened rather than what it is.
CONTEXT = [
    (re.compile(r"^(invalid build input: )?flake (package|dev shell|app): "), ""),
    (re.compile(r" while evaluating .*$"), ""),
    (re.compile(r'\b(node|input|attribute|source node|flake node) "[^"]*"'), r"\1 <name>"),
    (re.compile(r"'[A-Za-z0-9_.-]+(\.[A-Za-z0-9_.-]+)+'"), "'<attribute>'"),
]


def normalize(text):
    """The cause of an error, without the parts that differ between
    projects: Nix's last `error:` line (the innermost one of a trace), else
    the first line that is not trace context."""
    lines = [line.strip() for line in (text or "").splitlines() if line.strip()]
    errors = [line for line in lines if line.startswith("error:") and line != "error:"
              and not line.startswith("error: …") and "(ignored)" not in line]
    if errors:
        first = errors[-1]
    else:
        first = next((line for line in lines
                      if not line.startswith(("…", "at ", "|", "warning:", "Pass '--accept-flake-config'"))), "")
    first = re.sub(r"^error:\s*", "", first)
    for pattern, replacement in CONTEXT + NOISE:
        first = pattern.sub(replacement, first)
    return first[:140]


def error_text(value):
    value = value or {}
    for key in ("error", "setup_error"):
        if value.get(key):
            return str(value[key])
    for key in ("runs", "warm"):
        nested = value.get(key)
        for item in nested if isinstance(nested, list) else [nested] if isinstance(nested, dict) else []:
            if item.get("error"):
                return str(item["error"])
            if item.get("exit"):
                return f"exit status: {item['exit']}: {item.get('stderr') or item.get('stdout') or ''}"
            if failed_smoke(item.get("smoke")):
                return smoke_error(item["smoke"])
    if failed_smoke(value.get("smoke")):
        return smoke_error(value["smoke"])
    return ""


def failed_smoke(smoke):
    return isinstance(smoke, dict) and smoke.get("status") not in (None, "ok", "skipped", "no-program")


def smoke_error(smoke):
    return str(smoke.get("error") or smoke.get("output") or f"smoke {smoke.get('status')}")


def bucket_for(stage, text):
    for name, pattern in NAMED:
        if pattern.search(text or ""):
            if name == "timeout" and not stage.startswith(("native", "nix")):
                continue
            return f"{stage}: {name.split(': ', 1)[-1]}"
    return f"{stage}: {normalize(text) or 'no error text'}"


BOTH_FAIL = ("both eval", "native smoke (Nix too)")
NIX_FAIL = ("nix realize",)
NIX_HARNESS = "nix harness"
# Official Nix failures caused by how this harness runs it, not by Nix or
# the project: builds unsandboxed in a shared outer sandbox, or a prime
# that could not prepare what the cold run substitutes. Counted apart, not
# as Nix failing.
HARNESS_ERRORS = [
    ("home directory left by an earlier unsandboxed build",
     re.compile(r'home directory "/homeless-shelter" exists')),
    ("working directory missing in the unsandboxed build", re.compile(r"Failed to setup working directory")),
    ("Nix internal assertion with builds unsandboxed", re.compile(r"Assertion '!\(flags & O_NOFOLLOW\)'")),
]


def harness_failure(nix):
    """The harness cause of an official Nix realization failure, if any."""
    for phase in ("cold", "warm"):
        value = (nix or {}).get(phase) or {}
        if value.get("status") in (None, "ok"):
            continue
        if value.get("stage") in ("prime", "cache", "seed"):
            return f"{value['stage']} failed"
        text = error_text(value) or ""
        for name, pattern in HARNESS_ERRORS:
            if pattern.search(text):
                return name
        return None
    return None


def outcome(selection, compared, native, nix):
    """One selection's progress and, if it stopped, (bucket, exact error)."""
    row = compared.get(selection.key)
    if row is None:
        return {"stage": "not-compared"}, None
    verdict = row["verdict"]
    result = {"verdict": verdict}
    if verdict == "setup-error":
        text = error_text(row["native"])
        return result, (bucket_for("setup", text), text)
    if verdict in ("both-absent", "native-only"):
        return result, None
    if verdict == "nix-error":
        text = error_text(row["nix"])
        return result, (bucket_for("nix eval (native ok)", text), text)
    if verdict == "both-error":
        text = error_text(row["nix"])
        return result, (bucket_for("both eval", text), text)
    if verdict == "native-error":
        text = error_text(row["native"])
        stage = row["native"].get("stage") or "eval"
        if str(row["native"].get("exit")) == "124":
            return result, (f"native eval: timeout after {h.TIMEOUT // 60} min", text)
        return result, (bucket_for(f"native {stage}", text), text)
    if verdict == "replay-error":
        # The derivations matched, but replaying the imports offline did not
        # select them again: an unconfirmed native result.
        replay = ((row["native"].get("timing") or {}).get("imports") or {}).get("replay")
        text = str(replay or "offline replay of the imports failed")
        return result, (bucket_for("native import replay", text), text)
    if verdict == "mismatch":
        diff = row.get("diff", {})
        text = ("program mismatch" if row.get("program_mismatch") else
                f"{diff.get('differing_count')} differing, {diff.get('only_native_count')} only native, "
                f"{diff.get('only_nix_count')} only Nix")
        return result, ("mismatch: derivations differ", text)
    if not selection.realize:
        return result, None
    return result, native_stop(native, nix) or nix_stop(nix)


def native_stop(native, nix):
    """The native realization's first failure, if any."""
    if native is None:
        return None
    for mode in ("online", "offline"):
        value = native.get(mode)
        if value is None:
            break
        if value.get("status") != "ok":
            text = error_text(value) or error_text(value.get("warm"))
            stage = value.get("stage") or "realize"
            if stage == "timeout" or value.get("exit") == 124:
                return f"native {mode}: timeout after {PHASE_TIMEOUT // 60} min", text
            return bucket_for(f"native {mode} {stage}", text), text
    offline = native.get("offline", {})
    smoke = native.get("smoke") or offline.get("smoke") or {}
    if failed_smoke(smoke):
        text = smoke_error(smoke)
        stage = "native smoke" + (" (Nix too)" if failed_smoke((nix or {}).get("smoke")) else "")
        return bucket_for(stage, text), text
    audit_result = offline.get("audit") or {}
    if audit_result.get("status") == "error":
        return "native warm: network or host program used", json.dumps(audit_result)[:500]
    return None


def nix_stop(nix):
    """Official Nix's own realization failure, kept in the failure data and
    listed apart in the report. A selection Nix did not realize has none."""
    if nix is None:
        return None
    harness = harness_failure(nix)
    if harness:
        value = nix.get("cold") if (nix.get("cold") or {}).get("status") != "ok" else nix.get("warm")
        return f"{NIX_HARNESS}: {harness}", error_text(value) or ""
    for phase in ("cold", "warm"):
        value = nix.get(phase)
        if value is not None and value.get("status") != "ok":
            text = error_text(value) or f"exit {value.get('exit')}"
            return bucket_for(f"nix realize {value.get('stage') or phase}", text), text
    if failed_smoke(nix.get("smoke")):
        text = smoke_error(nix["smoke"])
        return bucket_for("nix realize smoke", text), text
    return None


# Nix phases run once for the whole project, before its selections.
PROJECT_PHASES = ("prime substitute", "prime fetch", "prime", "cache", "seed")


def timeouts(row, native, nix):
    """(side, phase, limit in seconds) for each phase of a selection that
    ran out of time. Medians leave these out, so the report lists them."""
    found = []
    for side in ("native", "nix"):
        if row and str((row.get(side) or {}).get("exit")) == "124":
            found.append((side, "eval", h.TIMEOUT))
    native, nix = native or {}, nix or {}
    for mode in ("online", "offline"):
        value = native.get(mode) or {}
        if value.get("stage") == "timeout" or value.get("exit") == 124:
            found.append(("native", f"realize {mode}", PHASE_TIMEOUT))
    if (native.get("smoke") or {}).get("exit") == 124:
        found.append(("native", "smoke", h.SMOKE_TIMEOUT))
    cold = nix.get("cold") or {}
    # The prime's networked fetch of fixed outputs, which the cold run
    # records whether or not the prime went on.
    prime = nix.get("prime") or {}
    for step in ("substitute", "fetch"):
        if 124 in (prime.get(f"{step}_exit"), cold.get(f"{step}_exit")):
            found.append(("nix", f"prime {step}", PHASE_TIMEOUT))
    for phase in ("cold", "warm"):
        value = nix.get(phase) or {}
        if value.get("stage") == "timeout" or value.get("exit") == 124:
            # A prime or cache that ran out of time stopped the cold run.
            stage = value.get("stage")
            # The limit the command that ran out had: listing a prime's
            # prerequisites has 10 minutes.
            found.append(("nix", stage if stage in ("prime", "cache", "seed") else phase,
                          value.get("limit", PHASE_TIMEOUT)))
    if (nix.get("smoke") or {}).get("exit") == 124:
        found.append(("nix", "smoke", SMOKE_TIMEOUT))
    return found


def limit_text(seconds):
    return f"{seconds // 60} min" if seconds % 60 == 0 else f"{seconds} s"


def median(values):
    values = [v for v in values if isinstance(v, (int, float))]
    return round(statistics.median(values), 1) if values else None


def fmt(value):
    if value is None:
        return "–"
    if isinstance(value, float):
        return f"{value:.1f}" if value < 100 else f"{value:.0f}"
    return str(value)


def ok_seconds(run):
    """A run's seconds, only if it succeeded: a failed warm run is not a
    warm time. Rows that record no status succeeded."""
    run = run or {}
    return run.get("seconds") if run.get("status", "ok") == "ok" else None


def native_metrics(native, eval_seconds):
    """Times of the cold run and, if it succeeded too, the warm one. A
    shell's offline status also covers its warm run and smoke commands, so
    a failed warm run leaves its cold time."""
    if not native:
        return {}
    off = native.get("offline") or {}
    if off.get("status") != "ok" and not (
            native.get("command") != "realize" and off.get("stage") == "develop-local"
            and (off.get("smoke") or {}).get("status") == "ok"):
        return {}
    if native["command"] == "realize":
        runs = off.get("runs", [])
        cold = runs[0].get("seconds") if runs else None
        warm = ok_seconds(runs[1]) if len(runs) > 1 else None
        plan = runs[0].get("plan", {}) if runs else {}
        planning = runs[0].get("plan_seconds") if runs else None
    else:
        cold, warm, plan = off.get("seconds"), ok_seconds(off.get("warm")), off.get("plan", {})
        planning = off.get("plan_seconds")
        # `nix develop --command` times the smoke command too, so a shell's
        # times include it on both sides. Rows from before the smoke was
        # timed have no comparable times.
        cold_smoke = (native.get("smoke") or off.get("smoke") or {}).get("seconds")
        # As on the Nix side, where a failed command fails the warm run.
        warm_smoke = ok_seconds(((off.get("warm") or {}).get("smoke")) or {"status": None})
        cold = cold + cold_smoke if cold is not None and cold_smoke is not None else None
        warm = warm + warm_smoke if warm is not None and warm_smoke is not None else None
        if cold is None:
            planning = None
    add = (lambda s: round(s + (eval_seconds or 0), 2) if s is not None else None)
    return {"cold": add(cold), "warm": add(warm), "planning": planning, "peak": off.get("peak_rss_mib"),
            "disk": sum(v for v in off.get("disk_mib", {}).values() if isinstance(v, int)) or None,
            "cached": plan.get("cached"), "builds": plan.get("builds"), "fetches": plan.get("fetches")}


def nix_metrics(nix):
    if not nix or (nix.get("cold") or {}).get("status") != "ok":
        return {}
    plan = nix.get("plan", {})
    return {"cold": nix["cold"].get("seconds"), "warm": ok_seconds(nix.get("warm") or {"status": None}),
            "peak": nix["cold"].get("peak_rss_mib"), "disk": nix.get("disk_mib"),
            "cached": plan.get("cached"), "builds": plan.get("builds"), "fetches": plan.get("fetches")}


def works(result, side):
    """Whether the selection's build, app or shell worked, smoke included."""
    if not result:
        return None
    if side == "native":
        off = result.get("offline") or {}
        if off.get("status") != "ok":
            return False
        smoke = result.get("smoke") or off.get("smoke") or {}
        return smoke.get("status") in ("ok", "skipped", "no-program", None)
    if (result.get("cold") or {}).get("status") != "ok" or (result.get("warm") or {}).get("status") != "ok":
        return False
    return (result.get("smoke") or {}).get("status") in ("ok", "skipped", "no-program", None)


def record_regressions(ledger, path=None):
    target = path or (HERE / "regressions.tsv")
    lines = ["# id\tkind\tfragment\tstatus\tfirst differing derivation"]
    for (pid, kind, fragment), (status, first) in sorted(ledger.items()):
        lines.append("\t".join([pid, kind, fragment or "-", status, first]))
    staged = target.with_name(f".{target.name}.{os.getpid()}.{threading.get_ident()}")
    staged.write_text("\n".join(lines) + "\n")
    os.replace(staged, target)


def update_regressions(ctx, compared, ids, record=False, path=None):
    target = path or (HERE / "regressions.tsv")
    if not record:
        return regressions(ctx, compared, ids, path=target)
    with open(target.with_name(target.name + ".lock"), "w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        ledger, cases, problems = regressions(ctx, compared, ids, path=target)
        record_regressions(ledger, path=target)
    return ledger, cases, problems


def stage_report(ctx, ids, output, title, record=False):
    compared = load(ctx.results / "compare.json")
    # Realizations of a superseded comparison do not count.
    native = current(ctx, load(ctx.results / "native.json"), compared, "native")
    nixr = current(ctx, load(ctx.results / "nix.json"), compared, "nix")
    checks = load(ctx.results / "checks.json")
    buckets = collections.defaultdict(list)
    projects, totals = [], collections.Counter()
    selection_rows, timed_out, project_timeouts = [], [], set()
    harness_causes = collections.Counter()
    for pid in ids:
        sels = ctx.selections.get(pid, [])
        fields = ctx.cohort[pid]
        p = collections.Counter()
        nmet, xmet, stops = [], [], []
        for selection in sels:
            row = compared.get(selection.key)
            n, x = native.get(selection.key), nixr.get(selection.key)
            res, stop = outcome(selection, compared, n, x)
            p["selections"] += 1
            if row:
                p["native_eval"] += row["native"].get("status") == "ok"
                p["nix_eval"] += row["nix"].get("status") == "ok"
                p["present"] += row["nix"].get("status") != "absent"
                p["match"] += row["verdict"] == "match"
                p["mismatch"] += row["verdict"] == "mismatch"
                p["outputs_match"] += bool(row.get("outputs_match"))
            if selection.realize and row and row["nix"].get("status") != "absent":
                p["realize"] += 1
                p["native_works"] += bool(works(n, "native"))
                p["nix_works"] += bool(works(x, "nix"))
                p["nix_tried"] += x is not None and not harness_failure(x)
                p["nix_harness"] += bool(harness_failure(x))
                if harness_failure(x):
                    harness_causes[harness_failure(x)] += 1
                audit_result = ((n or {}).get("offline") or {}).get("audit")
                if audit_result:
                    p["audited"] += 1
                    p["audit_ok"] += audit_result.get("status") == "ok"
                    p["nix_execs"] += bool(audit_result.get("nix_programs"))
                if n and n.get("command") != "realize" and (n.get("offline") or {}).get("hook") is not None:
                    p["hooks"] += 1
            for side, phase, limit in timeouts(row, n, x):
                if side == "nix" and phase in PROJECT_PHASES:
                    # The project's prime, shared by its selections: once.
                    if (pid, phase) in project_timeouts:
                        continue
                    project_timeouts.add((pid, phase))
                    selection_shown = None
                else:
                    selection_shown = selection
                timed_out.append((pid, selection_shown, side, phase, limit))
            eval_seconds = (row or {}).get("native", {}).get("seconds")
            nm, xm = native_metrics(n, eval_seconds), nix_metrics(x)
            if nm and xm:
                nmet.append(nm)
                xmet.append(xm)
            if stop:
                bucket, text = stop
                buckets[bucket].append((pid, selection, text))
                stops.append(bucket)
            selection_rows.append((pid, selection, res, stop, nm, xm))
        totals.update(p)
        projects.append((pid, fields, p, nmet, xmet, stops))
    lines = [f"# {title}", ""]
    timed = [(nm, xm) for *_, nm, xm in selection_rows if nm.get("cold") and xm.get("cold")]
    coverage = {"selections": totals["selections"], "realize": totals["realize"], "timed_out": timed_out,
                "native": [nm for *_, nm, _ in selection_rows if nm.get("cold")],
                "nix": [xm for *_, xm in selection_rows if xm.get("cold")]}
    lines += report_header(ctx, totals, checks, len(ids), buckets, timed, coverage)
    lines += timeout_section(ctx, timed_out)
    lines += ["", "## Failure buckets", "",
              "Each selection stops at its first failure. Ranked by selections, then projects. "
              "The example error is exact, from the first project listed.", "",
              "| # | Bucket | Selections | Projects | Example | Exact error |", "|---|---|---|---|---|---|"]
    ranked = sorted(buckets.items(), key=lambda kv: (-len(kv[1]), -len({p for p, *_ in kv[1]}), kv[0]))
    # Where official Nix fails too, the selection is not one a developer
    # can use: listed apart, as they say nothing about mise-pkg.
    both = [(b, hits) for b, hits in ranked if b.startswith(BOTH_FAIL)]
    nix_only = [(b, hits) for b, hits in ranked if b.startswith(NIX_FAIL)]
    rank = 0
    for bucket, hits in ranked:
        if bucket.startswith(BOTH_FAIL + NIX_FAIL + (NIX_HARNESS,)):
            continue
        rank += 1
        pids = sorted({p for p, *_ in hits})
        pid, selection, text = hits[0]
        example = f"{ctx.slug(pid)} `{selection.command()}`"
        exact = md(one_line(text)[:240])
        lines.append(f"| {rank} | {md(bucket)} | {len(hits)} | {len(pids)} | {md(example)} | {exact} |")
    if both:
        lines += ["", f"Official Nix fails as well on {sum(len(h) for _, h in both)} selections, which are "
                  "not counted above: " + "; ".join(f"{md(b.split(': ', 1)[1])} ({len(h)})" for b, h in both) + "."]
    if nix_only:
        lines += ["", f"Official Nix failed to realize {sum(len(h) for _, h in nix_only)} selections where the "
                  "native side had no failure (it may not have realized them), also not counted above: "
                  + "; ".join(f"{md(b)} ({len(h)})" for b, h in nix_only) + "."]
    if harness_causes:
        lines += ["", f"Official Nix could not be run fairly on {sum(harness_causes.values())} realized "
                  "selections, a fault of this harness rather than of Nix, so they count neither as Nix "
                  "failing nor among those it tried: " + "; ".join(
                      f"{md(cause)} ({n})" for cause, n in harness_causes.most_common()) + "."]
    ledger, cases, problems = update_regressions(ctx, compared, ids, record=record)
    lines += ["", "## Regression cases", "",
              "Every derivation mismatch, recorded in [regressions.tsv](regressions.tsv). "
              "`report` fails when a fixed case mismatches again.", ""]
    if cases:
        lines += ["| Project | Selection | Status | First differing derivation | Differing / only native / only Nix |",
                  "|---|---|---|---|---|"]
        for pid, selection, status, first, diff in cases:
            counts = f"{diff.get('differing_count', 0)} / {diff.get('only_native_count', 0)} / " \
                     f"{diff.get('only_nix_count', 0)}" if diff else "–"
            lines.append(f"| {ctx.slug(pid)} | `{selection.command()}` | {status} | `{first}` | {counts} |")
    else:
        lines.append("None: every selection both sides evaluate has identical derivations.")
    lines += ["", "## Projects", "",
              "Eval: selections that evaluate, native/Nix. Match: identical `.drv` closures. Works: realized "
              "selections whose build, app or shell worked with its smoke command, native/Nix. Times are "
              "medians over selections both sides realized, in seconds; peak memory and disk in MiB. "
              "Hits/builds count cache hits and local builds in the cold run.", "",
              "| # | Project | Eco | Style | Sel | Eval N/X | Match | Works N/X | Cold N/X | Warm N/X "
              "| Peak N/X | Disk N/X | Hits/builds N | Hits/builds X | First stop |",
              "|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|"]
    for pid, fields, p, nmet, xmet, stops in projects:
        def pair(key):
            return f"{fmt(median(m[key] for m in nmet))}/{fmt(median(m[key] for m in xmet))}"

        def hb(metrics):
            if not metrics:
                return "–"
            return f"{sum(m.get('cached') or 0 for m in metrics)}/{sum(m.get('builds') or 0 for m in metrics)}"
        stop = collections.Counter(stops).most_common(1)[0][0] if stops else ""
        lines.append(
            f"| {pid} | {fields[1]} | {fields[3]} | {fields[4]} | {p['selections']} | "
            f"{p['native_eval']}/{p['nix_eval']} | {p['match']}/{p['present']} | "
            f"{p['native_works']}/{p['nix_works']} of {p['realize']} | {pair('cold')} | {pair('warm')} | "
            f"{pair('peak')} | {pair('disk')} | {hb(nmet)} | {hb(xmet)} | {md(stop[:80])} |")
    lines += rerun_section(ctx, ids)
    output.write_text("\n".join(lines))
    write_details(ctx, selection_rows, ranked)
    print(f"wrote {output}", file=sys.stderr)
    if problems:
        sys.exit("regressed: " + "; ".join(problems))


def rerun_section(ctx, ids):
    run = 'python3 -I $tool/scoreboard.py "$data" "$bin"'
    cold = "" if ctx.nix_cold == COLD_MODES[0] else f" --nix-cold {ctx.nix_cold}"
    if not ctx.system.endswith("darwin"):
        return ["", "## Rerun", "", "See README.md, \"Scoreboard\". In short, on Linux x86-64:", "", "```sh",
                "set -e",
                'bin=$(bash $tool/prepare.sh "$data")',
                f"{run} enumerate --jobs 8",
                f"{run} compare --jobs 8",
                "# --redo: realizations from another build of the tool are not kept.",
                f"{run} native --redo --jobs 8",
                f"{run} nix{cold} --jobs 8",
                f"{run} check",
                f"{run} report{cold} --record --revision $(git rev-parse --short HEAD) --output $tool/SCOREBOARD.md",
                "```", ""]
    only = " ".join(ids)
    flags = f"--system {ctx.system} --only {only}"
    return ["", "## Rerun", "",
            "See README.md, \"Scoreboard\". Official Nix evaluates the Darwin outputs on Linux x86-64:", "",
            "```sh",
            "set -e",
            'bin=$(bash $tool/prepare.sh "$data")',
            f"{run} enumerate {flags} --jobs 8", f"{run} compare {flags} --jobs 8", "```", "",
            "Then copy `cohort.tsv`, `git/` (keeping its symbolic links), `nars/`, `fetch/` and "
            "`scoreboard-aarch64-darwin/` from the data directory to the Mac, and there build the tool "
            "and run:", "",
            "```sh",
            "set -e",
            'bin=$(bash $tool/build.sh)',
            f"{run} compare --recorded-nix {flags} --jobs 1",
            f"{run} native --redo {flags} --jobs 1", f"{run} check {flags}",
            f"{run} report {flags} --revision $(git rev-parse --short HEAD) \\",
            "  --title 'Real-project scoreboard: aarch64-darwin subset' --output $tool/SCOREBOARD-darwin.md",
            "```", ""]


def report_header(ctx, totals, checks, projects, buckets, timed=(), coverage=None):
    host = checks.get("host", {})
    project_checks = checks.get("projects", {})
    unchanged = sum(1 for r in project_checks.values() if r.get("status") == "ok")
    t = totals
    present = t["present"] or 1
    darwin = ctx.system.endswith("darwin")
    lines = [
        f"Generated {time.strftime('%Y-%m-%d')} on {platform.system().lower()}-{platform.machine()} for "
        f"`{ctx.system}`: {projects} projects, {t['selections']} selections from "
        f"[selections.tsv](selections.tsv), official Nix 2.36.0"
        + (" (evaluated on Linux)" if darwin else "")
        + (f", mise-pkg at {ctx.revision}" if ctx.revision else "") + ". Bulk results stay in the data directory.", "",
        "| Measure | Native | Nix |", "|---|---|---|",
        f"| Selections that evaluate (of {t['present']} Nix has) | {t['native_eval']} | {t['nix_eval']} |",
        f"| Identical `.drv` closures | {t['match']} ({100 * t['match'] // present}%) | – |",
        f"| Identical output paths | {t['outputs_match']} | – |",
        f"| Derivation mismatches | {t['mismatch']} | – |",
        f"| Realized selections that work, smoke included (of {t['realize']}) | {t['native_works']} | "
        + (f"{t['nix_works']} (tried {t['nix_tried']}"
           + (f"; {t['nix_harness']} harness failures not counted" if t["nix_harness"] else "") + ") |"
           if not darwin else "not run: no Nix on macOS (see below) |"),
        "| Warm offline runs with no network or host program use | "
        + (f"{t['audit_ok']} of {t['audited']} audited | network blocked by namespace |" if not darwin else
           "not audited: no strace on macOS | – |"),
        "| Audited runs that executed a host Nix binary | "
        + (f"{t['nix_execs']} of {t['audited']} | – |" if not darwin else "not audited | – |"),
        *timing_rows(timed, coverage, darwin),
        "| Checkouts unchanged at the final check | "
        + (f"{unchanged} of {len(project_checks)} | – |" if project_checks else "not checked | – |"),
        "| Host has a Nix binary | " + host_nix(host) + " | – |",
    ]
    if darwin:
        lines += ["", "There is no official Nix side on macOS. Nix needs `/nix`, which a rootless account "
                  "cannot create, and this harness never installs Nix on a host. So Nix's column covers only "
                  "evaluation, done on Linux for the Darwin outputs: nothing is built, run or timed with Nix "
                  "on macOS, and the native results here have no Nix baseline to compare with."]
    lines += ["", "Bucket counts by stage:", ""]
    by_stage = collections.Counter()
    for bucket, hits in buckets.items():
        by_stage[bucket.split(":", 1)[0]] += len(hits)
    lines += [f"- {stage}: {count}" for stage, count in by_stage.most_common()]
    return lines


def host_nix(host):
    if not host:
        return "not checked"
    if "nix_binary" not in host:
        # Checked before binaries were looked for: `/nix` or `nix` on PATH.
        return "yes" if host.get("nix_dir") or host.get("nix_on_path") else "no"
    if host["nix_binary"]:
        return "yes: " + ", ".join(f"`{path}`" for path in host["nix_binary"])
    if host.get("mise_pkg_store"):
        return "no (`/nix` is a mise-pkg store)"
    return "no" + (" (`/nix` exists)" if host.get("nix_dir") else "")


def timing_rows(timed, coverage=None, no_nix=False):
    """Medians over the selections both sides realized: cold and warm
    seconds, and the share of native cold time spent in the plan step,
    which probes the cache and installs every substitute (reads, verifies
    and unpacks its NAR) before any build starts. Then how small that
    sample is, each side's own medians, and the timeouts left out."""
    coverage = coverage or {}
    rows = []
    if timed:
        native, nix = [n for n, _ in timed], [x for _, x in timed]
        shares = [n["planning"] / n["cold"] for n in native if n.get("planning") and n.get("cold")]
        share = statistics.median(shares) if shares else None
        rows += [
            f"| Median cold seconds, over the {len(timed)} selections both sides realized with comparable "
            f"times (a shell's include its smoke command on both sides) | "
            f"{fmt(median(n['cold'] for n in native))} | {fmt(median(x['cold'] for x in nix))} |",
            f"| Median warm seconds, same selections | {fmt(median(n.get('warm') for n in native))} | "
            f"{fmt(median(x.get('warm') for x in nix))} |",
            f"| Median share of native cold time spent substituting (the plan step) | "
            f"{'–' if share is None else f'{round(100 * share)}%'} | – |",
        ]
    if not coverage:
        return rows
    own_native, own_nix = coverage.get("native", []), coverage.get("nix", [])
    out = coverage.get("timed_out", [])

    def count(side):
        phases = collections.Counter(f"{phase} ({limit_text(limit)})" for _, _, s, phase, limit in out if s == side)
        return ", ".join(f"{n} {phase}" for phase, n in sorted(phases.items())) or "none"

    def nix(cell):
        return "–" if no_nix else cell
    if not no_nix:
        rows.append(f"| Selections with comparable times on both sides (the sample above), of "
                    f"{coverage['realize']} realized and {coverage['selections']} listed | {len(timed)} | – |")
    rows += [
        f"| Selections each side realized with times | {len(own_native)} | {nix(len(own_nix))} |",
        f"| Median cold seconds over each side's own timed selections | "
        f"{fmt(median(n['cold'] for n in own_native))} | {nix(fmt(median(x['cold'] for x in own_nix)))} |",
        f"| Timeouts, left out of every median (listed below) | {count('native')} | {nix(count('nix'))} |",
    ]
    return rows


def timeout_section(ctx, timed_out):
    if not timed_out:
        return []
    lines = ["", "## Timeouts", "",
             "Phases that ran out of time. A selection a timeout stopped has no time, so the medians above "
             "leave it out. The Nix prime phases serve a whole project and are listed once for it; a prime "
             "fetch that ran out of time can still leave a cold time.", "",
             "| Project | Selection | Side | Phase | Limit |", "|---|---|---|---|---|"]
    for pid, selection, side, phase, limit in timed_out:
        shown = f"`{selection.command()}`" if selection else "whole project"
        lines.append(f"| {ctx.slug(pid)} | {shown} | {side} | {phase} | {limit_text(limit)} |")
    return lines


def write_details(ctx, selection_rows, ranked):
    """Per-selection results as TSV, beside the bulk results."""
    path = ctx.results / "selections.tsv"
    lines = ["id\tproject\tcommand\tverdict\tstop\tnative_cold\tnix_cold\tnative_warm\tnix_warm\terror"]
    for pid, selection, res, stop, nm, xm in selection_rows:
        lines.append("\t".join([
            pid, ctx.slug(pid), selection.command(), str(res.get("verdict", res.get("stage", ""))),
            stop[0] if stop else "", fmt(nm.get("cold")), fmt(xm.get("cold")), fmt(nm.get("warm")),
            fmt(xm.get("warm")), one_line(stop[1])[:500] if stop else ""]))
    path.write_text("\n".join(lines) + "\n")
    buckets = {bucket: [{"id": p, "command": s.command(), "error": t} for p, s, t in hits] for bucket, hits in ranked}
    (ctx.results / "buckets.json").write_text(json.dumps(buckets, indent=1))


def regressions(ctx, compared, ids, path=None):
    """Every derivation mismatch as a regression case. `regressions.tsv`
    records each one found (id, kind, fragment, status, first differing
    derivation): `open` until it matches, then `fixed` for good, so a
    mismatch again is a regression every time. Cases this run did not
    observe (outside `--only`, or not compared) stay as recorded. Returns
    (the updated ledger, rows for the report, problems)."""
    path = path or (HERE / "regressions.tsv")
    recorded = {}
    if path.exists():
        for line in path.read_text().splitlines():
            if line.strip() and not line.startswith("#"):
                pid, kind, fragment, status, *rest = line.split("\t")
                recorded[(pid, kind, "" if fragment == "-" else fragment)] = (status, rest[0] if rest else "")
    ledger, rows, problems = dict(recorded), [], []
    for pid in ids:
        for selection in ctx.selections.get(pid, []):
            row = compared.get(selection.key)
            key = (pid, selection.kind, selection.fragment)
            status, first = recorded.get(key, (None, ""))
            if row is None:
                continue
            if row["verdict"] == "mismatch":
                diff = row.get("diff", {})
                first = (diff.get("differing") or diff.get("only_native") or diff.get("only_nix") or ["program"])[0]
                rows.append((pid, selection, "open" if status != "fixed" else "regressed", first, diff))
                ledger[key] = ("fixed" if status == "fixed" else "open", first)
                if status == "fixed":
                    problems.append(f"{pid} {selection.command()} matched before and mismatches again")
            elif status in ("open", "fixed") and row["verdict"] == "match":
                rows.append((pid, selection, "fixed", first, {}))
                ledger[key] = ("fixed", first)
    return ledger, rows, problems


HOME_DIR = re.compile(r"(?:/home|/Users)/[^/\s'\"`:]+")


def one_line(text):
    """One line, with any home directory written as `~` so a committed
    report names no account."""
    return HOME_DIR.sub("~", " ".join((text or "").split()))


def md(text):
    return (text or "").replace("|", "\\|").replace("\n", " ")


# --- main --------------------------------------------------------------------


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("data", type=Path)
    parser.add_argument("binary", type=Path)
    parser.add_argument("stage", choices=["enumerate", "select", "compare", "native", "nix", "check", "report"])
    parser.add_argument("--only", nargs="*", help="project ids")
    parser.add_argument("--jobs", type=int, default=4)
    parser.add_argument("--system", default="x86_64-linux")
    parser.add_argument("--results", help="results directory inside the data directory")
    parser.add_argument("--selections", type=Path, default=HERE / "selections.tsv")
    parser.add_argument("--recorded-nix", action="store_true",
                        help="compare: native side only, against official rows already recorded")
    parser.add_argument("--output", type=Path, help="select: draft file; report: Markdown file")
    parser.add_argument("--title", default="Real-project scoreboard")
    parser.add_argument("--revision", help="report: the mise-pkg commit the native side was built from")
    parser.add_argument("--redo", action="store_true",
                        help="native, nix: realize selections that already have results again")
    parser.add_argument("--nix-cold", choices=COLD_MODES, default=COLD_MODES[0],
                        help="nix: substitute the cold run from a signed binary cache of compressed NARs "
                             "(default), or from the unpacked, trusted prime store as before")
    parser.add_argument("--record", action="store_true",
                        help="report: write every mismatch to regressions.tsv")
    args = parser.parse_args()
    if not shutil.which("ps"):
        sys.exit("ps is required to stop each command's process groups")
    for sig in (h.signal.SIGTERM, h.signal.SIGHUP):
        h.signal.signal(sig, h.interrupt)
    install_binary(args.data.resolve(), args.binary)
    ctx = Context(args)
    if not h.DARWIN and args.stage in ("enumerate", "compare", "nix") and not args.recorded_nix:
        # Unpack Nix and its registration once, before workers race to.
        h.Nix(ctx.data, ctx.system, ifd=True)
    ids = [pid for pid in ctx.cohort if not args.only or pid in args.only]
    if args.stage == "enumerate":
        stage_enumerate(ctx, ids)
    elif args.stage == "select":
        stage_select(ctx, ids, args.output or (ctx.results / "selections.draft.tsv"))
    elif args.stage == "compare":
        stage_compare(ctx, ids, args.recorded_nix)
    elif args.stage == "native":
        stage_native(ctx, ids)
    elif args.stage == "nix":
        stage_nix(ctx, ids)
    elif args.stage == "check":
        stage_check(ctx, ids)
    else:
        stage_report(ctx, ids, args.output or (ctx.results / "SCOREBOARD.md"), args.title, args.record)


if __name__ == "__main__":
    main()
