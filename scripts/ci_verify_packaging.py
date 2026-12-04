#!/usr/bin/env python3
"""Deterministic CI/CD workflow, workspace manifest, Apache-2.0 attribution, changelog grammar, release-docs parity, and release packager."""

from __future__ import annotations

import argparse
import hashlib
import re
import shutil
import sys
import tarfile
import tomllib
import zipfile
from pathlib import Path

REQUIRED_TARGETS = (
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "x86_64-apple-darwin",
    "aarch64-apple-darwin",
    "x86_64-pc-windows-msvc",
    "aarch64-pc-windows-msvc",
)

REQUIRED_CI_JOBS = ("fmt:", "lint:", "test:", "windows:", "deny:", "ci-gate:")
REQUIRED_RELEASE_JOBS = ("validate:", "verify-ci:", "build:", "build-native:", "desktop:", "publish:")
REQUIRED_CHECKLIST_ITEMS = (
    "CHANGELOG.md",
    "--verify-tag",
    "--release-notes",
    "ci_gate.py local",
    "git push origin",
    "SHA256SUMS.txt",
)


def repo_root() -> Path:
    return Path(__file__).resolve().parent.parent


def fail(msg: str) -> None:
    print(f"error: {msg}", file=sys.stderr)
    raise SystemExit(1)


def verify_workspace_and_attribution(root: Path) -> str:
    cargo_toml_path = root / "Cargo.toml"
    if not cargo_toml_path.is_file():
        fail("missing root Cargo.toml")

    with cargo_toml_path.open("rb") as f:
        manifest = tomllib.load(f)

    ws = manifest.get("workspace", {})
    pkg = ws.get("package", {})
    version = pkg.get("version")
    if not isinstance(version, str) or not re.fullmatch(r"\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?", version):
        fail(f"invalid [workspace.package].version: {version!r}")

    if pkg.get("license") != "Apache-2.0":
        fail(f"[workspace.package].license must be 'Apache-2.0', got {pkg.get('license')!r}")

    rust_lints = ws.get("lints", {}).get("rust", {})
    if rust_lints.get("unsafe_code") != "forbid":
        fail("[workspace.lints.rust].unsafe_code must be 'forbid'")

    members = ws.get("members", [])
    if not members:
        fail("[workspace].members must not be empty")

    for member in members:
        member_toml = root / member / "Cargo.toml"
        if not member_toml.is_file():
            fail(f"missing member manifest: {member_toml}")
        with member_toml.open("rb") as mf:
            mdata = tomllib.load(mf)
        mpkg = mdata.get("package", {})
        lic = mpkg.get("license")
        if lic != {"workspace": True} and lic != "Apache-2.0":
            fail(f"crate {member} must inherit license.workspace = true or declare Apache-2.0")
        mlints = mdata.get("lints", {})
        if mlints.get("workspace") is not True:
            fail(f"crate {member} must inherit [lints] workspace = true")

    if not (root / "Cargo.lock").is_file():
        fail("missing Cargo.lock (required for --locked CI/CD builds)")

    license_file = root / "LICENSE"
    if not license_file.is_file() or "Apache License" not in license_file.read_text(encoding="utf-8"):
        fail("root LICENSE must exist and contain the Apache License 2.0 text")

    notice_file = root / "NOTICE.md"
    if not notice_file.is_file() or len(notice_file.read_text(encoding="utf-8").strip()) < 40:
        fail("root NOTICE.md must exist and document third-party provenance")

    third_party_dir = root / "THIRD_PARTY_LICENSES"
    if not third_party_dir.is_dir() or not list(third_party_dir.glob("*.txt")):
        fail("THIRD_PARTY_LICENSES/ must contain upstream attribution license texts")

    return version


WORKFLOW_FILES = ("ci.yml", "release.yml", "desktop.yml", "flake-watch.yml")
PINNED_USE = re.compile(r"^\s*(?:-\s+)?uses:\s*(?P<ref>\S+)(?:\s+#\s*(?P<tag>\S+))?\s*$")
COMMIT_SHA = re.compile(r"^[0-9a-f]{40}$")
ONE_LINE_MAPPING = re.compile(r"^\s*(?:-\s+)?[\w.-]+:\s+[\w.-]+:\s")


