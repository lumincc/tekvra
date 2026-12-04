"""Unit tests for scripts/ci_verify_packaging.py changelog and release-docs checks."""

from __future__ import annotations

import contextlib
import importlib.util
import io
import tempfile
import unittest
from pathlib import Path

SCRIPT_PATH = Path(__file__).resolve().parents[1] / "ci_verify_packaging.py"
_SPEC = importlib.util.spec_from_file_location("ci_verify_packaging", SCRIPT_PATH)
assert _SPEC is not None and _SPEC.loader is not None
verifier = importlib.util.module_from_spec(_SPEC)
_SPEC.loader.exec_module(verifier)

README_HEADER = """# Tekvra

### Install a prebuilt release

Use `install.sh` on Linux/macOS or `install.ps1` on Windows; verify against
`SHA256SUMS.txt` downloaded from
`https://github.com/example/tekvra/releases/download/v0.1.0/`.

| Platform | Archive |
| --- | --- |
"""

CHECKLIST_BODY = """## 2b. Cutting a Release

1. **Decide the version** and write the `CHANGELOG.md` section.
2. Run `python3 scripts/ci_verify_packaging.py --verify-tag vX.Y.Z`.
3. Run `python3 scripts/ci_gate.py local`.
4. `git push origin main`, then `git push origin vX.Y.Z`.
5. Watch `validate`, `verify-ci`, `build`, `build-native`, `desktop`, `publish`.
6. Verify `SHA256SUMS.txt`, then set the body with `--release-notes`.
"""

CHANGELOG_FULL = """# Changelog

All notable changes to this project are documented here.

## [Unreleased]

## [0.1.0] - 2026-11-29

First public release.

> [!WARNING]
> Keymaps now require the dispatched slash command.

### Added

- `tekvra exec --json` emits structured events.

### Changed

- **BREAKING**: `tekvra.keymap.set(mode, lhs, command)` takes a command.

### Fixed

- `tekvra resume --last` selects the newest rollout.

[Unreleased]: https://github.com/example/tekvra/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/example/tekvra/releases/tag/v0.1.0
"""


def _dated(body: str = "### Added\n\n- entry\n", date: str = "2026-11-29") -> str:
    return f"# Changelog\n\n## [0.1.0] - {date}\n\n{body}"


def _write_root(tmp: Path, readme: str = "", checklist: str = "", changelog: str = "") -> Path:
    (tmp / "docs").mkdir(parents=True, exist_ok=True)
    (tmp / "README.md").write_text(readme, encoding="utf-8")
    (tmp / "docs" / "ci-cd.md").write_text(checklist, encoding="utf-8")
    (tmp / "CHANGELOG.md").write_text(changelog, encoding="utf-8")
    return tmp


def _full_readme(missing: str | None = None) -> str:
    rows = "".join(
        f"| `{target}` | `tekvra-v0.1.0-{target}.tar.gz` |\n"
        for target in verifier.REQUIRED_TARGETS
        if target != missing
    )
    return README_HEADER + rows + "\n### Next\n\nOther text.\n"


def _full_checklist(missing: str | None = None) -> str:
    lines = []
    for line in CHECKLIST_BODY.splitlines(keepends=True):
        if missing is not None and missing in line:
            continue
        lines.append(line)
    return "".join(lines) + "\n## 2c. Flake Watch\n\nUnrelated.\n"


