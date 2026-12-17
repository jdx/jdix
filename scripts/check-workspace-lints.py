"""Fail when a workspace package does not inherit [workspace.lints].

Cargo includes every crate under crates/ automatically, but a new manifest
only applies the shared lints when it opts in with `[lints] workspace = true`.
"""

import glob
import sys
import tomllib


def main() -> int:
    manifests = ["Cargo.toml", *sorted(glob.glob("crates/*/Cargo.toml"))]
    missing = []
    for path in manifests:
        with open(path, "rb") as file:
            manifest = tomllib.load(file)
        if manifest.get("lints", {}).get("workspace") is not True:
            missing.append(path)
    for path in missing:
        print(f"{path}: add `[lints] workspace = true`", file=sys.stderr)
    return 1 if missing else 0


if __name__ == "__main__":
    sys.exit(main())