def verify_action_pins(label: str, lines: list[str], pinned_toolchain: str) -> None:
    """Every third-party action is pinned to a commit SHA and carries a `# <tag>` comment."""
    for idx, line in enumerate(lines):
        match = PINNED_USE.match(line)
        if match is None or match.group("ref").startswith("./"):
            continue
        action, _, version = match.group("ref").partition("@")
        where = f"{label}:{idx + 1}"
        if action == "dtolnay/rust-toolchain":
            with_block = "\n".join(lines[idx : idx + 6])
            if f'toolchain: "{pinned_toolchain}"' not in with_block:
                fail(
                    f"{where} invokes `dtolnay/rust-toolchain` without "
                    f"`toolchain: \"{pinned_toolchain}\"` matching rust-toolchain.toml"
                )
        if not COMMIT_SHA.match(version) or match.group("tag") is None:
            fail(
                f"{where} uses `{match.group('ref')}`; pin third-party actions to a "
                "40-character commit SHA followed by a `# <tag>` comment"
            )


CHANGELOG_HEADING = re.compile(
    r"^## \[(?P<version>[^\]]+)\](?: - (?P<date>\d{4}-\d{2}-\d{2}))?$"
)
CHANGELOG_VERSION = re.compile(r"^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$")
CHANGELOG_GROUP = re.compile(r"^### (?P<title>.+?)\s*$")
CHANGELOG_GROUPS = ("Added", "Changed", "Deprecated", "Removed", "Fixed", "Security")
CHANGELOG_LINK_REFERENCE = re.compile(r"^\[[^\]]+\]:\s+\S+")
CHANGELOG_HEADING_EXPECTED = (
    'expected "## [X.Y.Z] - YYYY-MM-DD" or "## [Unreleased]"'
)


class ChangelogError(ValueError):
    """Structural error in CHANGELOG.md; the message names the file and line."""


def _normalize_changelog(text: str) -> str:
    return text.lstrip("\ufeff").replace("\r\n", "\n").replace("\r", "\n")


def _finish_changelog_section(section: dict) -> None:
    if section["version"] != "Unreleased" and section["entries"] == 0:
        raise ChangelogError(
            f"CHANGELOG.md section [{section['version']}] has no entry under "
            "Added/Changed/Deprecated/Removed/Fixed/Security"
        )


def parse_changelog(text: str) -> list[dict]:
    """Parse Keep a Changelog text into sections with version, date, and body lines.

    The grammar: an optional undated `## [Unreleased]` first, then
    `## [X.Y.Z(-pre)] - YYYY-MM-DD` sections with at least one entry under one
    of the six standard groups. Link references at column 0 end the current
    section and are never part of a section body.
    """
    lines = _normalize_changelog(text).split("\n")
    sections: list[dict] = []
    seen: set[str] = set()
    current: dict | None = None
    in_group = False
    in_footer = False

    for number, line in enumerate(lines, start=1):
        if line.startswith("## "):
            match = CHANGELOG_HEADING.match(line)
            if match is None:
                raise ChangelogError(
                    f"CHANGELOG.md:{number}: {CHANGELOG_HEADING_EXPECTED}, got {line.strip()!r}"
                )
            if current is not None:
                _finish_changelog_section(current)
            version = match.group("version")
            date = match.group("date")
            in_group = False
            in_footer = False
            if version == "Unreleased":
                if date is not None:
                    raise ChangelogError(
                        f"CHANGELOG.md:{number}: the [Unreleased] section must not have a date"
                    )
                if sections:
                    raise ChangelogError(
                        f"CHANGELOG.md:{number}: the [Unreleased] section must be first"
                    )
            else:
                if CHANGELOG_VERSION.fullmatch(version) is None:
                    raise ChangelogError(
                        f"CHANGELOG.md:{number}: {CHANGELOG_HEADING_EXPECTED}, "
                        f"got {line.strip()!r}"
                    )
                if date is None:
                    raise ChangelogError(
                        f"CHANGELOG.md:{number}: released section [{version}] must have a date"
                    )
                if version in seen:
                    raise ChangelogError(f"CHANGELOG.md: duplicate version section [{version}]")
                seen.add(version)
            current = {"version": version, "date": date, "lines": [], "entries": 0}
            sections.append(current)
            continue
        if CHANGELOG_LINK_REFERENCE.match(line):
            if current is not None:
                _finish_changelog_section(current)
                current = None
            in_footer = True
            continue
        if in_footer or current is None:
            continue
        group = CHANGELOG_GROUP.match(line)
        if group is not None:
            title = group.group("title")
            if title not in CHANGELOG_GROUPS:
                raise ChangelogError(
                    f"CHANGELOG.md:{number}: unknown entry group {title!r}; expected one of "
                    + ", ".join(CHANGELOG_GROUPS)
                )
            in_group = True
            current["lines"].append(line)
            continue
        current["lines"].append(line)
        if in_group and line.strip():
            current["entries"] += 1

    if current is not None:
        _finish_changelog_section(current)
    return sections


