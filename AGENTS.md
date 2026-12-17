# AGENTS.md

Repository guidance for AI coding agents working on `gpui-task-manager` (AGPL-3.0-or-later).

## Repository Layout

- **Root Cargo workspace** (`Cargo.toml`):
  - `crates/tm-core`: platform-independent domain models, metrics, query/sort/filter, export, redaction, sanitization.
  - `crates/tm-platform`: OS-specific process and system metrics adapters (`sysinfo`, `rustix`).
  - `crates/tm-viewmodel`: shared UI state, filter/IME state, and `Settings` schema (`tm-viewmodel::Settings`).
  - `app`: native GPUI desktop application (`gpui-kit` / `gpui-pre`).
  - `agent`: local read-only HTTP telemetry agent for the browser shell.
- **Separate Cargo workspace** (`web/Cargo.toml`): GPUI Web / WASM read-only browser shell (`trunk`). Always run `fmt`, `clippy`, `test`, `vet`, `machete`, and `doc` against both root and `web/`.
- **Frozen PoC snapshots** (`poc-wasm/`, `poc-crates/`): historical runtime-proof artifacts. Do not modify or bump dependencies there unless explicitly requested.

## Non-Negotiable Guardrails

1. **No `unsafe` code**: keep `forbid(unsafe_code)` intact and pass `-D clippy::undocumented_unsafe_blocks`.
2. **GPUI version pinning (ADR-001)**: `gpui*` crates are pinned deliberately; do not auto-bump them without an explicit upgrade task.
3. **Supply-chain honesty**: `supply-chain/` (`cargo-vet`) uses `baseline-unreviewed` exemptions for drift detection. Never fabricate `audited` or `safe-to-deploy` entries.
4. **Public repository hygiene**: do not commit secrets, personal hostnames, or unredacted screenshots (use `--demo` or `--redact`).
5. **Process signal safety**: preserve PID 1 / self-PID guards, PID + start-time reuse checks, and confirmation dialogs for signal actions.

## Verification Loop

Run the unified verification script before opening a PR:

```bash
bash scripts/check.sh
```

For quick iteration when optional tools (`cargo-deny`, `cargo-vet`, `cargo-machete`, `markdownlint`) are unavailable:

```bash
bash scripts/check.sh --fast
```

Keep Markdown documentation compliant with `.markdownlint.json` (same scope as `.github/workflows/ci.yml` and `scripts/check.sh`).

## Key Entrypoints

- [README.md](README.md): quickstart, features, and native/web build commands.
- [DESIGN.md](DESIGN.md): architecture, ADRs, and theme/UI specifications.
- [SECURITY.md](SECURITY.md): threat model and vulnerability reporting.
- [notes/index.md](notes/index.md): verification records, IME/WASM notes, and audit logs.
- [scripts/check.sh](scripts/check.sh): local mirror of CI gates.
