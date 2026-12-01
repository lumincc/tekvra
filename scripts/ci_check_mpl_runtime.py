#!/usr/bin/env python3
"""Fail when an MPL-2.0 crate other than the declared one reaches a shipped binary's runtime graph.

`cargo-deny` evaluates the whole lockfile and cannot express "licensed but not linked", so the
MPL-2.0 policy in `deny.toml` (named exceptions) is enforced at the binary level here: the
runtime dependency closure of each shipped binary crate is computed with
``cargo tree -e no-dev,no-build,no-proc-macro`` (build scripts and proc-macros are host-side
artifacts that never link into the target), each entry carries its license expression through
the tree's ``{l}`` format, and any MPL-2.0 crate outside the allowlist fails the check.

Licenses are read from the tree itself rather than `cargo metadata`, because metadata only
lists packages reachable under the requested features — an optional dependency graph (the
desktop crate's `shell` feature) would otherwise make the check pass vacuously.

Usage:
    python3 scripts/ci_check_mpl_runtime.py [--crates CRATE ...] [--features FEATURES]
        [--allow CRATE ...] [--manifest-path PATH]

Exit codes: 0 policy holds, 1 an undeclared MPL-2.0 crate is linked, 2 cargo failed.
Standard library only.
"""

from __future__ import annotations

import argparse
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
# Every binary crate that ships to users, mapped to the features it ships with. The desktop
# shell is only a binary with its `shell` feature; the CLI and ACP servers ship default.
SHIPPED: dict[str, str | None] = {
    "tekvra-cli": None,
    "tekvra-acp": None,
    "tekvra-desktop": "shell",
}
DEFAULT_CRATES = list(SHIPPED)
# The single MPL-2.0 crate the policy lets into a runtime graph (dependency of `dirs-sys`).
DEFAULT_ALLOW = ["option-ext"]
POLICY_LICENSE = "MPL-2.0"
TREE_EDGES = "no-dev,no-build,no-proc-macro"


def cargo(args: list[str], manifest: str | None) -> str:
    command = ["cargo", *args, "--locked"]
    if manifest:
        command += ["--manifest-path", manifest]
    result = subprocess.run(command, cwd=ROOT, capture_output=True, text=True)
    if result.returncode != 0:
        sys.stderr.write(result.stderr)
        sys.exit(2)
    return result.stdout


def runtime_licenses(crate: str, features: str | None, manifest: str | None) -> dict[str, str]:
    """Maps every crate in `crate`'s runtime graph to its license expression (may be empty)."""
    args = ["tree", "-e", TREE_EDGES, "--prefix", "none", "--format", "{p}|{l}", "-p", crate]
    if features:
        args += ["--features", features]
    licenses: dict[str, str] = {}
    for line in cargo(args, manifest).splitlines():
        head, _, license_expr = line.partition("|")
        parts = head.split()
        if parts:
            licenses[parts[0]] = license_expr.strip()
    return licenses


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--crates", nargs="+", default=DEFAULT_CRATES, choices=list(SHIPPED))
    parser.add_argument(
        "--features",
        help="override the per-crate shipped features for every selected crate",
    )
    parser.add_argument("--allow", nargs="*", default=DEFAULT_ALLOW)
    parser.add_argument("--manifest-path", help="workspace to inspect (default: this repository)")
    args = parser.parse_args()

    allow = set(args.allow)
    violations: list[tuple[str, list[str]]] = []
    declared_seen: set[str] = set()
    for crate in args.crates:
        features = args.features if args.features is not None else SHIPPED.get(crate)
        graph = runtime_licenses(crate, features, args.manifest_path)
        mpl = {name for name, expr in graph.items() if POLICY_LICENSE in expr}
        undeclared = sorted(mpl - allow)
        declared_seen |= mpl & allow
        print(f"{crate}: runtime {POLICY_LICENSE} crates = {sorted(mpl) or 'none'}")
        if undeclared:
            violations.append((crate, undeclared))

    if violations:
        for crate, undeclared in violations:
            print(f"FAIL: {crate} links {POLICY_LICENSE} crates outside the policy: {undeclared}")
        print("Add a named exception in deny.toml only together with a NOTICE.md entry, and")
        print("extend --allow here only for a crate the policy explicitly declares as linked.")
        return 1
    unused = sorted(allow - declared_seen)
    if unused:
        print(f"note: declared MPL-2.0 crate(s) absent from these graphs: {unused}")
    print(f"ok: every shipped binary links only the declared {POLICY_LICENSE} crate(s) {sorted(allow)}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