def _read_changelog(root: Path) -> list[dict]:
    path = root / "CHANGELOG.md"
    if not path.is_file():
        fail("missing CHANGELOG.md")
    try:
        return parse_changelog(path.read_text(encoding="utf-8"))
    except ChangelogError as exc:
        fail(str(exc))


def verify_changelog(root: Path, version: str | None) -> None:
    """Validate CHANGELOG.md structure; when `version` is set, require a dated section."""
    sections = _read_changelog(root)
    if version is None:
        return
    if not any(s["version"] == version and s["date"] for s in sections):
        fail(f"CHANGELOG.md has no dated section for {version} (tag v{version})")


def release_notes(root: Path, tag: str) -> str:
    """Return the changelog section body for `tag`, without heading or link references."""
    version = tag[1:] if tag.startswith("v") else tag
    sections = _read_changelog(root)
    for section in sections:
        if section["version"] == version and section["date"]:
            body = list(section["lines"])
            while body and not body[0].strip():
                body.pop(0)
            while body and not body[-1].strip():
                body.pop()
            return "\n".join(body) + "\n" if body else ""
    fail(f"CHANGELOG.md has no dated section for {version} (tag v{version})")


def verify_workflows(root: Path) -> None:
    workflows = {name: root / ".github" / "workflows" / name for name in WORKFLOW_FILES}
    ci_yml = workflows["ci.yml"]
    release_yml = workflows["release.yml"]
    dependabot_yml = root / ".github" / "dependabot.yml"

    for wf in (*workflows.values(), dependabot_yml):
        if not wf.is_file():
            fail(f"missing GitHub configuration file: {wf.relative_to(root)}")
        raw = wf.read_text(encoding="utf-8")
        if "\t" in raw:
            fail(f"YAML file contains tab characters: {wf.relative_to(root)}")
        for idx, line in enumerate(raw.splitlines(), start=1):
            if ONE_LINE_MAPPING.match(line):
                fail(
                    f"{wf.relative_to(root)}:{idx} nests two mappings on one line, which GitHub "
                    f"rejects as an invalid workflow: {line.strip()}"
                )

    ci_text = ci_yml.read_text(encoding="utf-8")
    for job in REQUIRED_CI_JOBS:
        if f"\n  {job}" not in ci_text:
            fail(f"ci.yml missing required job `{job[:-1]}`")
    if "workflow_call:" not in ci_text:
        fail("ci.yml must expose `workflow_call:` for release.yml reuse")
    if "cargo clippy --locked --workspace --all-targets -- -D warnings" not in ci_text:
        fail("ci.yml must enforce `cargo clippy --locked --workspace --all-targets -- -D warnings`")
    if "cargo deny --locked check" not in ci_text:
        fail("ci.yml must enforce `cargo deny --locked check`")

    rel_text = release_yml.read_text(encoding="utf-8")
    for job in REQUIRED_RELEASE_JOBS:
        if f"\n  {job}" not in rel_text:
            fail(f"release.yml missing required job `{job[:-1]}`")
    for target in REQUIRED_TARGETS:
        if target not in rel_text:
            fail(f"release.yml matrix missing target `{target}`")
    if "uses: ./.github/workflows/ci.yml" not in rel_text:
        fail("release.yml must gate releases on `./.github/workflows/ci.yml`")

    # Desktop assets (task 7.1): the release matrix, the sidecar staging, and the
    # desktop packaging step; desktop.yml keeps the same matrix plus the installed-app smoke.
    desktop_yml = workflows["desktop.yml"]
    desktop_text = desktop_yml.read_text(encoding="utf-8")
    desktop_release = rel_text.split("\n  desktop:", 1)
    if len(desktop_release) != 2:
        fail("release.yml missing the `desktop` job")
    desktop_release_text = desktop_release[1].split("\n  publish:", 1)[0]
    for target in REQUIRED_TARGETS:
        if target not in desktop_release_text:
            fail(f"release.yml desktop job missing target `{target}`")
    if "cargo tauri build" not in desktop_release_text:
        fail("release.yml desktop job must run `cargo tauri build`")
    if "--package-desktop" not in desktop_release_text:
        fail("release.yml desktop job must package through `--package-desktop`")
    if "desktop_stage_sidecar.sh" not in desktop_release_text:
        fail("release.yml desktop job must stage the backend sidecar")
    for target in REQUIRED_TARGETS:
        if target not in desktop_text:
            fail(f"desktop.yml matrix missing target `{target}`")
    for smoke in ("desktop_smoke_unix.sh", "desktop_smoke_windows.ps1"):
        if smoke not in desktop_text:
            fail(f"desktop.yml must run the installed-app smoke via `{smoke}`")

    channel_match = re.search(
        r'^channel\s*=\s*"([^"]+)"',
        (root / "rust-toolchain.toml").read_text(encoding="utf-8"),
        re.MULTILINE,
    )
    if channel_match is None:
        fail('rust-toolchain.toml must pin a `channel = "..."` toolchain')
    pinned_toolchain = channel_match.group(1)
    for name in WORKFLOW_FILES:
        verify_action_pins(
            f".github/workflows/{name}",
            (root / ".github" / "workflows" / name).read_text(encoding="utf-8").splitlines(),
            pinned_toolchain,
        )

    verify_release_docs(root)


