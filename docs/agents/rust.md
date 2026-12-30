# Rust Posture (`rs3code`)

This file records the repository's Rust posture for agents and reviewers.

## Facts

| Fact | Value |
| --- | --- |
| Edition | `2021` (`crates/rs3-server`, `apps/desktop/src-tauri`) |
| MSRV | unset (verified on `rustc 1.100.1` / `clippy 0.1.100`) |
| Async runtime | `tokio` (`rt-multi-thread`) in `rs3-server` |
| `no_std` posture | `std` only (server binary + Tauri v2 desktop shell) |
| Unsafe policy | Allowed with review and `// SAFETY:` comments (`crates/rs3-server/src/local_synthesis.rs` loads the native `audio.cpp` library over FFI; `apps/desktop/src-tauri/src` has no `unsafe`). |

## Crates

- `crates/rs3-server`: binary crate (`[[bin]] name = "rs3-server"`, `publish = false`). Experimental Rust replacement for the TypeScript server behind `RS3_SERVER`.
- `apps/desktop/src-tauri`: Tauri v2 desktop shell (`rs3code` / `rs3code_lib`).

## Commands

```powershell
# Format check (do not reformat unrelated files)
cargo fmt --check --manifest-path crates/rs3-server/Cargo.toml

# Lint
cargo clippy --release --all-targets --manifest-path crates/rs3-server/Cargo.toml

# Tests (note: --release takes ~8-12 min on cold/full rebuild due to thin LTO + codegen-units=1)
cargo test --release --manifest-path crates/rs3-server/Cargo.toml

# Build server binary
cargo build --release --manifest-path crates/rs3-server/Cargo.toml

# Tauri desktop check (requires resources/server staged by apps/desktop/scripts/prepare-sidecar.mjs)
cargo check --manifest-path apps/desktop/src-tauri/Cargo.toml
```

`--all-features` is not used; `rs3-server` has no optional Cargo features.

## Porting & License Rules

- `rs3-server` targets parity with the TypeScript server (`apps/server/src`) and T3 Code contracts.
- **Ferrum** (`ttulttul/Ferrum`, **MIT**) may be used as a reference or adapted with its MIT notice preserved in `THIRD_PARTY_LICENSES`.
- **r3code** (`jasonkneen/r3code`, **AGPL-3.0**) is design-reference only — do not copy code.
- Never touch `C:\Users\TCDev\.t3` in tests; always use an isolated temp `T3CODE_HOME`.

## Verification Tools (Opt-in, Not Installed by Setup)

- `cargo audit` (advisories)
- `cargo udeps` (unused dependencies)
- `cargo miri test` (only relevant for `unsafe` code paths)

## Lint Policy

- Do not add `#![deny(warnings)]` in crate source.
- Fix warnings in files you touch; prefer `#[expect(lint, reason = "...")]` over `#[allow]` when suppressing narrowly.
- Proposed `[lints]` block for `crates/rs3-server/Cargo.toml` is kept opt-in so existing untouched files stay green until cleaned up:
  - `unsafe_op_in_unsafe_fn = "deny"`
  - `clippy::undocumented_unsafe_blocks = "deny"`
  - `clippy::missing_safety_doc = "deny"`
  - `clippy::unwrap_used = "deny"` / `clippy::expect_used = "deny"` (test carve-outs are already in `clippy.toml`)
  - `clippy::allow_attributes_without_reason = "deny"`
  - `clippy::map_err_ignore = "deny"`
  - `clippy::multiple_unsafe_ops_per_block = "deny"`
