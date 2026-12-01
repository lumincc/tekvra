# Attribution and Notice

Tekvra is licensed under the Apache License, Version 2.0. See [LICENSE](LICENSE) for the full license text.

Tekvra is an independent project and is not affiliated with or endorsed by Maki, Caudra, or OpenAI.

## Adapted and Referenced Upstream Material

1. **Maki** (`https://github.com/tontinton/maki`), copyright (c) 2026 Tony Solomonik, licensed under the MIT License. Tekvra builds upon architectural patterns and adapted Tokio/TUI/Luau runtime concepts from Maki. Verbatim license preserved in `THIRD_PARTY_LICENSES/Maki.txt`.
2. **Caudra** (`https://github.com/caudra/caudra`), copyright (c) 2026 Thorsten Born, licensed under the Apache License, Version 2.0 (with historical MIT portions). Tekvra adapts configuration migration, native tool routing, steering/goal evaluation, and opt-in Lua plugin governance designs from Caudra. Verbatim license preserved in `THIRD_PARTY_LICENSES/Caudra.txt` and `THIRD_PARTY_LICENSES/Maki.txt`.
3. **Workcell** (`workcell/` in Caudra), copyright The Workcell MCP authors, licensed under the Apache License, Version 2.0. Tekvra adapts `apply_patch` (`patch.rs`), shell output filtering, and content-addressed workspace file snapshot designs from Workcell. Verbatim license preserved in `THIRD_PARTY_LICENSES/Workcell.txt`.
4. **RTK** (`https://github.com/rtk-ai/rtk`), copyright 2026 RTK AI Labs, licensed under the Apache License, Version 2.0. Command-aware shell output filter rule conventions are preserved under Apache-2.0 in `THIRD_PARTY_LICENSES/RTK.txt`.
5. **Monty** (`https://crates.io/crates/monty`), copyright (c) Pydantic Services Inc., licensed under the MIT License. Preserved in `THIRD_PARTY_LICENSES/Monty.txt`.
6. **models.dev** (`https://github.com/anomalyco/models.dev`), copyright (c) 2025 models.dev, licensed under the MIT License. Preserved in `THIRD_PARTY_LICENSES/ModelsDev.txt`.

Tekvra intentionally excludes copyleft assets (including `rhai.sublime-syntax` and CC-BY-SA documentation files). MPL-2.0 is admitted only for the unmodified crates listed below, as named exceptions in `deny.toml`; `scripts/ci_check_mpl_runtime.py` enforces that only `option-ext` is linked into a shipped binary.

## Unmodified MPL-2.0 Components (desktop crate)

All five are dependencies of the `tekvra-desktop` crate's Tauri 2.13 stack, taken unmodified from crates.io at the versions pinned in `Cargo.lock`. Their source is available from crates.io (`https://crates.io/crates/<name>/<version>`) under the Mozilla Public License 2.0, whose text is preserved in `THIRD_PARTY_LICENSES/MPL-2.0.txt`.

| Crate | Version | How it is reached | Linked into a shipped binary |
| --- | --- | --- | --- |
| `cssparser` | 0.38.0 | `tauri-codegen`/`tauri-macros` and `tauri-build` → `tauri-utils` (`html-manipulation`) → `dom_query` | no (build-time / proc-macro side) |
| `cssparser-macros` | 0.7.1 | `cssparser` | no (proc-macro side) |
| `selectors` | 0.41.0 | `dom_query` → `selectors` → `cssparser` | no (build-time / proc-macro side) |
| `dtoa-short` | 0.3.5 | `cssparser` | no (build-time / proc-macro side) |
| `option-ext` | 0.2.0 | `tauri` → `dirs` → `dirs-sys` → `option-ext` | **yes** (runtime dependency of `dirs-sys`) |