README_INSTALL_HEADING = re.compile(r"^### Install")
MARKDOWN_LEVEL_3_OR_HIGHER = re.compile(r"^#{1,3} ")
CHECKLIST_HEADING = re.compile(r"^## .*Cutting a [Rr]elease")
CHECKLIST_END = re.compile(r"^## ")


def _markdown_section(
    path: Path, heading: re.Pattern[str], end_heading: re.Pattern[str]
) -> str | None:
    lines = path.read_text(encoding="utf-8").replace("\r\n", "\n").split("\n")
    start = None
    for idx, line in enumerate(lines):
        if heading.match(line):
            start = idx
            break
    if start is None:
        return None
    body: list[str] = []
    for line in lines[start + 1 :]:
        if end_heading.match(line):
            break
        body.append(line)
    return "\n".join(body)


def verify_release_docs(root: Path) -> None:
    """README install section and the release checklist must match the workflow surface."""
    readme = root / "README.md"
    docs = root / "docs" / "ci-cd.md"
    if not readme.is_file():
        fail("missing README.md")
    if not docs.is_file():
        fail("missing docs/ci-cd.md")

    install = _markdown_section(readme, README_INSTALL_HEADING, MARKDOWN_LEVEL_3_OR_HIGHER)
    if install is None:
        fail('README.md has no "### Install" section documenting prebuilt releases')
    readme_items = (
        "install.sh",
        "install.ps1",
        "SHA256SUMS.txt",
        "releases/download",
        *REQUIRED_TARGETS,
    )
    for item in readme_items:
        if item not in install:
            fail(f'README.md "### Install" section is missing `{item}`')

    checklist = _markdown_section(docs, CHECKLIST_HEADING, CHECKLIST_END)
    if checklist is None:
        fail('docs/ci-cd.md has no "Cutting a Release" section')
    checklist_items = tuple(job[:-1] for job in REQUIRED_RELEASE_JOBS) + REQUIRED_CHECKLIST_ITEMS
    for item in checklist_items:
        if item not in checklist:
            fail(f'docs/ci-cd.md "Cutting a Release" section is missing `{item}`')


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def package_release(
    root: Path,
    version_tag: str,
    target: str,
    binary_path: Path,
    out_dir: Path,
) -> Path:
    if not version_tag.startswith("v"):
        fail(f"--version must start with 'v' (got {version_tag!r})")
    if not binary_path.is_file():
        fail(f"binary does not exist: {binary_path}")

    out_dir.mkdir(parents=True, exist_ok=True)
    stem = f"tekvra-{version_tag}-{target}"
    staging_root = out_dir / f".staging-{stem}"
    if staging_root.exists():
        shutil.rmtree(staging_root)
    bundle_dir = staging_root / stem
    bundle_dir.mkdir(parents=True, exist_ok=True)

    is_windows = "windows" in target
    bin_name = "tekvra.exe" if is_windows else "tekvra"
    dst_bin = bundle_dir / bin_name
    shutil.copy2(binary_path, dst_bin)
    if not is_windows:
        dst_bin.chmod(0o755)

    for doc_name in ("README.md", "CHANGELOG.md", "LICENSE", "NOTICE.md"):
        shutil.copy2(root / doc_name, bundle_dir / doc_name)

    shutil.copytree(root / "THIRD_PARTY_LICENSES", bundle_dir / "THIRD_PARTY_LICENSES")
    if (root / "docs").is_dir():
        shutil.copytree(root / "docs", bundle_dir / "docs")

    if is_windows:
        archive_path = out_dir / f"{stem}.zip"
        with zipfile.ZipFile(archive_path, "w", compression=zipfile.ZIP_DEFLATED) as zf:
            for item in sorted(bundle_dir.rglob("*")):
                if item.is_file():
                    zf.write(item, item.relative_to(staging_root).as_posix())
    else:
        archive_path = out_dir / f"{stem}.tar.gz"
        with tarfile.open(archive_path, "w:gz") as tf:
            tf.add(bundle_dir, arcname=stem)

    shutil.rmtree(staging_root)

    digest = sha256_file(archive_path)
    checksum_path = out_dir / f"{archive_path.name}.sha256"
    # Bytes, not text: Windows text mode would write "\r\n", and sha256sum from
    # coreutils older than 9 then reads the "\r" as part of the file name.
    checksum_path.write_bytes(f"{digest}  {archive_path.name}\n".encode("utf-8"))
    print(f"packaged {archive_path} (sha256={digest})")
    return archive_path


