Work only in C:\Users\TCDev\dev\rs3code-wt\codex-sessions on branch parity/codex-sessions.

# Task 02: Codex app-server sessions

Goal: bring the Rust server (crates/rs3-server) to the same behaviour as the TypeScript server (apps/server/src) for this area.
The parity matrix is docs/rust-parity.md. Status meanings are there: done, partial, empty stub, missing.

## Rows to turn "done"

- Provider row "Codex": move from codex exec to the Codex app-server protocol, matching the TS Codex driver:
  streaming items, tool calls, plans, approvals and runtime requests, user-input questions, interrupts that stop the
  running turn, resume, model catalog and usage limits.
- message.dispatch for Codex threads: attachments, steering, queued messages (the command plumbing itself is area 01;
  implement the provider side and keep the interface small).
- Feature rows: Approvals and runtime requests; Interrupt / stop running turn.
  Use docs/rust-parity.md for the exact row list and current status. Implement the real behaviour from the TS source and
  packages/contracts. No empty stubs, no fixed placeholder responses, no "unimplemented" defects for these rows.

## Where to work

Main files: crates/rs3-server/src/providers/codex_app_server.rs (new), threads.rs.
To keep merges easy, put new code in your own module file(s) and keep edits to shared files small:
rpc.rs and http.rs should only gain short dispatch lines that call your module; main.rs only gains mod lines.
Shared files touched by every area: crates/rs3-server/src/rpc.rs, http.rs, main.rs, Cargo.toml, docs/rust-parity.md.

## Done criteria

- Every row above is really implemented, with Rust tests for the new behaviour.
- Run `cargo build --release --manifest-path crates/rs3-server/Cargo.toml` and
  `cargo test --release --manifest-path crates/rs3-server/Cargo.toml`. If the UI or other TypeScript is touched, also run
  the pnpm checks (format, lint, typecheck); pnpm is in C:\Users\TCDev\dev\rs3code-tools if it is not on PATH.
- If anything fails, fix it and run again. Repeat until everything is green. Do not finish with a failing build or test.
- Update docs/rust-parity.md: set your finished rows to done (or partial with a precise note). Change only your rows.
- Commit on parity/codex-sessions. Do not push; the reviewer merges.

## Rules

- Do not copy any code from jasonkneen/r3code (AGPL). Reference only.
- Code may be borrowed from Ferrum (ttulttul/Ferrum, MIT). Any copied Ferrum code, even partial, needs its MIT notice in THIRD_PARTY_LICENSES.
- Do not print, log or commit secrets, tokens or credentials. Do not touch C:\Users\TCDev\.t3.
- Never force-push. Do not switch branches. Do not modify other worktrees.
- Do not add Italian UI strings. Do not mention Ferrum or r3code in README or UI.
- Finish with a short summary: rows done, test results, and anything left.

## Possible conflicts

May conflict with: 01 (dispatch plumbing), 04 (provider status checks).
All areas touch rpc.rs, main.rs and docs/rust-parity.md in small ways, so expect small merge conflicts there.
