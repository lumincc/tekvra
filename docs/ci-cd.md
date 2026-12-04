# CI/CD & Release Pipeline

Tekvra ships three coordinated GitHub Actions workflows (`ci.yml`, `release.yml`, `flake-watch.yml`) plus two zero-dependency Python scripts: the packaging verifier (`scripts/ci_verify_packaging.py`) and the CI gate (`scripts/ci_gate.py`), with weekly Dependabot configuration.

## 1. Continuous Integration (`.github/workflows/ci.yml`)

Triggered on every push to `main` / `release/**` / `ci/probe/**`, every pull request, via `workflow_dispatch`, and via `workflow_call` from `release.yml`. Superseded `ci/probe/**` runs and pull request runs are cancelled in progress; pushes to `main` and `release/**` never are.

| Job | Runner | Responsibility |
| --- | --- | --- |
| `fmt` | `ubuntu-24.04` | `cargo fmt --all -- --check` + `python3 scripts/ci_verify_packaging.py --check-workflows` |
| `lint` | `ubuntu-24.04` | `cargo clippy --locked --workspace --all-targets -- -D warnings` |
| `test` | `ubuntu-24.04`, `macos-latest` | `cargo test --locked --workspace --no-fail-fast` across all 11 crates |
| `contract` | `ubuntu-24.04` | `python3 scripts/contract_tests.py --all`: real rust-analyzer, MCP everything server, and OTLP collector |
| `windows` | `windows-latest` | Windows Clippy check + `cargo test --locked --workspace` + `cargo build --locked --bin tekvra` |
| `deny` | `ubuntu-24.04` | `cargo deny --locked check advisories licenses bans sources` |
| `ci-gate` | `ubuntu-24.04` | Single required branch-protection check (`CI`) aggregating all upstream jobs |

Every test job runs with `--no-fail-fast`, so one failing test binary no longer hides the rest, and every job carries a `timeout-minutes` budget (`fmt` 15, `lint` 30, `test` 45, `contract` 20, `windows` 60, `deny` 15, `ci-gate` 10) so a hung test cannot occupy a runner for the six-hour platform default. All third-party actions are pinned to commit SHAs with a `# <tag>` comment; `python3 scripts/ci_verify_packaging.py --check-workflows` rejects mutable refs such as `@master` or `@v7` and workflow lines that nest two mappings on one line (GitHub reports those only after a push), and Dependabot's weekly `github-actions` group re-pins the SHAs.

The `contract` job runs only on `ubuntu-24.04` and is additive: it does not gate `ci-gate` and does not change what `cargo test --workspace` needs. It installs every tool at a recorded pin — `rust-analyzer` and `rustfmt` as components of the pinned `dtolnay/rust-toolchain`, `@modelcontextprotocol/server-everything@2.4.0` on Node 24 through `actions/setup-node`, and `otelcol-contrib` 0.166.0 (linux/amd64 tarball SHA-256-verified before extraction and cached by version) — then runs `python3 scripts/contract_tests.py --all`. That script discovers suites as `crates/*/tests/*contract*_spec.rs`, sets `TEKVRA_CONTRACT_TESTS=1`, runs each with `--ignored --test-threads=1 --nocapture`, streams the output, and fails on the first failing suite or when no test executed at all. A missing tool is a counted `contract: skipping …` line, never a failure of an unrelated test. `python3 scripts/contract_tests.py --check` lists each tool's path and version (or `missing`) and always exits 0; `--versions` prints the pinned collector digest/URL and the everything-server version.

## 1b. Checksum-Verified Installers

`install.sh` (Linux/macOS, POSIX bash) and `install.ps1` (Windows PowerShell) install the release binary:

