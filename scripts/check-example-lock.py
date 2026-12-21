#!/usr/bin/env python3
"""Fails if a seeded example lock pins a package the workspace lock does not.

smoke:rust copies the workspace's Cargo.lock into examples/rust, then lets
`cargo update --workspace` add the example's own package and drop what it does
not use. Packages already in the lock keep their versions. Anything else cargo
had to add was resolved fresh from the registry (or a git source), outside the
lock that the dependency gate checks. This script fails the job when that
happens, so the example only ever builds versions the workspace pins.

Path packages carry no source and are skipped: they are the example itself and
the workspace crates that [patch.crates-io] points at the unpacked tarballs.

Usage: check-example-lock.py <seeded Cargo.lock> <workspace Cargo.lock>
"""

import sys
import tomllib


def packages(path):
    with open(path, "rb") as f:
        return tomllib.load(f).get("package", [])


def main(seeded_path, root_path):
    pinned = {(p["name"], p["version"], p.get("source")) for p in packages(root_path)}
    sourced = [p for p in packages(seeded_path) if "source" in p]
    extra = sorted(
        f"{p['name']} {p['version']} ({p['source']})"
        for p in sourced
        if (p["name"], p["version"], p["source"]) not in pinned
    )
    if extra:
        print(
            f"{seeded_path} has {len(extra)} package(s) that {root_path} does not pin:",
            file=sys.stderr,
        )
        for line in extra:
            print(f"  {line}", file=sys.stderr)
        print(
            "The example needs a package, or a version of one, that the workspace lock "
            "does not have. Either relax the example's requirement, or add or raise the "
            "dependency in the workspace so Cargo.lock pins it, and commit the lock.",
            file=sys.stderr,
        )
        return 1
    print(
        f"{seeded_path}: all {len(sourced)} registry and git packages are pinned by {root_path}"
    )
    return 0


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit(__doc__.strip().splitlines()[-1])
    sys.exit(main(sys.argv[1], sys.argv[2]))
