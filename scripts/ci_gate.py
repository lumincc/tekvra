#!/usr/bin/env python3
"""Local CI gates, probe-branch gating, and run watching for the tekvra `CI` workflow.

    python3 scripts/ci_gate.py local [--fast]
    python3 scripts/ci_gate.py probe [--push-main] [--keep] [--name NAME]
    python3 scripts/ci_gate.py watch --sha SHA [--event EVENT] [--branch BRANCH]

`local` runs the gates that can run on this machine in CI order. `probe` pushes HEAD to
`ci/probe/<name>` so the full gate, including Windows, runs before `main` moves; a second
probe of the same name supersedes the first. `watch` waits for the run of an
already-pushed commit. Red runs print their failed jobs, failed steps, failing tests, and
compiler errors. Standard library only.

Exit codes: 0 gate passed, 1 gate failed, 2 usage or transport error.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from typing import Any

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
WORKFLOW_NAME = "CI"
API = "https://api.github.com"
POLL_SECONDS = 15
APPEAR_TIMEOUT_SECONDS = 180
ANSI = re.compile(r"\x1b\[[0-9;]*m")
LOG_TIMESTAMP = re.compile(r"^\d{4}-\d{2}-\d{2}T[\d:.]+Z ?", re.M)
FAILED_TEST = re.compile(r"^test (\S+) \.\.\. FAILED\s*$", re.M)
ERROR_LINE = re.compile(r"^(error(?:\[E\d+\])?: .*)$", re.M)
MAX_ERROR_LINES = 8
PROBE_PREFIX = "ci/probe/"

LOCAL_GATES: list[tuple[str, list[str]]] = [
    ("format", ["cargo", "fmt", "--all", "--", "--check"]),
    (
        "packaging",
        [sys.executable, os.path.join(ROOT, "scripts", "ci_verify_packaging.py"), "--check-workflows"],
    ),
    ("clippy", ["cargo", "clippy", "--locked", "--workspace", "--all-targets", "--", "-D", "warnings"]),
    ("test", ["cargo", "test", "--locked", "--workspace", "--no-fail-fast"]),
    ("deny", ["cargo", "deny", "--offline", "--locked", "check", "licenses", "bans", "sources"]),
    # deny.toml admits named MPL-2.0 crates; the runtime graph may carry only option-ext.
    ("mpl-runtime", [sys.executable, os.path.join(ROOT, "scripts", "ci_check_mpl_runtime.py")]),
]


def fail(message: str, code: int = 2) -> int:
    print(f"error: {message}", file=sys.stderr)
    return code


def git(*args: str, check: bool = True) -> str:
    proc = subprocess.run(["git", *args], cwd=ROOT, capture_output=True, text=True)
    if check and proc.returncode != 0:
        raise RuntimeError(f"git {' '.join(args)} failed: {proc.stderr.strip()}")
    return proc.stdout.strip()


# --- GitHub API -----------------------------------------------------------------------------


def github_token() -> str:
    for name in ("GITHUB_TOKEN", "GH_TOKEN"):
        if os.environ.get(name):
            return os.environ[name]
    env = {**os.environ, "GIT_TERMINAL_PROMPT": "0", "GIT_ASKPASS": "true"}
    proc = subprocess.run(
        ["git", "credential", "fill"],
        input="protocol=https\nhost=github.com\n\n",
        capture_output=True,
        text=True,
        env=env,
        cwd=ROOT,
    )
    for line in proc.stdout.splitlines():
        if line.startswith("password="):
            return line[len("password=") :]
    raise RuntimeError(
        "no GitHub token: set GITHUB_TOKEN or store https://github.com credentials with git"
    )


def repo_slug() -> str:
    url = git("remote", "get-url", "origin")
    match = re.search(r"github\.com[/:]([^/]+)/([^/\s]+?)(?:\.git)?/?$", url)
    if match is None:
        raise RuntimeError(f"cannot read owner/repo from origin URL `{url}`")
    return f"{match.group(1)}/{match.group(2)}"


class _NoAuthOnRedirect(urllib.request.HTTPRedirectHandler):
    """Job logs redirect to blob storage, which rejects the GitHub Authorization header."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):  # noqa: ANN001
        new = super().redirect_request(req, fp, code, msg, headers, newurl)
        if new is not None and urllib.parse.urlsplit(newurl).netloc != urllib.parse.urlsplit(
            req.full_url
        ).netloc:
            new.headers = {k: v for k, v in new.headers.items() if k.lower() != "authorization"}
        return new


OPENER = urllib.request.build_opener(_NoAuthOnRedirect)