1. Detect host OS/architecture and select the matching release archive (`tekvra-<tag>-<target>.tar.gz|zip`; Windows `ARM64` hosts probe for a native `aarch64-pc-windows-msvc` archive and fall back cleanly to `x86_64-pc-windows-msvc`, which ARM64 Windows executes via Prism emulation — override with `TEKVRA_FORCE_TARGET`).
2. Download the archive **and** `SHA256SUMS.txt` from the release assets.
3. Verify the archive digest against `SHA256SUMS.txt`; any mismatch aborts with a non-zero exit status **before** placing a binary into the install prefix.
4. Extract the binary from the nested `tekvra-<tag>-<target>/` bundle directory produced by `ci_verify_packaging.py --package-release` (flat-root archives are supported as a fallback) and install `tekvra` into `$TEKVRA_INSTALL_PREFIX/bin` (default `~/.local/bin` on POSIX, `%LOCALAPPDATA%\Programs\tekvra\bin` on Windows).

Environment knobs: `TEKVRA_VERSION` (tag, default `v0.1.1`), `TEKVRA_INSTALL_PREFIX`, `TEKVRA_FORCE_TARGET` (Windows target override), and `TEKVRA_DOWNLOAD_PREFIX` (override the release base URL; supports `file://` for offline smoke tests, e.g. the mismatch-rejection tests in `crates/tekvra-cli/tests/cli_spec.rs` — the POSIX test packages its fixture through `ci_verify_packaging.py --package-release` so installer/layout drift fails in CI, and a `#[cfg(windows)]` sibling smoke-tests `install.ps1`).

## 1c. Gating a Push on a Probe Branch (`scripts/ci_gate.py`)

`#[cfg(windows)]` code cannot be compiled locally, so the Windows job is the first place a Windows-only compile or lint error shows up. `scripts/ci_gate.py` (Python 3 standard library only) keeps those errors off `main`:

```bash
python3 scripts/ci_gate.py local              # the locally runnable gates, in CI order (--fast skips the tests)
python3 scripts/ci_gate.py probe --push-main  # HEAD -> ci/probe/<branch>, wait for CI, push main when green
python3 scripts/ci_gate.py watch --sha <sha>  # wait for the run of an already-pushed commit
```

Pushes to `ci/probe/**` run the full gate; a second probe from the same local branch force-pushes the same `ci/probe/<branch>` and cancels the superseded run. Red runs print each failed job with its failed steps, the failing `test <name> ... FAILED` lines, and compiler `error` lines; the probe branch is deleted after a green run and kept after a red one. Probe when `git diff origin/main...HEAD` touches `cfg(windows)`, `cfg(not(windows))`, or `target_os = "windows"` lines; a direct `git push origin main` stays valid for everything the local gates cover. The script reads a token from `GITHUB_TOKEN`/`GH_TOKEN` or from the stored `https://github.com` git credential.

## 2. Tagged Multi-Target Release CD (`.github/workflows/release.yml`)

Triggered on `v*` tags (e.g., `git tag v0.1.0 && git push origin v0.1.0`) or manually via `workflow_dispatch`:

1. **`validate`**: Resolves a working Python 3 interpreter (`python3` or `python`, probing `--version` so Windows Store alias stubs are rejected) and runs `ci_verify_packaging.py --verify-tag "$TAG"` to enforce exact parity between the Git tag (`vX.Y.Z`) and `[workspace.package].version` in `Cargo.toml`, `#![forbid(unsafe_code)]`, and `Apache-2.0` attribution completeness (`LICENSE`, `NOTICE.md`, `THIRD_PARTY_LICENSES/`). The tag's version must also have a dated section in `CHANGELOG.md`, and the README install section plus this document's "Cutting a Release" checklist must still match `release.yml` (targets, asset names, release jobs) — the release-docs parity guard runs inside the same `--verify-tag` call.
2. **`verify-ci`**: Reuses `./.github/workflows/ci.yml` on the exact release commit before compiling release artifacts.
3. **`build`** (Linux): Compiles `--locked --profile release-lto` binaries for the two Linux targets inside `quay.io/pypa/manylinux_2_28_x86_64` / `manylinux_2_28_aarch64` containers (glibc 2.28), so the archives start on RHEL 8, Debian 11, Ubuntu 20.04, and newer. The `ubuntu-24.04` / `ubuntu-24.04-arm` runners only host the container; the native smoke test and the packager run inside it. Each target produces an archive, a `.sha256` sidecar, and a `release-<target>` artifact:
   - `x86_64-unknown-linux-gnu` (`.tar.gz`)
   - `aarch64-unknown-linux-gnu` (`.tar.gz`)
