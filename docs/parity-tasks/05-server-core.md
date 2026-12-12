Work only in C:\Users\TCDev\dev\rs3code-wt\server-core on branch parity/server-core.

# Task 05: Settings, keybindings, diagnostics, auth streams and server maintenance

Goal: bring the Rust server (crates/rs3-server) to the same behaviour as the TypeScript server (apps/server/src) for this area.
The parity matrix is docs/rust-parity.md. Status meanings are there: done, partial, empty stub, missing.

## Rows to turn "done"

- server.upsertKeybinding, server.removeKeybinding, server.reportClientActivity, subscribeServerLifecycle, subscribeAuthAccess.
- server.getTraceDiagnostics, getProcessDiagnostics, getHostResources, getProcessResourceHistory,
  getResourceTelemetryHistory, retryResourceTelemetry, checkOtlpEndpoint, subscribeResourceTelemetry.
- server.runStorageCleanup, getStorageCleanupReport, getDatabaseStorage, reclaimDatabaseSpace, signalProcess.
- server.getNpmRelease, server.updateServer, server.updateServerWithProgress, server.commitDesktopUpdate.
- server.getUsageSummary, server.refreshUsageRates, server.prepareTriage, server.checkSecretSource, secrets.answerRequest,
  agentFeedback.answerRequest, tools.list, tools.agentMcpServers, cloud.getRelayClientStatus, cloud.installRelayClient.
- HTTP: GET /.well-known/t3/desktop-readiness, POST /api/observability/v1/traces.
  Use docs/rust-parity.md for the exact row list and current status. Implement the real behaviour from the TS source and
  packages/contracts. No empty stubs, no fixed placeholder responses, no "unimplemented" defects for these rows.

## Where to work

Main files: crates/rs3-server/src/server_core.rs (new), settings.rs.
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
- Commit on parity/server-core. Do not push; the reviewer merges.

## Rules

- Do not copy any code from jasonkneen/r3code (AGPL). Reference only.
- Code may be borrowed from Ferrum (ttulttul/Ferrum, MIT). Any copied Ferrum code, even partial, needs its MIT notice in THIRD_PARTY_LICENSES.
- Do not print, log or commit secrets, tokens or credentials. Do not touch C:\Users\TCDev\.t3.
- Never force-push. Do not switch branches. Do not modify other worktrees.
- Do not add Italian UI strings. Do not mention Ferrum or r3code in README or UI.
- Finish with a short summary: rows done, test results, and anything left.

## Possible conflicts

May conflict with: 06 (auth HTTP endpoints).
All areas touch rpc.rs, main.rs and docs/rust-parity.md in small ways, so expect small merge conflicts there.