def api(method: str, path: str, token: str, raw: bool = False, **params: Any) -> Any:
    query = urllib.parse.urlencode({k: v for k, v in params.items() if v is not None})
    url = f"{API}{path}" + (f"?{query}" if query else "")
    request = urllib.request.Request(
        url,
        method=method,
        headers={
            "Accept": "application/vnd.github.raw+json" if raw else "application/vnd.github+json",
            "Authorization": f"Bearer {token}",
            "X-GitHub-Api-Version": "2022-11-28",
            "User-Agent": "tekvra-ci-gate",
        },
    )
    try:
        with OPENER.open(request, timeout=60) as response:
            data = response.read()
    except urllib.error.HTTPError as error:
        body = error.read().decode("utf-8", "replace")
        try:
            body = json.loads(body).get("message", body)
        except json.JSONDecodeError:
            pass
        raise RuntimeError(f"GitHub API {method} {path}: HTTP {error.code}: {body}") from None
    return data.decode("utf-8", "replace") if raw else json.loads(data)


def find_run(
    slug: str,
    token: str,
    sha: str,
    event: str,
    branch: str | None,
    newer_than: int | None = None,
) -> dict[str, Any] | None:
    runs = api(
        "GET", f"/repos/{slug}/actions/runs", token, head_sha=sha, event=event, per_page=30
    )["workflow_runs"]
    for run in runs:
        same_branch = branch is None or run["head_branch"] == branch
        too_old = newer_than is not None and run["id"] <= newer_than
        if run["name"] == WORKFLOW_NAME and run["head_sha"] == sha and same_branch and not too_old:
            return run
    return None


def wait_for_run(
    slug: str,
    token: str,
    sha: str,
    event: str,
    branch: str | None,
    timeout_seconds: int,
    newer_than: int | None = None,
) -> dict[str, Any]:
    deadline = time.monotonic() + APPEAR_TIMEOUT_SECONDS
    run = find_run(slug, token, sha, event, branch, newer_than)
    while run is None:
        if time.monotonic() > deadline:
            raise RuntimeError(
                f"no {WORKFLOW_NAME} run appeared for {sha[:10]} ({event} {branch or 'any branch'}) "
                f"within {APPEAR_TIMEOUT_SECONDS // 60} minutes"
            )
        time.sleep(POLL_SECONDS)
        run = find_run(slug, token, sha, event, branch, newer_than)
    print(
        f"{WORKFLOW_NAME} run {run['id']} for {sha[:10]} ({event} {run['head_branch']}): "
        f"{run['html_url']}",
        flush=True,
    )
    last = None
    deadline = time.monotonic() + timeout_seconds
    while run["status"] != "completed":
        if time.monotonic() > deadline:
            raise RuntimeError(f"run {run['id']} still {run['status']} after {timeout_seconds // 60} minutes")
        if run["status"] != last:
            last = run["status"]
            print(f"  {time.strftime('%H:%M:%S')} {last}", flush=True)
        time.sleep(POLL_SECONDS)
        run = api("GET", f"/repos/{slug}/actions/runs/{run['id']}", token)
    print(f"  {time.strftime('%H:%M:%S')} completed: {run['conclusion']}", flush=True)
    return run


def report_run(slug: str, token: str, run: dict[str, Any]) -> bool:
    if run["conclusion"] == "success":
        print("gate passed: all CI jobs succeeded")
        return True
    jobs = api("GET", f"/repos/{slug}/actions/runs/{run['id']}/jobs", token, per_page=100)["jobs"]
    for job in jobs:
        if job["conclusion"] in (None, "success", "skipped") or job["name"] == WORKFLOW_NAME:
            continue
        failed_steps = [
            step["name"]
            for step in job["steps"]
            if step["conclusion"] in ("failure", "cancelled", "timed_out")
        ]
        suffix = f": {', '.join(failed_steps)}" if failed_steps else ""
        print(f"FAILED {job['name']} ({job['conclusion']}){suffix}")
        try:
            raw_log = api("GET", f"/repos/{slug}/actions/jobs/{job['id']}/logs", token, raw=True)
            log = LOG_TIMESTAMP.sub("", ANSI.sub("", raw_log.lstrip("\ufeff")))
        except RuntimeError as error:
            print(f"  (log unavailable: {error})")
            continue
        for name in sorted(set(FAILED_TEST.findall(log))):
            print(f"  test {name} FAILED")
        errors = list(dict.fromkeys(ERROR_LINE.findall(log)))
        for line in errors[:MAX_ERROR_LINES]:
            print(f"  {line}")
        if len(errors) > MAX_ERROR_LINES:
            print(f"  ... {len(errors) - MAX_ERROR_LINES} more error lines")
    print("gate failed: fix the above and probe again", file=sys.stderr)
    return False


