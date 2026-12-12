# Rust server plan (rs3code)

rs3code keeps the existing React web UI and the Tauri desktop shell from phase 0.
Phase 1 replaces the TypeScript server (`apps/server`) with a Rust server,
one protocol area at a time, while the web client keeps working unchanged.

## Goals

- Same desktop bootstrap contract: the shell spawns the server and writes one
  `DesktopBackendBootstrap` JSON line to its stdin (`--bootstrap-fd 0`).
- Same HTTP surface: `/.well-known/t3/environment`, `/api/auth/*`,
  `/oauth/token`, static UI from `dist/client`.
- Same WebSocket RPC (`/ws?wsTicket=...&orchestrationProtocol=2`, Effect RPC JSON).
- Same data directory layout and SQLite schema (`<t3Home>/userdata/statev2.sqlite`,
  `settings.json`, `secrets/server-signing-key.bin`, `environment-id`), so a
  user can switch servers without losing data.
- Session tokens use the same format as the TypeScript server:
  `<base64url(JSON claims)>.<base64url(HMAC-SHA256(payload))>`, keyed by the
  shared signing key file.

## Switch

The shell starts the TypeScript server by default. Setting `RS3_SERVER=rust`
makes it start the Rust server instead. The Rust binary is located through
`RS3CODE_RUST_SERVER_PATH`, next to the app executable, in the bundled
`resources/rust-server` folder, or in `crates/rs3-server/target/{release,debug}`.
The UI assets are still staged with the TypeScript sidecar and passed through
`RS3_STATIC_DIR`.

The TypeScript server stays the default until the Rust server reaches parity.

## Milestones

| Area                                                                                    | Status                                                               |
| --------------------------------------------------------------------------------------- | -------------------------------------------------------------------- |
| Crate, listener, bootstrap envelope                                                     | done (milestone 1)                                                   |
| Environment descriptor, static UI                                                       | done (milestone 1)                                                   |
| Auth: browser session, token exchange, websocket ticket, cookies                        | done (milestone 1)                                                   |
| SQLite: fresh schema identical to the TypeScript server (135 migrations)                | done (milestone 1)                                                   |
| Settings: read, update, persistence                                                     | done (milestone 1), patch operations partly                          |
| `server.getConfig`, `server.probe`, `subscribeServerConfig`, `subscribeServerLifecycle` | done (milestone 1); config is a captured template with runtime paths |
| Shell snapshot from the database (projects, V2 threads)                                 | read-only (milestone 1), no live updates                             |
| Orchestration commands and thread streams                                               | not started                                                          |
| Projects and files (`projects.*`, `filesystem.*`)                                       | not started                                                          |
| Git / VCS (`vcs.*`, `subscribeVcsStatus`)                                               | not started                                                          |
| Terminals (`terminal.*`)                                                                | not started                                                          |
| Provider sessions (agents, turns, streaming)                                            | not started                                                          |
| Pull requests, issues, workflows, devices, previews                                     | not started                                                          |

Unimplemented RPCs answer with an Effect RPC defect exit, so the client sees an
error instead of hanging. Their names are logged to `server.log`.

## Known gaps in milestone 1

- Provider statuses in `server.getConfig` come from the template (all not ready);
  skills lists are empty.
- The shell snapshot does not push `thread.updated` / `project.updated` events.
- Existing databases are opened as-is. A database written by an older
  TypeScript server version is not migrated by the Rust server.
- DPoP-bound tokens are accepted only by signature, without proof verification.