def package_desktop(
    root: Path,
    version_tag: str,
    target: str,
    bundle_dir: Path,
    out_dir: Path,
) -> list[Path]:
    """Names the desktop installers `tekvra-desktop-<tag>-<target>.<ext>` per target.

    The bundle directory is a `cargo tauri build` output: `deb/` on Linux, `dmg/` on
    macOS (the intermediate `macos/` app directory is cleaned after the dmg is written),
    `msi/` and `nsis/` on Windows. Only the artifacts that exist are packaged, so the same
    helper serves all six targets.
    """
    if not version_tag.startswith("v"):
        fail(f"--version must start with 'v' (got {version_tag!r})")
    if not bundle_dir.is_dir():
        fail(f"bundle directory does not exist: {bundle_dir}")

    out_dir.mkdir(parents=True, exist_ok=True)
    stem = f"tekvra-desktop-{version_tag}-{target}"
    packaged: list[Path] = []
    candidates = [
        (bundle_dir / "deb", "*.deb"),
        (bundle_dir / "dmg", "*.dmg"),
        (bundle_dir / "msi", "*.msi"),
        (bundle_dir / "nsis", "*.exe"),
    ]
    found = 0
    for directory, pattern in candidates:
        if not directory.is_dir():
            continue
        for artifact in sorted(directory.glob(pattern)):
            suffix = artifact.suffix
            destination = out_dir / f"{stem}{suffix}"
            shutil.copy2(artifact, destination)
            digest = sha256_file(destination)
            checksum = out_dir / f"{destination.name}.sha256"
            checksum.write_bytes(f"{digest}  {destination.name}\n".encode("utf-8"))
            print(f"packaged {destination} (sha256={digest})")
            packaged.append(destination)
            found += 1
    if found == 0:
        fail(f"no desktop installers found under {bundle_dir}")
    return packaged


