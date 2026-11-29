#!/usr/bin/env python3
"""Run the workspace tests several times and summarize which tests fail how often.

    python3 scripts/flake_watch.py --iterations N [-- extra `cargo test` arguments]

Each iteration runs `cargo test --locked --workspace --no-fail-fast` plus any extra
arguments and collects the `test <name> ... FAILED` lines. The summary is a markdown table
written to `$GITHUB_STEP_SUMMARY` when that variable is set and always printed to stdout.
Exit code is 1 when any iteration failed, else 0. Standard library only.
"""

from __future__ import annotations

import argparse
import os
import re
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ANSI = re.compile(r"\x1b\[[0-9;]*m")
FAILED_TEST = re.compile(r"^test (\S+) \.\.\. FAILED\s*$", re.M)
FAILURE_CONTEXT_LINES = 40


def run_iteration(extra: list[str]) -> tuple[int, set[str], str]:
    proc = subprocess.run(
        ["cargo", "test", "--locked", "--workspace", "--no-fail-fast", *extra],
        cwd=ROOT,
        capture_output=True,
        text=True,
        errors="replace",
    )
    output = ANSI.sub("", proc.stdout + "\n" + proc.stderr)
    return proc.returncode, set(FAILED_TEST.findall(output)), output


def summarize(counts: dict[str, int], failing_iterations: int, iterations: int) -> str:
    lines = [
        f"### Flake watch: {failing_iterations}/{iterations} iterations failed",
        "",
        "| Failed test | Failed iterations |",
        "|---|---|",
    ]
    if counts:
        lines += [f"| `{name}` | {failed}/{iterations} |" for name, failed in sorted(counts.items())]
    elif failing_iterations:
        lines.append(f"| (cargo test failed without a `FAILED` test line) | {failing_iterations}/{iterations} |")
    else:
        lines.append(f"| (none) | 0/{iterations} |")
    return "\n".join(lines)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--iterations", type=int, default=5, help="how many times to run the tests")
    parser.add_argument("cargo_args", nargs="*", help="extra `cargo test` arguments (after `--`)")
    args = parser.parse_args(argv)
    if args.iterations < 1:
        parser.error("--iterations must be at least 1")

    counts: dict[str, int] = {}
    failing_iterations = 0
    for iteration in range(1, args.iterations + 1):
        print(f"==> iteration {iteration}/{args.iterations}", flush=True)
        code, failed, output = run_iteration(args.cargo_args)
        if code != 0:
            failing_iterations += 1
            tail = output.strip().splitlines()[-FAILURE_CONTEXT_LINES:]
            print("\n".join(tail), flush=True)
        for name in failed:
            counts[name] = counts.get(name, 0) + 1

    summary = summarize(counts, failing_iterations, args.iterations)
    print(summary)
    step_summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if step_summary:
        with open(step_summary, "a", encoding="utf-8") as handle:
            handle.write(summary + "\n")
    return 1 if failing_iterations else 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except KeyboardInterrupt:
        sys.exit(130)