4. **`build-native`** (macOS, Windows): The same build, smoke, package, and upload steps on the platforms' own runners, unchanged from before the Linux baseline move:
   - `x86_64-apple-darwin` (`.tar.gz`, `macos-latest`, no smoke)
   - `aarch64-apple-darwin` (`.tar.gz`, `macos-latest`)
   - `x86_64-pc-windows-msvc` (`.zip`, `windows-latest`)
   - `aarch64-pc-windows-msvc` (`.zip`, `windows-11-arm`)
5. **`publish`**: Verifies `SHA256SUMS.txt` and publishes archives, checksums, and generated release notes to GitHub Releases with scoped `contents: write` permission. The manifest is assembled from the six sidecars with carriage returns stripped (`cat *.sha256 | tr -d '\r'`): Windows text-mode writes once put CRLF into the Windows sidecars, which `sha256sum -c` on coreutils older than 9 reads as part of the file name. The packager now writes every sidecar as bytes; the `tr` keeps the manifest honest even if another sidecar source appears.

   **Dry run**: `gh workflow run release.yml --ref main -f version_tag=<current Cargo.toml version>` executes `validate`, `verify-ci`, and the full `build` / `build-native` matrix (both ARM runners included) on `main` without tagging anything; `publish` is skipped because the ref is not a `v*` tag. Use it to prove the release toolchain (notably `aws-lc-sys` inside the manylinux container and on ARM) before tagging.

The `build` job resolves the same portable `python3`/`python` interpreter before invoking the packager: on `windows-latest` (Git Bash) the bare `python3` name resolves to the Microsoft Store alias stub, so both candidates are probed with `--version` and the first working interpreter wins.

## 2b. Cutting a Release

The tag push is a manual maintainer action: `release.yml` publishes whatever `v*` tag is pushed, and its `validate` job refuses a tag whose version has no dated `CHANGELOG.md` section. Follow the steps in order — each names what it proves. The first release is `v0.1.0`.

1. **Decide the version.** The tag must be `v` + `[workspace.package].version` in `Cargo.toml`; the first tag is `v0.1.0`. Any other version needs a workspace bump in its own change first, because `--verify-tag` enforces the parity.
2. **Write the changelog section.** Add `## [X.Y.Z] - YYYY-MM-DD` (date = the day of the tag) to `CHANGELOG.md`, with the breaking change as the first bullet under `### Changed`. Then `python3 scripts/ci_verify_packaging.py --verify-tag vX.Y.Z` must print its `ok:` line: tag/workspace parity, the changelog section, and the README / release-checklist parity.
3. **Run the local gates:** `python3 scripts/ci_gate.py local` runs the package audit (including `--check-workflows`) plus fmt, clippy, and the workspace tests in CI order. When the diff touches `cfg(windows)` lines, gate the push with `python3 scripts/ci_gate.py probe --push-main` instead of step 4.
4. **Push and wait:** `git push origin main`, then `python3 scripts/ci_gate.py watch --sha $(git rev-parse HEAD)` reports `gate passed` for that exact commit.
5. **Dry run** (recommended before a first tag or after toolchain, container, or target changes): `gh workflow run release.yml --ref main -f version_tag=vX.Y.Z`, then `gh run list --workflow release.yml --limit 1 --json databaseId,conclusion` shows `validate`, `verify-ci`, the two `build`, four `build-native`, and six `desktop` jobs green and `publish` skipped. Download the two Linux `release-<target>` artifacts and confirm the baseline held: `objdump -T tekvra | grep -o 'GLIBC_[0-9.]*' | sort -u` (or `readelf -V` for the arm64 archive) names nothing above `GLIBC_2.28`, and each `.sha256` sidecar is LF-only (`od -c` shows no `\r`).
6. **Tag the green commit and push the tag:** `git tag -a vX.Y.Z -m "Tekvra vX.Y.Z" <sha>` and `git push origin vX.Y.Z`. The tag push is the publish trigger.
7. **Watch the `Release` run:** `gh run list --workflow release.yml --limit 1 --json databaseId,url`, then `gh run watch <id> --exit-status`. The workflow's jobs (`validate:`, `verify-ci:`, `build:`, `build-native:`, `desktop:`, `publish:`) run in that order, with `build`, `build-native`, and `desktop` in parallel. `desktop` builds the same-commit sidecar, runs `cargo tauri build --features shell`, and packages each target's installers as `tekvra-desktop-<tag>-<target>.<ext>` (`deb` on Linux, `dmg` on macOS, `msi` and NSIS `exe` on Windows) with `.sha256` sidecars.
8. **Verify assets and checksums:** `gh release view vX.Y.Z --json assets -q '.assets[].name'` lists exactly 13 CLI assets (six archives, six `.sha256` sidecars, `SHA256SUMS.txt`) plus the desktop installer set for each of the six targets; `gh release download vX.Y.Z --dir dist/verify` and `cd dist/verify && sha256sum -c SHA256SUMS.txt` (macOS: `shasum -a 256 -c SHA256SUMS.txt`) prints six `OK` lines for the CLI archives. The manifest is LF-only on every platform, so coreutils 8.32 and newer verify it as is.
9. **Set the release body from the changelog** (from a checkout of the tag): `python3 scripts/ci_verify_packaging.py --release-notes vX.Y.Z > dist/notes-vX.Y.Z.md`, then `gh release edit vX.Y.Z --notes-file dist/notes-vX.Y.Z.md`, then confirm the body is exact:

   ```bash
   [ "$(gh release view vX.Y.Z --json body -q .body)" = "$(python3 scripts/ci_verify_packaging.py --release-notes vX.Y.Z)" ] \
     && echo "release body matches CHANGELOG.md"
   ```