def main(argv: list[str] | None = None) -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--check-workflows",
        action="store_true",
        help=(
            "Validate workspace manifests, Apache-2.0 attribution, GitHub Actions workflows, "
            "the CHANGELOG.md structure, and release-docs parity"
        ),
    )
    parser.add_argument(
        "--verify-tag",
        metavar="TAG",
        help=(
            "Verify TAG (e.g. v0.1.0) matches [workspace.package].version in Cargo.toml, has a "
            "dated CHANGELOG.md section, and that the release docs match the workflow"
        ),
    )
    parser.add_argument(
        "--release-notes",
        metavar="TAG",
        help="Print the CHANGELOG.md section body for TAG (e.g. v0.1.0) as release notes",
    )
    parser.add_argument(
        "--package-release",
        action="store_true",
        help="Bundle a target release archive (.tar.gz / .zip) + .sha256 checksum",
    )
    parser.add_argument("--version", help="Release tag (e.g. v0.1.0) for --package-release")
    parser.add_argument("--target", help="Rust target triple for --package-release")
    parser.add_argument("--binary", type=Path, help="Compiled binary path for --package-release")
    parser.add_argument(
        "--package-desktop",
        action="store_true",
        help="Bundle the desktop installers for a target as tekvra-desktop-<tag>-<triple>",
    )
    parser.add_argument(
        "--bundle-dir",
        type=Path,
        help="`cargo tauri build` bundle directory for --package-desktop",
    )
    parser.add_argument("--out-dir", type=Path, default=Path("dist"), help="Output directory")

    args = parser.parse_args(argv)
    root = repo_root()

    if args.check_workflows:
        ver = verify_workspace_and_attribution(root)
        verify_workflows(root)
        verify_changelog(root, None)
        print(
            f"ok: workspace v{ver}, Apache-2.0 attribution, CI/CD workflows, "
            "changelog, and release docs verified"
        )

    if args.verify_tag:
        ver = verify_workspace_and_attribution(root)
        verify_workflows(root)
        expected = f"v{ver}"
        if args.verify_tag != expected:
            fail(f"tag `{args.verify_tag}` does not match Cargo.toml version `{expected}`")
        verify_changelog(root, ver)
        print(f"ok: tag `{args.verify_tag}` matches workspace version `{ver}`")

    if args.release_notes:
        notes = release_notes(root, args.release_notes)
        sys.stdout.write(notes)

    if args.package_release:
        if not (args.version and args.target and args.binary):
            fail("--package-release requires --version, --target, and --binary")
        verify_workspace_and_attribution(root)
        package_release(root, args.version, args.target, args.binary, args.out_dir)

    if args.package_desktop:
        if not (args.version and args.target and args.bundle_dir):
            fail("--package-desktop requires --version, --target, and --bundle-dir")
        verify_workspace_and_attribution(root)
        package_desktop(root, args.version, args.target, args.bundle_dir, args.out_dir)

    if not (
        args.check_workflows
        or args.verify_tag
        or args.release_notes
        or args.package_release
        or args.package_desktop
    ):
        parser.print_help()
        raise SystemExit(2)


if __name__ == "__main__":
    main()
