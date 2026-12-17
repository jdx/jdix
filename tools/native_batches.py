"""Plan private native checks and export reviewed rows with passing receipts."""

import argparse
import hashlib
import json
import re
import time
from pathlib import Path

STORE_PATH = re.compile(
    r"/nix/store/([0123456789abcdfghijklmnpqrsvwxyz]{32})-[a-zA-Z0-9+._?=-]{1,211}"
)


def sha(data):
    return hashlib.sha256(data).hexdigest()


def digest(value):
    if not re.fullmatch("[0-9a-f]{64}", value):
        raise ValueError("expected lowercase SHA-256")
    return value


def unique(pairs):
    result = dict(pairs)
    if len(result) != len(pairs):
        raise ValueError("duplicate JSON key")
    return result


def checked(path, expected):
    data = path.read_bytes()
    if sha(data) != expected:
        raise ValueError(f"digest mismatch for {path.name}")
    return json.loads(data, object_pairs_hook=unique)


def candidates(tree, manifest_sha256, system):
    manifest = checked(tree / "manifest.json", manifest_sha256)
    if (
        manifest["format"] != "mise-pkg-candidates-v1"
        or manifest["approved"] is not False
    ):
        raise ValueError("expected unapproved v1 candidates")
    files = manifest["files"]
    objects = checked(tree / "objects.json", files["objects.json"])
    seen = set()
    for name in sorted(files):
        if not name.startswith(f"shards/{system}/"):
            continue
        if not re.fullmatch(r"shards/[^/]+/[0-9a-f]{2}\.json", name):
            raise ValueError("invalid shard path")
        for row in checked(tree / name, files[name]):
            if row["stage"] != "signed_closure":
                continue
            attr, pin = row["attr"], row["resolution"]
            if (
                attr in seen
                or attr != pin["attr"]
                or system != row["system"]
                or system != pin["system"]
                or "flake" not in pin
                or name != f"shards/{system}/{sha(attr.encode())[:2]}.json"
            ):
                raise ValueError("duplicate or inconsistent candidate")
            seen.add(attr)
            paths = row["closure"]["paths"]
            closure = {path: objects[path] for path in paths}
            if pin["store_path"] not in closure or len(paths) != len(closure):
                raise ValueError("invalid closure")
            for obj in closure.values():
                digest(obj["sha256"])
                if not set(obj["references"]) <= closure.keys():
                    raise ValueError("missing reference")
            yield dict(resolution=pin, program=row["program"], closure=closure)


def passes(receipts, now):
    passed, seen = set(), set()
    for receipt in receipts:
        key = digest(receipt["test_sha256"])
        if (
            key in seen
            or type(receipt["passed"]) is not bool
            or type(receipt["expires_at"]) is not int
        ):
            raise ValueError("ambiguous receipt")
        seen.add(key)
        if receipt["passed"] and receipt["expires_at"] > now:
            passed.add(key)
    return passed


def reviewed_records(records, reviews):
    if not isinstance(reviews, list) or not reviews:
        raise ValueError("expected a nonempty list of reviewed rows")
    candidates_by_attr = {record["resolution"]["attr"]: record for record in records}
    selected = {}
    for review in reviews:
        if not isinstance(review, dict) or set(review) != {"resolution", "program"}:
            raise ValueError("expected a reviewed resolution and program")
        pin = review["resolution"]
        if not isinstance(pin, dict) or not isinstance(pin.get("attr"), str):
            raise ValueError("expected a reviewed resolution with an attribute")
        attr = pin["attr"]
        if attr in selected:
            raise ValueError(f"duplicate reviewed attribute: {attr}")
        candidate = candidates_by_attr.get(attr)
        if (
            candidate is None
            or pin != candidate["resolution"]
            or review["program"] != candidate["program"]
        ):
            raise ValueError(f"reviewed row does not match a complete candidate: {attr}")
        selected[attr] = candidate
    return [selected[attr] for attr in sorted(selected)]


def test_context(policy, installer):
    return dict(
        format="native-check-v1",
        policy_sha256=digest(policy),
        installer_sha256=digest(installer),
    )


def test_key(context, record):
    identity = json.dumps(dict(context, **record), sort_keys=True, allow_nan=False)
    return sha(identity.encode())


def plan(records, policy, installer, passed, limit):
    if limit < 1:
        raise ValueError("batch size must be positive")
    context = test_context(policy, installer)
    pending = []
    for record in records:
        key = test_key(context, record)
        if key not in passed:
            pending.append(dict(test_sha256=key, **record))
    pending.sort(key=lambda item: item["resolution"]["attr"])
    return dict(
        context, batches=[pending[i : i + limit] for i in range(0, len(pending), limit)]
    )


def export_reviewed(records, policy, installer, passed, cache):
    context = test_context(policy, installer)
    missing = [
        record["resolution"]["attr"]
        for record in records
        if test_key(context, record) not in passed
    ]
    if missing:
        raise ValueError(f"missing current native pass: {', '.join(missing)}")
    captured = {}
    for record in records:
        for path, obj in record["closure"].items():
            store_path = STORE_PATH.fullmatch(path)
            if store_path is None:
                raise ValueError(f"invalid closure path: {path}")
            key = store_path[1]
            if key not in captured:
                captured[key] = sha((cache / f"{key}.narinfo").read_bytes())
            if captured[key] != obj["sha256"]:
                raise ValueError(f"serving cache metadata changed: {path}")
    return [record["resolution"] for record in records]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tree", type=Path)
    parser.add_argument("manifest_sha256")
    parser.add_argument("system", choices=["x86_64-linux", "aarch64-darwin"])
    parser.add_argument("policy_sha256")
    parser.add_argument("installer_sha256")
    action = parser.add_mutually_exclusive_group(required=True)
    action.add_argument("--size", type=int, help="maximum checks per batch")
    action.add_argument(
        "--export-reviewed", action="store_true", help="emit reviewed resolutions"
    )
    parser.add_argument("--reviewed", nargs=2, metavar=("ROWS", "SHA256"))
    parser.add_argument("--trusted", nargs=2, metavar=("RECEIPTS", "SHA256"))
    parser.add_argument("--serving-cache", type=Path, help="independent serving-cache capture")
    args = parser.parse_args()
    if args.export_reviewed and not (
        args.reviewed and args.trusted and args.serving_cache
    ):
        parser.error("--export-reviewed requires --reviewed, --trusted and --serving-cache")
    if args.serving_cache and not args.export_reviewed:
        parser.error("--serving-cache requires --export-reviewed")

    try:
        result = run(args)
    except (KeyError, OSError, TypeError, ValueError) as error:
        parser.exit(1, f"{parser.prog}: {error}\n")
    print(json.dumps(result, sort_keys=True))


def run(args):
    records = candidates(args.tree, args.manifest_sha256, args.system)
    if args.reviewed:
        path, expected = args.reviewed
        records = reviewed_records(records, checked(Path(path), expected))
    passed = set()
    if args.trusted:
        path, expected = args.trusted
        passed = passes(checked(Path(path), expected), int(time.time()))
    if args.export_reviewed:
        return export_reviewed(
            records, args.policy_sha256, args.installer_sha256, passed, args.serving_cache
        )
    result = plan(records, args.policy_sha256, args.installer_sha256, passed, args.size)
    result.update(system=args.system, manifest_sha256=args.manifest_sha256)
    return result


if __name__ == "__main__":
    main()