class ChangelogGrammarTests(unittest.TestCase):
    def test_parses_dated_released_section(self) -> None:
        sections = verifier.parse_changelog(CHANGELOG_FULL)
        self.assertEqual([s["version"] for s in sections], ["Unreleased", "0.1.0"])
        self.assertIsNone(sections[0]["date"])
        self.assertEqual(sections[1]["date"], "2026-11-29")

    def test_missing_date_is_rejected(self) -> None:
        with self.assertRaises(verifier.ChangelogError) as ctx:
            verifier.parse_changelog("# Changelog\n\n## [0.1.0]\n\n### Added\n\n- entry\n")
        self.assertIn("must have a date", str(ctx.exception))

    def test_empty_released_section_is_rejected(self) -> None:
        with self.assertRaises(verifier.ChangelogError) as ctx:
            verifier.parse_changelog(_dated("Just a summary, no entry group.\n"))
        self.assertIn("has no entry under", str(ctx.exception))

    def test_unknown_entry_group_is_rejected(self) -> None:
        with self.assertRaises(verifier.ChangelogError) as ctx:
            verifier.parse_changelog(_dated("### Improvements\n\n- entry\n"))
        self.assertIn("unknown entry group", str(ctx.exception))
        self.assertIn("Improvements", str(ctx.exception))

    def test_malformed_heading_is_rejected(self) -> None:
        with self.assertRaises(verifier.ChangelogError) as ctx:
            verifier.parse_changelog("# Changelog\n\n## 0.1.0 \u2013 2026-11-29\n\n- entry\n")
        self.assertIn("CHANGELOG.md:3", str(ctx.exception))
        self.assertIn("expected", str(ctx.exception))

    def test_any_other_level_two_heading_is_rejected(self) -> None:
        with self.assertRaises(verifier.ChangelogError):
            verifier.parse_changelog(_dated() + "\n## Notes\n\n- entry\n")

    def test_dated_unreleased_is_rejected(self) -> None:
        with self.assertRaises(verifier.ChangelogError) as ctx:
            verifier.parse_changelog("# Changelog\n\n## [Unreleased] - 2026-11-29\n")
        self.assertIn("must not have a date", str(ctx.exception))

    def test_unreleased_must_be_first(self) -> None:
        text = _dated() + "\n## [Unreleased]\n"
        with self.assertRaises(verifier.ChangelogError) as ctx:
            verifier.parse_changelog(text)
        self.assertIn("must be first", str(ctx.exception))

    def test_duplicate_version_is_rejected(self) -> None:
        text = _dated() + "\n## [0.1.0] - 2026-11-30\n\n### Fixed\n\n- entry\n"
        with self.assertRaises(verifier.ChangelogError) as ctx:
            verifier.parse_changelog(text)
        self.assertIn("duplicate version section [0.1.0]", str(ctx.exception))

    def test_crlf_and_bom_are_normalized(self) -> None:
        text = "\ufeff" + CHANGELOG_FULL.replace("\n", "\r\n")
        sections = verifier.parse_changelog(text)
        self.assertEqual([s["version"] for s in sections], ["Unreleased", "0.1.0"])
        self.assertNotIn("\r", "\n".join(sections[1]["lines"]))

    def test_link_references_end_the_section(self) -> None:
        text = _dated() + "\n[0.1.0]: https://example.test/tag\nnot part of notes\n"
        sections = verifier.parse_changelog(text)
        self.assertNotIn("not part of notes", "\n".join(sections[0]["lines"]))


