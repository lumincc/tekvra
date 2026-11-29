#!/usr/bin/env python3
"""Run the real-implementation contract suites (rust-analyzer, MCP, OTLP collector).

    python3 scripts/contract_tests.py --all
    python3 scripts/contract_tests.py --only <substring>
    python3 scripts/contract_tests.py --check
    python3 scripts/contract_tests.py --versions

Suites are discovered by the glob `crates/*/tests/*contract*_spec.rs` and run with
`--ignored --test-threads=1` and `TEKVRA_CONTRACT_TESTS=1`, so the ordinary
`cargo test --workspace` path never needs a real implementation. A suite whose tool is
missing prints one `contract: skipping ...` line per skipped test and still exits 0;
`--all` fails only when no test executed across every suite. Standard library only.

Exit codes: 0 passed, 1 a suite failed or `--all` executed nothing, 2 usage.
"""

from __future__ import annotations

import argparse
import os
import re
import shutil
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

OTELCOL_VERSION = "0.166.0"
OTELCOL_ASSET = f"otelcol-contrib_{OTELCOL_VERSION}_linux_amd64.tar.gz"
OTELCOL_SHA256_LINUX_X64 = (
    "928cb39c115d428c53211818b7e33cd8b26810b8896dc74e0bd13b8d1457c391"
)
OTELCOL_URL = (
    "https://github.com/open-telemetry/opentelemetry-collector-releases/"
    f"releases/download/v{OTELCOL_VERSION}/{OTELCOL_ASSET}"
)

SERVER_EVERYTHING_FILE = (
    ROOT / "crates" / "tekvra-core" / "tests" / "contract_support" / "mcp_everything.rs"
)
SERVER_EVERYTHING_PIN = re.compile(
    r"\bSERVER_EVERYTHING_VERSION\b[^=\n]*=\s*\"([^\"]+)\""
)

TOOLS = ("rust-analyzer", "node", "npx", "otelcol-contrib")
SKIP_PREFIX = "contract: skipping "
PASSED = re.compile(r"^test result: ok\. (\d+) passed")


def suite_paths() -> list[Path]:
    return sorted(ROOT.glob("crates/*/tests/*contract*_spec.rs"))


def probe_version(executable: str) -> str:
    try:
        completed = subprocess.run(
            [executable, "--version"],
            capture_output=True,
            text=True,
            errors="replace",
            timeout=15,
            check=False,
        )
    except (OSError, subprocess.TimeoutExpired):
        return "unknown"
    for stream in (completed.stdout, completed.stderr):
        for line in stream.splitlines():
            if line.strip():
                return line.strip()
    return "unknown"


def server_everything_version() -> str:
    try:
        text = SERVER_EVERYTHING_FILE.read_text(encoding="utf-8")
    except OSError:
        return "unknown"
    match = SERVER_EVERYTHING_PIN.search(text)
    return match.group(1) if match else "unknown"


def print_versions() -> None:
    print(f"otelcol-contrib: {OTELCOL_VERSION}")
    print(f"otelcol-contrib asset: {OTELCOL_ASSET}")
    print(f"otelcol-contrib sha256: {OTELCOL_SHA256_LINUX_X64}")
    print(f"otelcol-contrib url: {OTELCOL_URL}")
    print(f"server-everything: {server_everything_version()}")


def print_check() -> None:
    for tool in TOOLS:
        path = shutil.which(tool)
        if path is None:
            print(f"{tool}: missing")
        else:
            print(f"{tool}: {path} ({probe_version(path)})")
    print(
        f"collector pin: otelcol-contrib {OTELCOL_VERSION} linux/amd64 "
        f"{OTELCOL_SHA256_LINUX_X64} {OTELCOL_URL}"
    )


def run_suite(suite: Path) -> tuple[int, int, int]:
    """Run one contract binary, streaming output. Returns (exit code, executed, skipped)."""
    package = suite.parent.parent.name
    binary = suite.stem
    command = [
        "cargo",
        "test",
        "--locked",
        "-p",
        package,
        "--test",
        binary,
        "--",
        "--ignored",
        "--test-threads=1",
        "--nocapture",
    ]
    env = dict(os.environ, TEKVRA_CONTRACT_TESTS="1")
    print(f"contract: running {binary} ({package})", flush=True)
    started = time.monotonic()
    skipped = 0
    passed = 0
    with subprocess.Popen(
        command,
        cwd=ROOT,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        errors="replace",
        bufsize=1,
    ) as child:
        assert child.stdout is not None
        for line in child.stdout:
            print(line, end="", flush=True)
            stripped = line.strip()
            if SKIP_PREFIX in stripped:
                skipped += 1
            match = PASSED.match(stripped)
            if match:
                passed = max(passed, int(match.group(1)))
        code = child.wait()
    executed = passed - skipped
    duration = time.monotonic() - started
    print(
        f"contract: {binary}: {executed} executed, {skipped} skipped ({duration:.1f}s)",
        flush=True,
    )
    return code, executed, skipped


def run_suites(suites: list[Path], require_coverage: bool) -> int:
    total_executed = 0
    for suite in suites:
        code, executed, _ = run_suite(suite)
        if code != 0:
            print(f"contract: {suite.stem} failed (exit {code})", file=sys.stderr)
            return 1
        total_executed += executed
    if total_executed == 0:
        print("contract: no coverage", file=sys.stderr)
        return 1 if require_coverage else 0
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Run the real-implementation contract suites.",
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    modes = parser.add_mutually_exclusive_group(required=True)
    modes.add_argument(
        "--all",
        action="store_true",
        help="run every contract suite (CI); fail when nothing executed",
    )
    modes.add_argument(
        "--only",
        metavar="SUBSTRING",
        help="run suites whose binary name contains SUBSTRING",
    )
    modes.add_argument(
        "--check",
        action="store_true",
        help="print each required tool's path and version, or 'missing'",
    )
    modes.add_argument(
        "--versions",
        action="store_true",
        help="print the pinned collector and everything-server versions",
    )
    options = parser.parse_args(argv)

    if options.check:
        print_check()
        return 0
    if options.versions:
        print_versions()
        return 0

    suites = suite_paths()
    if options.only is not None:
        needle = options.only.lower()
        suites = [suite for suite in suites if needle in suite.stem.lower()]
        if not suites:
            print(
                f"error: no contract suite matches `{options.only}`",
                file=sys.stderr,
            )
            return 2
        return run_suites(suites, require_coverage=False)

    if not suites:
        print("contract: no coverage", file=sys.stderr)
        return 1
    return run_suites(suites, require_coverage=True)


if __name__ == "__main__":
    raise SystemExit(main())