# --- Commands -------------------------------------------------------------------------------


def cmd_local(args: argparse.Namespace) -> int:
    skipped = False
    for gate, command in LOCAL_GATES:
        if gate == "test" and args.fast:
            skipped = True
            continue
        print(f"==> {gate}: {' '.join(command)}", flush=True)
        if subprocess.run(command, cwd=ROOT).returncode != 0:
            return fail(f"gate `{gate}` failed: {' '.join(command)}", 1)
    print("local gates passed" + (" (tests skipped)" if skipped else ""))
    return 0


def cmd_probe(args: argparse.Namespace) -> int:
    dirty = git("status", "--porcelain", "--untracked-files=no")
    if dirty:
        return fail("worktree has uncommitted changes the probe would not test:\n" + dirty)
    sha = git("rev-parse", "HEAD")
    local_branch = git("rev-parse", "--abbrev-ref", "HEAD")
    name = args.name or (local_branch if local_branch != "HEAD" else "detached")
    branch = PROBE_PREFIX + re.sub(r"[^A-Za-z0-9._/-]+", "-", name)
    token, slug = github_token(), repo_slug()
    try:
        previous = find_run(slug, token, sha, "push", branch)
        push = subprocess.run(
            ["git", "push", "--force", "origin", f"{sha}:refs/heads/{branch}"],
            cwd=ROOT,
            capture_output=True,
            text=True,
        )
        if push.returncode != 0:
            return fail(f"git push failed: {push.stderr.strip()}")
        print(push.stderr.strip(), flush=True)
        # A push that moved the ref starts a new run; an up-to-date ref reuses the old one.
        moved_ref = "Everything up-to-date" not in push.stderr
        run = wait_for_run(
            slug, token, sha, "push", branch, args.timeout_minutes * 60, previous["id"] if moved_ref and previous else None
        )
        passed = report_run(slug, token, run)
        tip = git("ls-remote", "origin", f"refs/heads/{branch}").split()
    except RuntimeError as error:
        return fail(str(error))
    if passed and not args.keep and tip and tip[0] == sha:
        subprocess.run(["git", "push", "origin", "--delete", branch], cwd=ROOT, check=False)
    if passed and args.push_main:
        head = git("rev-parse", "HEAD")
        if head != sha:
            return fail(f"HEAD moved from {sha[:10]} to {head[:10]} after the probe; nothing pushed")
        subprocess.run(["git", "push", "origin", f"{sha}:refs/heads/main"], cwd=ROOT, check=True)
        print(f"pushed main to {sha[:10]}")
    return 0 if passed else 1


def cmd_watch(args: argparse.Namespace) -> int:
    try:
        sha = git("rev-parse", "--verify", f"{args.sha}^{{commit}}")
    except RuntimeError:
        sha = args.sha
        if not re.fullmatch(r"[0-9a-f]{40}", sha):
            return fail(f"--sha must be a commit available locally or a full 40-character SHA")
    try:
        token, slug = github_token(), repo_slug()
        run = wait_for_run(slug, token, sha, args.event, args.branch, args.timeout_minutes * 60)
        return 0 if report_run(slug, token, run) else 1
    except RuntimeError as error:
        return fail(str(error))


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)

    local = commands.add_parser("local", help="run the locally runnable CI gates in CI order")
    local.add_argument("--fast", action="store_true", help="skip the workspace test gate")
    local.set_defaults(handler=cmd_local)

    probe = commands.add_parser("probe", help="push HEAD to ci/probe/<name> and wait for the gate")
    probe.add_argument("--push-main", action="store_true", help="push the probed commit to main after a green gate")
    probe.add_argument("--keep", action="store_true", help="leave the probe branch in place")
    probe.add_argument("--name", help="probe branch name (default: the current local branch)")
    probe.add_argument("--timeout-minutes", type=int, default=45)
    probe.set_defaults(handler=cmd_probe)

    watch = commands.add_parser("watch", help="wait for the CI run of an already-pushed commit")
    watch.add_argument("--sha", required=True)
    watch.add_argument("--event", default="push")
    watch.add_argument("--branch", help="head branch of the run to wait for")
    watch.add_argument("--timeout-minutes", type=int, default=45)
    watch.set_defaults(handler=cmd_watch)

    args = parser.parse_args(argv)
    try:
        return args.handler(args)
    except (RuntimeError, subprocess.CalledProcessError, FileNotFoundError) as error:
        return fail(str(error))


if __name__ == "__main__":
    try:
        sys.exit(main())
    except KeyboardInterrupt:
        sys.exit(130)