class ReleaseNotesTests(unittest.TestCase):
    def test_release_notes_equals_section_body(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_root(Path(tmp), changelog=CHANGELOG_FULL)
            notes = verifier.release_notes(root, "v0.1.0")
        expected = (
            "First public release.\n"
            "\n"
            "> [!WARNING]\n"
            "> Keymaps now require the dispatched slash command.\n"
            "\n"
            "### Added\n"
            "\n"
            "- `tekvra exec --json` emits structured events.\n"
            "\n"
            "### Changed\n"
            "\n"
            "- **BREAKING**: `tekvra.keymap.set(mode, lhs, command)` takes a command.\n"
            "\n"
            "### Fixed\n"
            "\n"
            "- `tekvra resume --last` selects the newest rollout.\n"
        )
        self.assertEqual(notes, expected)
        self.assertTrue(notes.endswith("\n"))
        self.assertFalse(notes.endswith("\n\n"))

    def test_release_notes_exclude_heading_and_link_references(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_root(Path(tmp), changelog=CHANGELOG_FULL)
            notes = verifier.release_notes(root, "0.1.0")
        self.assertNotIn("## [0.1.0]", notes)
        self.assertNotIn("[Unreleased]:", notes)
        self.assertNotIn("releases/tag", notes)

    def test_release_notes_missing_version_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_root(Path(tmp), changelog=CHANGELOG_FULL)
            stderr = io.StringIO()
            with contextlib.redirect_stderr(stderr), self.assertRaises(SystemExit) as ctx:
                verifier.release_notes(root, "v0.2.0")
        self.assertEqual(ctx.exception.code, 1)
        self.assertIn("has no dated section for 0.2.0 (tag v0.2.0)", stderr.getvalue())

    def test_main_release_notes_prints_body(self) -> None:
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout):
            verifier.main(["--release-notes", "v0.1.0"])
        notes = stdout.getvalue()
        self.assertTrue(notes.strip())
        self.assertNotIn("## [", notes)
        self.assertIn("### ", notes)

    def test_main_release_notes_missing_version_exits_one(self) -> None:
        stderr = io.StringIO()
        stdout = io.StringIO()
        with (
            contextlib.redirect_stdout(stdout),
            contextlib.redirect_stderr(stderr),
            self.assertRaises(SystemExit) as ctx,
        ):
            verifier.main(["--release-notes", "v0.2.0"])
        self.assertEqual(ctx.exception.code, 1)
        self.assertEqual(stdout.getvalue(), "")
        self.assertIn("0.2.0", stderr.getvalue())
        self.assertIn("error: CHANGELOG.md has no dated section", stderr.getvalue())


class ReleaseDocsTests(unittest.TestCase):
    def test_complete_fixture_passes(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_root(Path(tmp), _full_readme(), _full_checklist(), CHANGELOG_FULL)
            verifier.verify_release_docs(root)

    def test_missing_target_in_readme_fails(self) -> None:
        missing = verifier.REQUIRED_TARGETS[-1]
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_root(
                Path(tmp),
                _full_readme(missing=missing),
                _full_checklist(),
                CHANGELOG_FULL,
            )
            stderr = io.StringIO()
            with contextlib.redirect_stderr(stderr), self.assertRaises(SystemExit) as ctx:
                verifier.verify_release_docs(root)
        self.assertEqual(ctx.exception.code, 1)
        message = stderr.getvalue()
        self.assertIn("README.md", message)
        self.assertIn(missing, message)

    def test_missing_installer_in_readme_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            readme = _full_readme().replace("install.ps1", "")
            root = _write_root(Path(tmp), readme, _full_checklist(), CHANGELOG_FULL)
            stderr = io.StringIO()
            with contextlib.redirect_stderr(stderr), self.assertRaises(SystemExit):
                verifier.verify_release_docs(root)
        self.assertIn("install.ps1", stderr.getvalue())

    def test_missing_release_job_in_checklist_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            checklist = _full_checklist().replace("`publish`", "")
            root = _write_root(Path(tmp), _full_readme(), checklist, CHANGELOG_FULL)
            stderr = io.StringIO()
            with contextlib.redirect_stderr(stderr), self.assertRaises(SystemExit) as ctx:
                verifier.verify_release_docs(root)
        self.assertEqual(ctx.exception.code, 1)
        message = stderr.getvalue()
        self.assertIn("docs/ci-cd.md", message)
        self.assertIn("publish", message)

    def test_missing_desktop_job_in_checklist_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            checklist = _full_checklist().replace("`desktop`", "")
            root = _write_root(Path(tmp), _full_readme(), checklist, CHANGELOG_FULL)
            stderr = io.StringIO()
            with contextlib.redirect_stderr(stderr), self.assertRaises(SystemExit) as ctx:
                verifier.verify_release_docs(root)
        self.assertEqual(ctx.exception.code, 1)
        message = stderr.getvalue()
        self.assertIn("docs/ci-cd.md", message)
        self.assertIn("desktop", message)

    def test_missing_native_build_job_in_checklist_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            checklist = _full_checklist().replace("`build-native`", "")
            root = _write_root(Path(tmp), _full_readme(), checklist, CHANGELOG_FULL)
            stderr = io.StringIO()
            with contextlib.redirect_stderr(stderr), self.assertRaises(SystemExit) as ctx:
                verifier.verify_release_docs(root)
        self.assertEqual(ctx.exception.code, 1)
        message = stderr.getvalue()
        self.assertIn("docs/ci-cd.md", message)
        self.assertIn("build-native", message)

    def test_missing_checklist_item_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            checklist = _full_checklist().replace("--release-notes", "")
            root = _write_root(Path(tmp), _full_readme(), checklist, CHANGELOG_FULL)
            stderr = io.StringIO()
            with contextlib.redirect_stderr(stderr), self.assertRaises(SystemExit):
                verifier.verify_release_docs(root)
        self.assertIn("--release-notes", stderr.getvalue())

    def test_missing_install_section_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_root(Path(tmp), "# Tekvra\n", _full_checklist(), CHANGELOG_FULL)
            stderr = io.StringIO()
            with contextlib.redirect_stderr(stderr), self.assertRaises(SystemExit):
                verifier.verify_release_docs(root)
        self.assertIn('"### Install"', stderr.getvalue())


def _package_root(tmp: Path) -> Path:
    (tmp / "THIRD_PARTY_LICENSES").mkdir(parents=True)
    (tmp / "THIRD_PARTY_LICENSES" / "Example.txt").write_text("example\n", encoding="utf-8")
    for name in ("README.md", "CHANGELOG.md", "LICENSE", "NOTICE.md"):
        (tmp / name).write_text(f"{name}\n", encoding="utf-8")
    return tmp


class PackageReleaseTests(unittest.TestCase):
    """The .sha256 sidecar must be LF-only on every platform (Windows text mode writes CRLF)."""

    SIDECAR_TARGETS = ("x86_64-pc-windows-msvc", "x86_64-unknown-linux-gnu")

    def test_checksum_sidecar_is_lf_only_for_every_target(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = _package_root(Path(tmp) / "root")
            binary = Path(tmp) / "binary"
            binary.write_bytes(b"not-a-real-binary\n")
            out_dir = Path(tmp) / "dist"
            for target in self.SIDECAR_TARGETS:
                with self.subTest(target=target):
                    archive = verifier.package_release(root, "v9.9.9", target, binary, out_dir)
                    sidecar = out_dir / f"{archive.name}.sha256"
                    raw = sidecar.read_bytes()
                    self.assertNotIn(b"\r", raw)
                    self.assertTrue(raw.endswith(b"\n"))
                    self.assertFalse(raw.endswith(b"\n\n"))
                    self.assertEqual(
                        raw, f"{verifier.sha256_file(archive)}  {archive.name}\n".encode("utf-8")
                    )


class RealRepositoryTests(unittest.TestCase):
    def test_repository_passes_all_release_checks(self) -> None:
        root = verifier.repo_root()
        version = verifier.verify_workspace_and_attribution(root)
        verifier.verify_changelog(root, version)
        verifier.verify_changelog(root, None)
        verifier.verify_release_docs(root)
        notes = verifier.release_notes(root, f"v{version}")
        self.assertTrue(notes.strip(), f"release notes for {version} must not be empty")
        self.assertIn("### ", notes)
        self.assertNotIn("## [", notes)

    def test_release_workflow_names_every_required_job(self) -> None:
        release_yml = verifier.repo_root() / ".github" / "workflows" / "release.yml"
        text = release_yml.read_text(encoding="utf-8")
        for job in verifier.REQUIRED_RELEASE_JOBS:
            self.assertIn(f"\n  {job}", text, f"release.yml must keep the `{job[:-1]}` job")


if __name__ == "__main__":
    unittest.main()
