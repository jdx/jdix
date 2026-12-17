"""Schedule private candidate checks offline. Never grants approval."""

import argparse
import hashlib
import json
import re
from pathlib import Path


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


def plan(records, policy, installer, passed, limit):
    if limit < 1:
        raise ValueError("batch size must be positive")
    context = dict(
        format="native-check-v1",
        policy_sha256=digest(policy),
        installer_sha256=digest(installer),
    )
    pending = []
    for record in records:
        identity = json.dumps(dict(context, **record), sort_keys=True, allow_nan=False)
        key = sha(identity.encode())
        if key not in passed:
            pending.append(dict(test_sha256=key, **record))
    pending.sort(key=lambda item: item["resolution"]["attr"])
    return dict(
        context, batches=[pending[i : i + limit] for i in range(0, len(pending), limit)]
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tree", type=Path)
    parser.add_argument("manifest_sha256")
    parser.add_argument("system", choices=["x86_64-linux", "aarch64-darwin"])
    parser.add_argument("policy_sha256")
    parser.add_argument("installer_sha256")
    parser.add_argument("--size", type=int, required=True)
    parser.add_argument("--trusted", nargs=2, metavar=("RECEIPTS", "SHA256"))
    args = parser.parse_args()
    passed = set()
    if args.trusted:
        import time

        path, expected = args.trusted
        passed = passes(checked(Path(path), expected), int(time.time()))
    records = candidates(args.tree, args.manifest_sha256, args.system)
    result = plan(records, args.policy_sha256, args.installer_sha256, passed, args.size)
    result.update(system=args.system, manifest_sha256=args.manifest_sha256)
    print(json.dumps(result, sort_keys=True))


if __name__ == "__main__":
    main()