10. **Install from the published release** with the README one-liners — the only check of the real download URLs. Afterwards, new work is recorded under `[Unreleased]` in `CHANGELOG.md`.

**Failure handling.** A red `validate` means the tag does not match the tree (version, changelog, or docs): fix on `main`, delete the tag locally and on the remote (`git tag -d vX.Y.Z`, `git push origin :refs/tags/vX.Y.Z`), and re-tag the fixed commit. A red `build` or `publish` after the release exists is never fixed by moving the tag: fix on `main` and cut the next patch version. A run that failed on a known runner flake is rerun with `gh run rerun <id> --failed`.

## 2c. Flake Watch (`.github/workflows/flake-watch.yml`)

Nightly at 03:17 UTC and on demand (`workflow_dispatch`, `iterations` input, default 5), the workspace tests run `iterations` times on `ubuntu-24.04`, `macos-latest`, and `windows-latest`. `scripts/flake_watch.py` collects every `test <name> ... FAILED` line, writes a per-test `failed/N` table to the job summary, and fails the job when any iteration failed. A test failing N/N is a deterministic platform bug the regular gate should have caught; one failing only some iterations is a flake to fix at the root, not to retry.

## 3. Running Packaging & Workflow Checks Locally

```bash
# Audit Cargo manifests, Apache-2.0 attribution, and GitHub Actions workflows
python3 scripts/ci_verify_packaging.py --check-workflows

# List the real-implementation contract tools (path + version, or `missing`); always exits 0
python3 scripts/contract_tests.py --check

# Run the contract suites (--only filters by test-binary name; --all is what CI runs)
python3 scripts/contract_tests.py --only lsp
python3 scripts/contract_tests.py --all

# Verify tag parity against Cargo.toml
python3 scripts/ci_verify_packaging.py --verify-tag v0.1.1

# Print the CHANGELOG.md section for a tag verbatim (GitHub Release body)
mkdir -p dist && python3 scripts/ci_verify_packaging.py --release-notes v0.1.1 > dist/notes-v0.1.1.md

# Dry-run local release archive packaging + SHA-256 generation
cargo build --locked --release --bin tekvra
python3 scripts/ci_verify_packaging.py \
  --package-release \
  --version v0.1.1 \
  --target x86_64-unknown-linux-gnu \
  --binary target/release/tekvra \
  --out-dir target/dist-smoke
```
