# rs3code Rust parity tasks

Each task is a self-contained prompt for an interactive Codex session. Every task has its own git worktree and branch off phase-1d-parity.

Open Codex in a worktree with:

    cd C:\Users\TCDev\dev\rs3code-wt\<area>; codex -m gpt-6.2-sol -c model_reasoning_effort=medium

Then paste the matching prompt file.

## Tasks

| #   | Prompt file                   | Worktree                                              | Branch                         | Area                                                                    |
| --- | ----------------------------- | ----------------------------------------------------- | ------------------------------ | ----------------------------------------------------------------------- |
| 01  | 01-orchestration-commands.md  | C:\Users\TCDev\dev\rs3code-wt\orchestration-commands  | parity/orchestration-commands  | Orchestration commands and thread queries                               |
| 02  | 02-codex-sessions.md          | C:\Users\TCDev\dev\rs3code-wt\codex-sessions          | parity/codex-sessions          | Codex app-server sessions                                               |
| 03  | 03-claude-provider.md         | C:\Users\TCDev\dev\rs3code-wt\claude-provider         | parity/claude-provider         | Claude provider                                                         |
| 04  | 04-providers-other.md         | C:\Users\TCDev\dev\rs3code-wt\providers-other         | parity/providers-other         | Other providers and provider management                                 |
| 05  | 05-server-core.md             | C:\Users\TCDev\dev\rs3code-wt\server-core             | parity/server-core             | Settings, keybindings, diagnostics, auth streams and server maintenance |
| 06  | 06-http-auth.md               | C:\Users\TCDev\dev\rs3code-wt\http-auth               | parity/http-auth               | HTTP auth, pairing, OAuth/MCP authorization and connect endpoints       |
| 07  | 07-git-worktrees.md           | C:\Users\TCDev\dev\rs3code-wt\git-worktrees           | parity/git-worktrees           | Git, VCS, worktrees, source control and project cloning                 |
| 08  | 08-automations-suggestions.md | C:\Users\TCDev\dev\rs3code-wt\automations-suggestions | parity/automations-suggestions | Scheduled tasks, prompt suggestions and discovered servers              |
| 09  | 09-workspace-files.md         | C:\Users\TCDev\dev\rs3code-wt\workspace-files         | parity/workspace-files         | Projects, workspace folders, files, attachments and editor              |
| 10  | 10-pull-requests-issues.md    | C:\Users\TCDev\dev\rs3code-wt\pull-requests-issues    | parity/pull-requests-issues    | Pull requests, issues and review diffs                                  |
| 11  | 11-preview-devices-voice.md   | C:\Users\TCDev\dev\rs3code-wt\preview-devices-voice   | parity/preview-devices-voice   | Preview browser, devices and voice                                      |
| 12  | 12-integrations.md            | C:\Users\TCDev\dev\rs3code-wt\integrations            | parity/integrations            | Peer links, handoff, guest shares, MCP and workflows                    |

## Parallel runs

All 12 tasks can run in parallel, because each works in its own worktree and branch.
Merging will still need conflict resolution in the shared files (rpc.rs, http.rs, main.rs, Cargo.toml, docs/rust-parity.md).
Pairs most likely to conflict beyond those files:

- 01 orchestration-commands and 02 codex-sessions (threads.rs, message dispatch, interrupts)
- 02 codex-sessions, 03 claude-provider and 04 providers-other (provider registry and dispatch)
- 05 server-core and 06 http-auth (auth)
- 07 git-worktrees and 09 workspace-files, and 07 and 10 pull-requests-issues
- 08 automations-suggestions and 11 preview-devices-voice (preview.stopLocalServer, discovered servers)
- 06 http-auth and 12 integrations (MCP OAuth)

Suggested merge order: 01, 02, 03, 04, 05, 06, 07, 09, 08, 11, 10, 12.
