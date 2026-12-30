# Rust server parity matrix

Baseline for branch `phase-1d-parity`, generated from the TS server source (`apps/server/src`), the contracts (`packages/contracts/src/rpc.ts`, `orchestrationV2.ts`, `environmentHttp.ts`, `project.ts`) and `crates/rs3-server/src`.

Status values:

- **done**: Rust implements the behaviour of the TS server.
- **partial**: Rust answers, but only part of the TS behaviour is implemented (counted as not done).
- **empty stub**: Rust answers with a fixed empty/null/disabled value so the client does not error.
- **missing**: Rust has no implementation (RPC answers with an "unimplemented" defect; HTTP returns 404).

The cloud relay endpoints in `packages/contracts/src/relay.ts` belong to the hosted relay service, not the local server, and are not listed.

## Summary

| Area                                                   | Items | done | partial | empty stub | missing |
| ------------------------------------------------------ | ----- | ---- | ------- | ---------- | ------- |
| RPC methods and streams                                | 284   | 279  | 5       | 0          | 0       |
| HTTP endpoints                                         | 99    | 97   | 2       | 0          | 0       |
| Orchestration commands (orchestration.dispatchCommand) | 65    | 56   | 9       | 0          | 0       |
| Project mutations                                      | 3     | 3    | 0       | 0          | 0       |
| Providers                                              | 10    | 10   | 0       | 0          | 0       |
| Feature areas                                          | 24    | 22   | 2       | 0          | 0       |
| **Total**                                              | 485   | 467  | 18      | 0          | 0       |

100% parity means every row below is **done** and verified on the PC.

## RPC methods and streams

| Method                                      | Kind    | Rust status | Notes                                                                                                                                                                                                                                                       |
| ------------------------------------------- | ------- | ----------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| server.upsertKeybinding | request | done | keybindings.json overrides merged with defaults; compact overrides when digest matches |
| server.removeKeybinding | request | done | removes a custom rule and returns the resolved or compact snapshot |
| server.probe | request | done | returns serverTime |
| server.getConfig | request | done | Reports live Claude checks after initial probe, applies the Codex model catalog, and live-checks Cursor, Fx, OpenCode, Antigravity, Kiro, Pi, Muse and ACP registry agents. |
| server.refreshProviders | request | done | Refreshes the Codex model catalog and allowed account limits, Claude version, auth, models and usage from the CLI, including usage-only refresh and workspace probes, and re-runs live probes for the other providers with instance-scoped refresh and modelCatalogOnly/limitsOnly empty replies. |
| server.getProviderRuntimeModeLimits | request | done | Checks Claude Auto mode restrictions in settings and reads workspace settings for the requested instance and cwd; returns the modes that cannot run there. |
| server.updateProvider | request | done | Resolves the owning installer, serializes updates across requests and local servers, checks compatibility, publishes progress, and probes the installed version again. |
| provider.consumeResetCredit | request | done | Claude can inspect and consume usage reset credits; Codex redeems through app-server; other drivers return the TS "does not bank reset credits" error. |
| provider.auth.start | request | done | Claude starts CLI login with subscription, Console and SSO methods; other supported drivers start Cursor, Antigravity, Codex and ACP sign-in; drivers with no T3 flow return a typed setup error. |
| provider.auth.respond | request | done | Claude browser interactions need no in-band response and return a typed setup error for one; other drivers accept credential and browser responses for the owning session. |
| provider.auth.complete | request | done | Claude passes the one-time code to the CLI over stdin and verifies sign-in; other drivers verify the callback URL, refresh provider status and mark the flow succeeded. |
| provider.chatgpt.reconnect-profile | request | done | reads the stored Codex ChatGPT profile from auth.json |
| provider.chatgpt.import-profile | request | done | stores a transferred ChatGPT profile for the instance |
| provider.chatgpt.handoff.subscribe | stream | done | streams the current ChatGPT handoff auth state |
| provider.auth.cancel | request | done | Claude cancels the caller's CLI login flow; other drivers cancel the caller’s in-progress sign-in flow. |
| provider.auth.removeMethod | request | done | Claude and the other CLIs return a typed error because those CLIs own their sign-in methods. |
| provider.auth.logout | request | done | Claude stops sessions sharing the credential directory and runs CLI logout; other drivers run the provider CLI logout and refresh status. |
| provider.auth.subscribe | stream | done | Claude streams the authenticated client session's flow state; other drivers stream the instance flow snapshot plus later auth state events. |
| provider.install.start | request | done | runs the vendor install script for Antigravity, Codex and Claude; other drivers report they are installed outside T3 |
| provider.install.cancel | request | done | marks the instance install operation cancelled |
| provider.install.subscribe | stream | done | current install state plus later install events |
| provider.install.remove | request | done | removes a managed Antigravity binary; other drivers return a typed error |
| server.getNpmRelease | request | done | npm view when installed; public registry only if npm is missing; 404 is null |
| server.updateServer | request | done | refuses desktop-managed and unmanaged servers the same way as TS |
| server.updateServerWithProgress | stream | done | same refusal path as server.updateServer; no fake success |
| server.commitDesktopUpdate | request | done | fails because this server has no desktop update control channel |
| tools.list | request | done | settings MCP servers and provider skills |
| tools.agentMcpServers | request | done | reads Claude/Codex/Cursor/Kiro/Antigravity/fx configs; secret values redacted |
| server.runStorageCleanup | request | done | checkpoint-ref cleanup plus retention for logs, browser artifacts, and unused worktrees |
| server.getStorageCleanupReport | stream | done | null until the first sweep, then the latest report and live reports |
| server.getDatabaseStorage | stream | done | null until first inspection, then SQLite page accounting, compact command, reclaim failure |
| threadHandoff.options | request | done | lists linked environments a thread can move to, with refuse reasons |
| threadHandoff.start | request | done | pending while a turn runs; otherwise packs git work, uploads the bundle, and imports on the peer |
| threadHandoff.cancel | request | done | cancels a pending or failed move, or declines a pending handoff card |
| threadHandoff.adopt | request | done | sets linkOrigin.adopted on an imported thread |
| server.reclaimDatabaseSpace | request | done | writes userdata/reclaim-requested in desktop mode; otherwise fails with the compact command |
| peerLinks.list | request | done | stored links with live reachability probes |
| peerLinks.names | request | done | unexpired links as id and label |
| peerLinks.link | request | done | MCP OAuth to the peer with a pairing code, token stored in userdata/secrets |
| peerLinks.unlink | request | done | deletes the link and asks the peer to revoke |
| peerLinks.subscribeThread | stream | done | relays the peer thread SSE stream |
| peerLinks.threadHistoryPage | request | done | relays the peer history page |
| peerLinks.threadItem | request | done | relays the peer turn item |
| peerLinks.pairClient | request | done | pairs this client to a linked environment |
| peerLinks.pairLink | request | done | pairing for a further link hop |
| peerLinks.answerRequest | request | done | decline, use an existing link, or link from a card |
| server.getSettings | request | done | settings.json read/patch |
| server.updateSettings | request | done | settings.json read/patch |
| server.discoverSourceControl | request | done | probes git/jj and host CLIs; GitHub auth from `gh auth status --json hosts` |
| server.checkSecretSource | request | done | resolves configured 1Password secret providers and never returns the secret |
| server.searchAcpRegistry | request | done | fetches the official ACP registry index and filters by query |
| server.prepareAcpRegistryAgent | request | done | installs the registry agent with npm, uv or a recorded binary receipt |
| server.uninstallAcpRegistryManagedBinary | request | done | removes the managed ACP agent directory under t3Home |
| server.acceptAcpRegistryUrlAuth | request | done | accepts a pending ACP URL authentication elicitation |
| server.listAcpRegistrySessions | request | done | lists ACP sessions for the project cwd through the agent |
| server.importAcpRegistrySession | request | done | creates a thread bound to the native ACP session id |
| server.deleteAcpRegistrySession | request | done | asks the ACP agent to delete the session |
| server.listAcpRegistryProviders | request | done | lists configurable ACP providers for the project cwd |
| server.setAcpRegistryProvider | request | done | writes an ACP provider configuration through the agent |
| server.disableAcpRegistryProvider | request | done | disables an ACP provider through the agent |
| server.logoutAcpRegistry | request | done | logs the ACP registry instance out and refreshes status |
| server.getTraceDiagnostics | request | done | reads userdata/logs/server.trace.ndjson and rotated files |
| server.getProcessDiagnostics | request | done | samples the server process tree |
| server.getHostResources | request | done | CPU, memory, and disk samples |
| server.getProcessResourceHistory | request | done | history derived from retained process samples |
| server.getResourceTelemetryHistory | request | done | bucketed telemetry history |
| server.retryResourceTelemetry | request | done | resamples and returns the latest snapshot |
| server.checkOtlpEndpoint | request | done | posts an empty OTLP payload and reports Accepted/Rejected/Unreachable |
| server.listTextGeneratorModels | request | done | lists models from the saved or unsaved OpenAI-compatible or Anthropic text generator |
| server.prepareTriage | request | done | writes triage context and playbook, starts a background source clone, returns the composer prompt |
| server.getUsageSummary | request | done | scans only usageAccess-allowed instances; unasked instances appear in accessRequests |
| server.refreshUsageRates | request | done | fetches LiteLLM model rates |
| server.signalProcess | request | done | signals only signalable descendants and refuses the server itself |
| cloud.getRelayClientStatus | request | done | override, managed, and PATH cloudflared with version checks |
| cloud.installRelayClient | stream | done | downloads the pinned cloudflared asset, verifies sha256, and reports progress |
| server.reportClientActivity | request | done | TTL default 45s, clamp 1s-120s, at most 16 leases per session and RPC client |
| pullRequests.list | request | done | lists GitHub pull requests for workspace projects through the GitHub CLI |
| pullRequests.listStats | request | done | reads additions/deletions for the requested pull requests |
| pullRequests.filterOptions | request | done | labels, collaborators and issue/PR references from the host |
| pullRequests.routing | request | done | returns the signed-in GitHub account and project checkout |
| pullRequests.routingIdentity | request | done | returns the signed-in GitHub account for a host |
| pullRequests.summary | request | done | GitHub pull request summary |
| pullRequests.stack | request | done | Reads GitHub stacks through the stacks REST endpoints, loads details unless includeDetails is false, returns null when unsupported or absent, and maps layers like the TypeScript decoder |
| pullRequests.linkedThreads | request | done | threads linked to the pull request in the projection |
| pullRequests.detail | request | done | GitHub pull request detail with checks, labels and reviewers |
| pullRequests.preview | request | done | GitHub pull request preview |
| pullRequests.checks | request | done | status check rollup for the pull request |
| pullRequests.activity | request | done | comments, reviews, commits and review threads |
| pullRequests.reviewGuide | request | done | stored review guide and current head |
| pullRequests.generateReviewGuide | request | done | checks reviewGuidesEnabled and own checkout, fetches PR head into an isolated temp worktree, runs Codex or Claude read-only with the TypeScript prompt, stack context and maintainer instructions, and normalizes excerpts, notes and uncovered files against the diff hunks |
| pullRequests.threadComments | request | done | comments for one review thread |
| pullRequests.diffFileContents | request | done | old and new file contents from the host |
| pullRequests.filesViewed | request | done | GitHub viewed-file state, with the local store as fallback |
| pullRequests.changeBreakdown | request | done | line counts split by file kind |
| pullRequests.setFilesViewed | request | done | marks files viewed on GitHub and in the local store |
| pullRequests.runAction | request | done | merge, draft, close, reopen, update-branch and related GitHub actions |
| pullRequests.update | request | done | updates title and body |
| pullRequests.comment | request | done | posts a conversation comment |
| pullRequests.updateComment | request | done | edits an issue or review comment |
| pullRequests.submitReview | request | done | submits approve, request-changes or comment reviews |
| pullRequests.replyToThread | request | done | replies to a review thread |
| pullRequests.setThreadResolution | request | done | resolves or unresolves a review thread |
| pullRequests.setReaction | request | done | adds a reaction on the pull request |
| pullRequests.invalidate | request | done | bumps the refresh stream |
| pullRequests.reportState | request | done | records a client-reported state change and notifies readers |
| pullRequests.subscribeRefreshes | stream | done | emits refresh revisions, or scoped events when asked |
| pullRequests.subscribeLinkedThreadRefreshes | stream | done | stays open and emits linked-thread refresh ticks |
| pullRequests.reviewerCandidates | request | done | repository collaborators, marking requested reviewers |
| pullRequests.requestReviewers | request | done | adds or removes requested reviewers |
| pullRequests.labelCandidates | request | done | repository labels, marking those already applied |
| pullRequests.setLabels | request | done | adds or removes pull request labels |
| issues.list | request | done | lists GitHub issues for workspace projects and Linear issues for bound projects |
| issues.detail | request | done | GitHub or Linear issue detail with comments |
| issues.linkedThreads | request | done | threads linked to the issue in the projection |
| issues.comments | request | done | issue comments |
| issues.templates | request | done | GitHub issue templates from .github/ISSUE_TEMPLATE |
| issues.candidates | request | done | repository labels and assignees |
| issues.create | request | done | creates a GitHub or Linear issue |
| issues.comment | request | done | comments on a GitHub or Linear issue |
| issues.update | request | done | updates GitHub issue title and body |
| issues.setState | request | done | closes or reopens a GitHub issue |
| issues.react | request | done | adds a GitHub issue reaction |
| issueTrackers.list | request | done | Linear and Jira first accounts and added accounts, each probed against its stored credential (Jira myself and project search on its https site), with fields, and project bindings split into first-account and added-account bindings |
| issueTrackers.connect | request | done | Probes Linear keys and Jira site, email and token before storing, keeps only the tracker's own fields, adds and removes extra accounts, refuses a credential held by another account, disconnects one account and its bindings, and answers failures with a typed IssueTrackerConnectionError |
| issueTrackers.bindProject | request | done | binds or unbinds a project to a tracker scope or added account; an unbind that does not name the binding's account leaves it alone |
| sourceControl.lookupRepository | request | done | GitHub via `gh repo view`; GitLab via `glab api` |
| sourceControl.cloneRepository | request | done | `git clone --progress` into an empty destination; credentials redacted in the result |
| sourceControl.signInStart | request | done | GitHub device flow when `github_app_client_id` is set; otherwise unsupported, matching TS |
| sourceControl.signInWait | request | done | waits for the device-flow poll started by signInStart |
| sourceControl.signInCancel | request | done | cancels the in-flight GitHub device flow |
| sourceControl.appAccess | request | done | signed-out unless GitHub app sign-in is configured |
| sourceControl.starred | request | done | `gh api user/starred/owner/repo`; false for other providers |
| sourceControl.star | request | done | `gh api -X PUT user/starred/owner/repo`; false for other providers |
| projectClone.start | request | done | creates the project, clones with progress, publishes snapshots |
| projectClone.cancel | request | done | interrupts a running clone and discards the partial checkout |
| projectClone.retry | request | done | retries a failed or cancelled clone |
| subscribeProjectClones | stream | done | emits the current clone list, then later snapshots |
| sourceControl.publishRepository | request | done | `gh repo create` then push; empty repos report remote_added |
| projects.searchEntries | request | done | walks the workspace, gitignore-aware, with kind/imageOnly filters |
| projects.searchContents | request | done | git grep when available, otherwise file walk; regex fallback to literal |
| projects.listEntries | request | done | directory listing or full tree, skips .git, marks ignored paths |
| projects.listIgnoredFiles | request | done | git ls-files ignored files, query filter, 200 cap |
| projects.readFile | request | done | reads file with 1 MiB cap |
| projects.writeFile | request | done | writes inside a known workspace, rejects .git and path escape |
| projects.mutate | request | done | project create/update/delete including tracked folders, pin and archive |
| projects.ensureScratch | request | done | creates scratch project |
| projects.createNew | request | done | claims a named folder, git init, README and icon, creates the project |
| projects.createFromThread | request | done | promotes a scratch thread folder into a project and adopts sibling threads |
| threads.moveWorkspace | request | done | moves a thread to a project, scratch folder, directory, or repaired project root |
| shell.openInEditor | request | done | launches the requested editor or file manager on the host |
| filesystem.getMetadata | request | done | stats absolute paths; missing or internal paths return null |
| filesystem.browse | request | done | directory listing for the folder picker |
| workspace.listFolders | request | done | discovered git folders plus tracked folders, with git/plain/missing state |
| workspace.scanFolders | request | done | scans child repos, nested repos, and .code-workspace folders |
| workspace.taskFolder | request | done | looks up task_folders by worktree path ancestors |
| workspace.addTaskFolderRepository | request | done | adds a tracked git worktree to the thread task folder |
| workspace.layoutCommands | request | done | reads t3.json worktreeLayout and approval hashes |
| workspace.approveLayoutCommands | request | done | stores or withdraws SHA-256 approvals, then returns layout commands |
| agentSessions.scan | request | done | scans Claude, Codex and Pi transcripts and groups them by workspace cwd |
| agentSessions.import | request | done | imports matching transcripts into the project as threads |
| assets.createUrl | request | done | signed asset URLs served by /api/assets |
| assets.persistChatAttachments | request | done | Persists pasted chat images under stable attachment ids |
| attachments.createUploadUrl | request | done | Issues a signed upload URL for image and file attachments |
| attachments.delete | request | done | Deletes a pending attachment upload |
| mcpApps.callTool | request | done | resolves t3McpApp, checks visibility via mcp_app_tool_callable_by_app, and dispatches through the live Codex or Claude session bridge |
| mcpApps.toolInfo | request | done | resolves t3McpApp and queries tool metadata, readOnlyHint, title, and app callability from the live Codex or Claude session bridge |
| mcpApps.updateModelContext | request | done | stores or clears mcp_app_model_context for the app thread and forks |
| mcpApps.readResource | request | done | resolves t3McpApp and reads the resource URI through the live Codex or Claude session bridge |
| provider.uploadFeedback | request | done | Cursor threads with a native session return a feedback id; other drivers return the TS unsupported error |
| provider.mcpSignIn.start | request | done | returns the MCP server authorization URL, or signedInAt when the server needs none |
| provider.mcpSignIn.complete | request | done | records completion after a valid callback URL |
| mcpGateway.servers | request | done | configured servers with Labs, sign-in and unavailable reasons |
| mcpGateway.serverIcons | request | done | favicon data URLs for HTTP servers |
| mcpGateway.signIn.start | request | done | OAuth start against the server metadata |
| mcpGateway.signIn.complete | request | done | exchanges the callback code and stores the grant |
| mcpGateway.signOut | request | done | forgets the stored grant |
| homeWidgets.subscribe | stream | done | T3 Code v0.1.17 SQLite-backed widget snapshot stream, updated on delete/edit mutations |
| homeWidgets.delete | request | done | T3 Code v0.1.17 deletes a stored widget or returns typed `HomeWidgetError` |
| homeWidgets.applyEdits | request | done | T3 Code v0.1.17 applies counter and toggleable list item edits in SQLite and notifies subscribers |
| secrets.storePasted | request | done | T3 Code v0.1.17 writes pasted composer secrets under `userdata/secrets/files/` (0600 on Unix) and returns `{ file }` |
| sourceControl.publishHost | request | done | T3 Code v0.1.17 detects single GitLab remote host or `glab config get host` fallback |
| issues.summaries | request | done | T3 Code v0.1.17 validates 1–64 non-blank keys and returns typed `IssueUnavailableError` (`tracker-unsupported`) matching Ferrum |
| pullRequests.artifacts | request | done | T3 Code v0.1.17 returns typed `PullRequestUnavailableError` (`provider-unsupported`) matching Ferrum |
| server.setTelemetryTier | request | done | T3 Code v0.1.18 updates `telemetryTier` respecting `DO_NOT_TRACK`/`T3CODE_TELEMETRY_OFF` lock (`TelemetryLockedError`), `fleet_sync`, and `raise` |
| server.reportClientError | request | done | T3 Code v0.1.18 returns `false` (no automatic client error telemetry leaves the Rust server) |
| server.getWrappedHistory | request | done | T3 Code v0.1.18 returns `WrappedHistory` with empty arrays (no private data leaves the host) |
| subscribeVcsBranch | stream | done | git branch via git CLI; HEAD/index file watching plus refresh calls |
| vcs.refreshBranch | request | done | re-reads the branch and notifies subscribers |
| subscribeVcsStatus | stream | done | git status via git CLI; HEAD/index file watching plus refresh calls |
| vcs.pull | request | done | `git pull --ff-only`; skipped_up_to_date when HEAD is unchanged |
| vcs.refreshStatus | request | done | re-reads status, optional omitResult, includes refsDigest |
| subscribeWorktreeSetup | stream | done | emits the current setup snapshot for the thread, then later updates |
| worktreeSetup.cancel | request | done | cancels a running worktree setup |
| git.runStackedAction | stream | done | commit/push via git; create_pr via `gh`; progress events and toast |
| git.resolvePullRequest | request | done | resolves a PR number, URL or branch with `gh pr view` |
| git.preparePullRequestThread | request | done | local: `gh pr checkout`; worktree: fetch PR head and add a worktree |
| vcs.listRefs | request | done | local/remote refs with query, cursor and limit |
| vcs.createWorktree | request | done | `git worktree add` into a managed folder or the given path |
| vcs.removeWorktree | request | done | `git worktree remove`, prune if the path is already gone |
| vcs.createRef | request | done | `git branch`; optional switchRef checkout |
| vcs.switchRef | request | done | checkout local branch or create a tracking branch from a remote ref |
| vcs.init | request | done | `git init` for kind git |
| review.getBranchCommits | request | done | commits between the merge base and HEAD |
| review.getDiffPreview | request | done | working-tree, branch-range and commit diffs |
| review.getDiffFileContents | request | done | old and new file contents for a review comparison |
| terminal.open | request | done | portable-pty terminals |
| terminal.attach | stream | done | portable-pty terminals |
| terminal.observe | stream | done | portable-pty terminals |
| terminal.write | request | done | portable-pty terminals |
| terminal.resize | request | done | portable-pty terminals |
| terminal.clear | request | done | portable-pty terminals |
| terminal.close | request | done | portable-pty terminals |
| preview.open | request | done | in-memory sessions, URL normalize, opened events |
| preview.resize | request | done | updates viewport and emits resized |
| preview.adjust | request | done | color scheme, zoom, hard reload and clear requests |
| preview.close | request | done | closes one tab or every tab on the thread |
| preview.list | request | done | sessions for a thread plus serverEpoch and revision |
| preview.clearProfile | request | done | deletes userdata/server-browser/profiles/<id> except incognito |
| preview.reportProfiles | request | done | stores reported profiles, default profile and recording frame rate |
| preview.reportStatus | request | done | updates navStatus and emits navigated or failed |
| subscribePreviewEvents | stream | done | emits opened, navigated, resized, failed and closed events |
| subscribeHtmlPreviewTheme | stream | done | keeps the latest viewer theme per thread and emits true |
| preview.stopLocalServer | request | done | stops a listed terminal- or agent-owned server by process group (SIGTERM, then SIGKILL); Windows returns unsupported |
| subscribeDiscoveredLocalServers | stream | done | scans TCP listeners (netstat / /proc / lsof), keeps web servers owned by a running terminal or an agent (`T3CODE_THREAD_ID`), plus configured loopback URLs; re-scans every 3 s |
| device.testHost | request | done | SSH BatchMode probe of the saved host |
| device.easAccount | request | done | Expo GraphQL viewer using settings, EXPO_TOKEN or eas login |
| device.simlockIdentity | request | done | gateway /v1/identity with the agent token |
| device.list | request | done | local adb/AVD/simctl discovery, SSH adb listing, Expo cloud simulator catalog, and Simlock gateway catalog/enrolled-phone inventories merged into one snapshot |
| device.configure | request | done | writes enableDeviceSupport, agent access and onboarding, then lists |
| device.open | request | done | boots a local Android/iOS device when needed and records the session |
| device.close | request | done | drops the thread session and can shut the device down |
| device.shutdown | request | done | simctl shutdown or adb emu kill |
| device.detail | request | done | Android appearance, text size and foreground app |
| device.action | request | done | Android appearance, text size, toggles, orientation, location, apps and permissions |
| subscribeDeviceState | stream | done | live local, SSH, Expo and Simlock merged device snapshot stream |
| orchestration.dispatchCommand | request | partial | Dispatches durable receipts and live Codex and Claude controls, including Codex sends, queue controls, steering, interrupts, and runtime request responses. Remaining command-specific differences are listed below. |
| orchestration.getTurnDiff | request | partial | Compares scoped Git refs, collapses binary changes, excludes nested repositories and filters reflog-proven imports. Without readable reflogs every recent commit stays attributed. Import proof walks reflogs, merge paths and nested-scope selection follow TypeScript; remaining differences are unverified. |
| orchestration.getFullThreadDiff | request | partial | Compares the baseline and selected turn across recorded scopes with the same import filtering as turn diffs. Remaining range and import-proof differences match getTurnDiff. |
| orchestration.searchThread | request | done | Searches rendered Markdown messages and plans with occurrence counts, nearby-text matching and skill labels. |
| orchestration.searchThreadStream | stream | done | Streams progressive results and a final occurrence count over rendered thread content. |
| orchestration.searchThreads | request | done | Queries the SQLite trigram index with accent folding, visibility filters, snippets, phrase and prefix tiers, pick recency and thread-usage ranking. Exact phrase searches use the NEAR query, and readable search text and hidden messages match TypeScript; older-settled title ranking now uses the palette scoring (fields, linked pull requests and issues, exact queries, picks, lifecycle), adapted from Ferrum; message matches are graded like the TypeScript message matcher (whole word, prefix and mid-word grades, short narrowing words, hex ids, phrases and near spans) and ranked by the user's latest message; messages are read as they read, with webhook tokens withheld, phrases stop at Markdown headings and blank lines, two-character CJK words scan instead of using the trigram index, and candidate limits follow TypeScript; messages are matched as they read, with link labels decoded (escapes, bracket entities, inline code kept) and assistant quote citations replaced by their quote and comment, and stored readable search text is refreshed before a search as the TypeScript projection stores it; short narrowing words now filter index candidates with the TypeScript substring and spelling filters, and indexed candidates are limited to the newest 10000 before those filters; snippets hide the bold and code marks a thread hides and cut between grapheme clusters around emoji, as the TypeScript snippets do. |
| orchestration.getArchivedShellSnapshot | request | done | Returns archived shells with repository identity and optional compact and interned ID encoding. |
| orchestration.getThreadFamily | request | done | Reads active shells with the selected thread family root |
| orchestration.getThreadTitles | request | done | Maps requested live and archived thread IDs to their stored titles |
| orchestration.getThreadLinkMetadata | request | done | Maps requested live and archived thread IDs to their title and project |
| orchestration.getWorktreeThreadIds | request | done | Finds active and archived threads at or under the worktree; resolves local symlinks |
| orchestration.getOlderSettledThreads | request | done | Pages older settled shells with stable tie-breaking, project filters and count-only reads |
| orchestration.getThreadProjection | request | done | thread projection from SQLite |
| orchestration.stopWorkflow | request | done | Validates the running Claude workflow and sends a correlated stop request to its owning live session. |
| orchestration.forceStopThread | request | done | Targets the active run or the latest non-queued run, ignores queued follow-ups as superseding, interrupts owned Codex and Claude processes, retires the Codex app-server process tree, rejects a superseded run target, and reports shared session threads. Shared provider sessions are not detached or released. |
| orchestration.getWorkflowScript | request | done | Reads bounded JavaScript from the contained Claude projects directory and rejects invalid paths |
| orchestration.getNativeChildWork | request | done | Reads bounded Antigravity conversation DB and transcript evidence, including truncated launch-prompt prefixes. Permission-prompt launches match the bounded launch text exactly, batch titles and prompts are described as TypeScript describes them, sibling claims and cut launch text rule out ambiguous matches, and scans stop at the TypeScript row and byte bounds. |
| orchestration.getTurnItem | request | done | Reads an individual stored turn item by thread and item ID |
| orchestration.launchThread | request | partial | Creates the thread and first run, prepares tracked Git worktrees, claims pending attachments, remaps composer context and generates titles through the configured text generation backend. Title provider fallback is done and initial titles retry like TypeScript; worktree preparation and the branch rename still run before the launch reply. |
| orchestration.subscribeShell | stream | done | Streams snapshots or bounded event-log replay, synchronization markers and subsequent project and thread changes. |
| orchestration.subscribeThread | stream | done | snapshot plus live thread changes |
| orchestration.subscribeCommandOutput | stream | partial | Coalesces bounded Codex and Claude command output after terminal screen folding, carriage-return overwrite and SGR preservation. Other providers' live tails remain. |
| orchestration.subscribePromptSuggestion | stream | done | current suggestion or null, then later samples after a completed Codex turn when promptSuggestionsEnabled is on |
| subscribeTerminalMetadata | stream | done | PTY metadata snapshot and updates |
| subscribeServerConfig | stream | done | Publishes Codex model and usage limit changes, settings updates, live Claude provider snapshots, other-provider status changes after live probes, and keybinding updates. |
| subscribeServerLifecycle | stream | done | welcome and ready snapshot, then live lifecycle events |
| workflows.subscribe | stream | done | empty snapshot while Labs workflows are off; stored runs when on |
| workflows.counts | stream | done | needsYou, active and total from workflow_runs |
| workflows.get | request | done | refuses while off; otherwise run, steps, questions and children |
| workflows.about | request | done | runs whose subject matches the given key or URL |
| workflows.answer | request | done | signals an open wait and returns the run to running |
| workflows.resume | request | done | resumes a paused run |
| workflows.cancel | request | done | cancels a running, waiting or paused run |
| workflows.getDefinition | request | done | off returns the Labs-off problem; on reads ~/.t3/workflows |
| workflows.saveDefinition | request | done | writes a definition file when workflows are on |
| workflows.deleteDefinition | request | done | deletes a definition file when workflows are on |
| scheduledTasks.subscribe | stream | done | snapshot of stored tasks plus later list updates |
| scheduledTasks.upsert | request | done | creates or updates interval, fixed-time, one-shot and webhook tasks in scheduled_tasks |
| scheduledTasks.setEnabled | request | done | pauses or resumes a task and recomputes nextRunAt |
| scheduledTasks.delete | request | done | deletes the task and its webhook delivery log |
| scheduledTasks.runNow | request | done | launches or continues a thread with the task prompt; webhook tasks are rejected |
| scheduledTasks.rotateWebhookToken | request | done | replaces the webhook path token |
| guestShare.create | request | done | disabled or connect_unavailable without Labs and a Connect hostname; otherwise invite URL |
| secrets.answerRequest | request | done | pending secret cards: save/decline, not_found and already_answered |
| agentFeedback.answerRequest | request | done | pending feedback cards: send/decline and persist the report |
| scheduledTasks.listWebhookDeliveries | request | done | lists stored webhook deliveries for a task |
| scheduledTasks.getWebhookDelivery | request | done | returns one stored webhook delivery |
| subscribeAuthAccess | stream | done | revision-1 snapshot, then incremental pairing/client events; connect-device changes reload the snapshot |
| subscribeResourceTelemetry | stream | done | latest telemetry snapshot, then live samples |

## HTTP endpoints

| Method | Path                                            | Rust status | Notes                                                                        |
| ------ | ----------------------------------------------- | ----------- | ---------------------------------------------------------------------------- |
| GET | /.well-known/t3/environment | done | environment descriptor |
| GET | /api/auth/session | done | session state |
| POST | /api/auth/browser-session | done | bootstrap credential exchange |
| POST | /oauth/token | done | token exchange for bootstrap, pairing links, and DPoP renewal |
| POST | /api/auth/websocket-ticket | done | issues WS ticket |
| POST | /api/auth/websocket-ticket/:use | done | issues rpc or media tickets |
| POST | /api/auth/pairing-token | done | issues pairing and MCP approval codes |
| POST | /api/auth/pairing-links/revoke | done | revokes an unused pairing link |
| POST | /api/auth/clients/revoke | done | revokes another client session |
| POST | /api/auth/connect-devices/approve | done | trusts a waiting T3 Connect device key |
| POST | /api/auth/connect-devices/revoke | done | revokes a trusted T3 Connect device key |
| POST | /api/auth/clients/revoke-others | done | revokes every other client session |
| GET | /.well-known/oauth-protected-resource | done | MCP protected resource metadata |
| GET | /.well-known/oauth-protected-resource/mcp | done | MCP protected resource metadata |
| GET | /.well-known/oauth-authorization-server | done | MCP authorization server metadata |
| POST | /oauth/mcp/register | done | stateless MCP client registration |
| GET | /oauth/mcp/authorize | done | redirects to the MCP approval page |
| POST | /oauth/mcp/approval | done | returns MCP approval details |
| POST | /oauth/mcp/decision | done | approve or deny an MCP sign-in |
| POST | /oauth/mcp/token | done | PKCE authorization-code exchange |
| POST | /oauth/mcp/revoke | done | revokes an MCP client token |
| GET | /api/orchestration/shell | done | Authenticated snapshot or resume, omit filters, compact wire encoding, configured remotes, gh-resolved bases and SSH alias hosts. insteadOf shorthand, forge repository keys, unknown-host providers and identity caching follow the TS resolver; custom forge hosts are refined through GitHub Settings tokens, disabled hosts and the app sign-in, the glab status hosts and gt ssh_host aliases like the TS resolver. |
| GET | /api/orchestration/threads/:threadId | done | Serves the stored thread projection and snapshot sequence to authenticated clients |
| GET | /api/orchestration/threads/:threadId/transcript | done | Serves authenticated transcript exports with a 50 MiB limit |
| GET | /api/orchestration/threads/:threadId/bounded | partial | Windowed projection reads, ETags, turn and byte page policy, deferred work and compact bodies. Pending cards outside the window, prune retention and some fold eligibility rules still differ. |
| GET | /api/orchestration/threads/:threadId/history | partial | Pages conversation and work with older, jump and detached policies, ordinal cursor fallback, deferred-turn cursors and compact bodies. Nested and inherited fold eligibility still differs on some boundaries. |
| GET | /api/projects | done | project snapshot |
| POST | /api/projects/mutate | done | project.create/update/delete |
| GET | /api/hooks/:hookId/:token | done | scheduled-task webhook; token and optional HMAC |
| POST | /api/hooks/:hookId/:token | done | scheduled-task webhook; token and optional HMAC |
| PUT | /api/hooks/:hookId/:token | done | scheduled-task webhook; token and optional HMAC |
| PATCH | /api/hooks/:hookId/:token | done | scheduled-task webhook; token and optional HMAC |
| POST | /api/pull-requests/diff | done | authenticated pull request patch |
| GET | /api/voice/synthesis/:provider/models | done | local catalog and cloud voice lists |
| POST | /api/voice/synthesis/:provider/stream | done | Cloud TTS APIs; local synthesis runs native audio.cpp in a warm isolated `--__speech-worker` child process (cached for 10 minutes idle, pre-warmed by `/local/prepare`, unloaded on model removal; no kokoro/piper CLI or OS voice fallback) with the 37-model TS catalog, eSpeak env vars, voice files/clips, peak limiter, TS 422 SpeechSynthesisError bodies, live in-process LAME MP3 chunk streaming (`mp3lame-encoder`, matching `@breezystack/lamejs`: mono CBR 48/64 kbps, input sample rate preserved, no VBR/ID3 tags, 1105-sample delay, no `ffmpeg` required; token on first chunk, `?at=` frame seeking, reader/idle expiry, cancel), loudness levels, and the cached Meta MMS-300M forced word-timing aligner (`mms-forced-aligner-q4_k.gguf`, `word-timing`). |
| POST | /api/voice/synthesis/timings | done | long-polling (10s) with MMS-300M aligned or estimated UTF-16 word timings, `levelsAfter`, and MP3 frame `durationSeconds` |
| POST | /api/voice/synthesis/math | done | KaTeX plus Speech Rule Engine through node, or null words if unavailable |
| POST | /api/voice/synthesis/local/prepare | done | 204 after local synthesis prepare |
| POST | /api/voice/synthesis/local/models/download | done | downloads the local synthesis GGUF |
| POST | /api/voice/synthesis/local/models/cancel | done | returns the local synthesis catalog |
| POST | /api/voice/synthesis/local/models/link | done | links matching synthesis files from a path |
| POST | /api/voice/synthesis/local/models/remove | done | removes a local synthesis model file |
| GET | /api/voice/cloud/keys | done | reports which cloud speech keys are set |
| POST | /api/voice/cloud/:provider/key | done | stores or clears a cloud speech key |
| POST | /api/voice/cloud/openrouter/sign-in | done | PKCE authorization URL and state |
| POST | /api/voice/cloud/openrouter/sign-in/code | done | exchanges the code and stores the OpenRouter key |
| POST | /api/voice/cloud/openrouter/sign-in/status | done | pending, signed-in, rejected, unavailable or expired |
| GET | /api/voice/cloud/openrouter/callback | done | HTML result page after the OpenRouter redirect |
| GET | /api/voice/cloud/openrouter/models | done | OpenRouter transcription models |
| POST | /api/voice/cloud/:provider/transcribe | done | cloud transcription of PCM requests |
| GET | /api/voice/status | done | selected model, readiness and acceleration |
| POST | /api/voice/models/prepare | done | marks the selected model loaded when the file is present |
| POST | /api/voice/models/unload | done | marks the model unloaded |
| GET | /api/voice/models | done | speech catalog with install and download state |
| POST | /api/voice/models/download | done | downloads and SHA-256 checks the selected GGUF |
| POST | /api/voice/models/select | done | stores speechModelId and returns the catalog |
| POST | /api/voice/models/cancel | done | cancels an in-flight model download |
| POST | /api/voice/models/remove | done | deletes an installed speech model file |
| POST | /api/voice/models/link | done | links matching GGUF files from a path |
| POST | /api/voice/acceleration | done | stores speechAcceleration |
| POST | /api/voice/model-unload-timeout | done | stores speechModelUnloadTimeout |
| POST | /api/voice/transcribe | done | PCM decode, acceleration backend selection, transcribe-cpp via node or whisper CLI with language flag, filler stripping, and custom word casing |
| POST | /api/voice/post-process | done | Cleans the transcript with the speech cleanup or text generation model using the TypeScript prompt, parses the JSON reply and applies custom words |
| POST | /api/connect/link-proof | done | signs a relay link proof with the environment key |
| POST | /api/connect/relay-config | done | stores relay link secrets and starts/stops the managed cloudflared tunnel connector (token passed via TUNNEL_TOKEN env var) |
| GET | /api/connect/link-state | done | reads stored T3 Connect link state |
| POST | /api/connect/reachability | done | probes the managed cloudflared connector metrics, public endpoint status/Cloudflare errors, public DoH DNS, and edge port 7844, classified like TypeScript ConnectReachability |
| POST | /api/connect/unlink | done | clears stored T3 Connect link secrets |
| POST | /api/connect/preferences | done | stores publish and webhook hold preferences |
| POST | /api/connect/live-activity-preference | done | returns ok:false until a live relay connection exists |
| POST | /api/t3-connect/health | done | verifies the relay health proof and signs a response |
| POST | /api/t3-connect/mint-credential | done | verifies the mint proof and issues a Connect pairing credential |
| POST | /api/peer-link/client-pairing | done | mints a pairing code for a full-access peer-link session |
| GET | /.well-known/t3/desktop-readiness | done | HMAC-SHA256 proof of the launch challenge; 404 without secret/challenge |
| POST | /api/observability/v1/traces | done | auth required; gzip cap 1 MiB; invalid JSON is 400; records locally and still 204 if export fails |
| GET | /api/assets/* | done | signed asset files |
| POST | /api/attachments/upload/* | done | stores a signed attachment upload |
| GET | /ws | done | Effect RPC over WebSocket |
| GET | /ws/voice | done | auth, PCM validation, throttled live caption updates (committed/tentative) during recording, and final transcript on finish |
| GET | /api/voice/synthesis/audio | done | streams MP3/WAV chunks live with `audio/mpeg`, `no-store, no-transform`, `?at=` frame seeking, reader tracking, and error propagation |
| GET | /api/preview/tunnel | done | WebSocket to loopback TCP, refuses the server port and disabled setting |
| POST | /api/preview/open | done | T3 Code v0.1.17 opens an HTTP/HTTPS URL in the thread preview (honors `browserLinkTarget` in desktop mode, matching Ferrum `environment_http::preview_open`) |
| * | /mcp/up/* | done | origin 403; missing bearer 401; unrouted 404; relays a signed-in upstream |
| * | /api/device-hub/* | done | allowlisted proxy to the local expo-device-hub, including WebSocket |
| GET | /api/links/thread/stream | done | link session SSE of the thread projection |
| GET | /api/links/thread/history | done | link session history page |
| GET | /api/links/thread/item | done | link session turn item |
| POST | /api/guest/redeem | done | invite HMAC, guest name, session cookie |
| POST | /api/guest/messages | done | pending guest message on the share |
| GET | /api/guest/stream | done | guest view plus thread snapshots |
| GET | /api/guest/session | done | 204 when the guest cookie is live |
| GET | /api/guest/render | done | HTML render of a guest-visible item |
| GET | /api/guest/item | done | guest-visible turn item |
| GET | /api/guest/history | done | guest history page |
| GET | /api/guest/command-output | done | replace frames with kind, text, truncated, running |
| GET | /api/guest/attachment | done | share or thread attachment bytes |
| GET | /api/guest/media | done | image path that appears on the shared thread |
| GET | /callback | done | T3 Connect loopback authorization callback |
| GET | * (static web client + SPA fallback) | done | serves apps/web build |

## Orchestration commands

| Command                                        | Rust status | Notes                                                                                                                       |
| ---------------------------------------------- | ----------- | --------------------------------------------------------------------------------------------------------------------------- |
| checkpoint.rollback | partial | Restores scoped Git worktrees with guards and rewinds Codex history when native IDs are available. Other native rollback and legacy checkpoint recovery remain. |
| defer_start | partial | Persists the workspace strategy and preparation card and runs the configured setup script in synchronous or asynchronous mode. Setup terminal integration remains. |
| delegated_task.completion-delivery.acknowledge | done | Records observations idempotently, defers unobserved acks while the parent run is live, and updates or cancels an outstanding notification for the cohort, matching TS (cross-environment tasks are separate `delegated_task.remote.*` commands in TS). |
| delegated_task.completion-delivery.dispose | done | Disposes the task result with `observedByRunId` cleared and updates or cancels the queued cohort notification, matching TS (cross-environment tasks are separate `delegated_task.remote.*` commands in TS). |
| delegated_task.request | done | Atomically creates child thread, subagent execution node (`countsForRun: false`), subagent task, subagent turn item, and first queued turn for any enabled provider instance, matching TS. |
| delegated_task.wake-policy | done | Rejects duplicate policies, updates `completionWake`, and reconciles pending results only for terminal tasks on live parent runs when `completionWake` is `always`, combining them with the current queued cohort notification, matching TS. |
| message.dispatch | done | Starts, queues, steers and restarts local Codex and Claude turns, claims pending attachments and remaps composer context. Accepts Codex attachments, client deliveryIntent steering and restart, queued follow-ups, and a persisted queue. Deferred sends wait for the workspace coordinator to release the run. Other provider runtimes remain. |
| notification.delivery.accept | done | Updates the notification card, ignores late acceptance after a terminal run whose notification card is still pending or cancelled, checks cohort `disposition === "open"`, and correlates delegated delivery by cohort generation, matching TS. |
| prepared-run.fail | done | Persists the failure, completes the preparation card and displays a separate error card. Settles a Codex run whose workspace preparation failed. TypeScript workspace repair hooks remain. |
| prepared-run.progress | done | Persists worktree and setup phases and updates the preparation card. Projects the active workspace preparation stage for Codex. |
| prepared-run.release | done | Releases the run after workspace provisioning and synchronous setup, or when asynchronous setup starts. Preserves the held queue and keeps asynchronous setup cancellable. Releases the prepared Codex run for delivery to app-server. |
| prepared-run.retry | done | Retries the same failed or stopped run with a new attempt guard and retires the previous error card. Returns a failed or stopped preparation to the workspace coordinator. Setup terminal and worktree repair integration remain. |
| provider-session.detach | partial | Removes the binding, clears its owned resume ID, emits `provider-session.detached`, and retires the session (marking it `stopped` and interrupting the local turn) when the last binding is removed and the session is not multi-thread. Multi-thread sessions stay live without interrupting the local turn; unattached provider-thread unloading and idle-release scheduling remain (no idle-release engine). |
| provider.switch | partial | Resumes provider-specific history, supplies transcript changes since that provider last ran, resolves real continuation keys from `settings.providerInstances` (`codex:home:` with shared home, `claude:home:` with canonical path when present, `{driver}:instance:` for other drivers), and applies the TS session transition release set (`restart_and_resume` releases only the current session while keeping peers, `create_with_handoff` releases other instances while keeping shared bindings, `reuse`/`switch_model_in_session` release nothing) for both `provider.switch` and `thread.model-selection.set`. Provider account isolation remains. |
| queue.resume | done | Persists queue release and recovers eligible queued runs after restart. Releases held Codex runs in delivery order. Provider-account limits and cross-provider delivery remain. |
| queue_after_active | partial | Preserves queue order across preparation, active turns and recovery, dispatches all 10 providers via `spawn()`/`OTHER_DRIVERS`, and observes recorded usage limits. Provider-specific queue delivery differences remain. |
| queued-message.promote-to-steer | done | Delivers a queued Codex message to the active native turn and then cancels its separate run. Restores the original queue entry on native rejection or loss of the active turn. Provider-specific steering fallback remains. |
| queued-run.cancel | done | Cancels the queued run, attempt and root node, dismisses a queued guest send and reconciles the delegated delivery and its notification card. |
| queued-run.edit | done | Updates queued user text, attachments, context and model selection, with upload claiming and cleanup. Rejects edits to guest and notification messages. Provider goal and structured output rules remain. |
| queued-run.reorder | done | Moves a queued run before another or to the tail and persists the resulting order |
| queued-run.start | done | Starts a selected manual queued message while idle, respecting project provider settings and local usage-limit recovery. Moves the selected queued Codex run to the front and releases the queue. Account-level limit checks and provider-specific delivery remain. |
| restart_active | partial | Atomically commits the replacement at the head of the queue and signals the active turn after commit. Background-work cancellation and handoff policies remain. |
| run.interrupt | done | Interrupts the owning Codex or Claude turn, retires its process tree and closes active command output with optional queue hold. |
| runtime-request.respond | done | Delivers live approvals, elicitation and user input answers, and resolves message-backed input using the native request ID. Provider-specific variants and delivery recovery remain. |
| start_immediately | done | Starts an idle turn across Codex, Claude, and all other drivers in `OTHER_DRIVERS` after claiming pending attachments, rejecting when busy, matching TS. |
| steer_active | partial | Sends steering through the active Codex app-server or Claude session and wires `plan_selection_transition` when a steer carries a different model on the same instance (matching TS `Orchestrator.ts:7292`). Cancel/restart fallback and provider recovery differences remain. |
| subagent.stop | done | Interrupts an app-owned child thread via `thread.stop` or requests stop for a native Claude task; TS `Orchestrator.ts` likewise only supports `claudeAgent` with `nativeTaskRef.strength === "strong"` for native task stops. |
| thread.active.reorder | done | Sets the active order key and timestamp without changing thread activity |
| thread.archive | done | applied to the projection |
| thread.auto-settle | partial | Runs an inactivity (ignoring lastVisitedAt, tracking latestRunStartedAt), delegated-app-thread (matching TS `getSettlementCandidates` parent/run/subagent-task rules, skipping silent idle-compaction runs like `isSilentShellRun`, omitting `settledAt`, blocking snoozes, without PR lookups), stored pull request, and live GitHub pull request settlement sweep (`linkedPullRequest`, `branchPullRequest`, and branch lookup via `gh` with quiet-open caching and `explicitlyLinked` guard) with event-driven deadline waking, watermark, `latestResumingMessageAt`/`createdAt` anchor, and queued-turn-start grace window guards. Pending background checks match TS `backgroundWorkHoldsCompletion` plus `pull-request-watch:` ids (unawaited `command`/`monitor` do not block). Terminal subprocess inspection matches TS `deriveSubprocessInspectResult` (POSIX `exec <command>` root detection excluding interactive shell names, childless POSIX shell-named prompt helpers skipped unless owning the foreground process group or unknown, Windows nested shell-named children counted, normalized/truncated command names, last-poll fallback), ignores `stopOnSettle` sessions, and both manual `thread.settle` and auto-settlement call `Terminals::close_on_settle` to close `stopOnSettle` sessions and run project `runOnSettle` scripts serially (matching TS `resolveProjectScripts` legacy-null fallback, `linkOriginIsFenced` fence, parent shared-worktree guard, and `pending_settle_scripts` persistence/startup recovery, leaving failed spawns queued for retry and clearing the matching run-at mark). Non-GitHub forge transports remain. |
| thread.auto-settle.set | done | Persists the per-thread auto-settlement opt-out timestamp |
| thread.create | done | Atomically creates the thread, command receipt and optional initial queued turn. |
| thread.created.record | done | Validates parent and target linkage and projects a thread-created turn item with a receipt |
| thread.delete | done | applied to the projection |
| thread.fork | done | Creates a fork with lineage (including failed source runs), copies inherited thread fields while stripping delegatedFrom/workflowRun/handoff/group and resetting source-local metadata, inherits items up to the source run or checkpoint, formats portable context using TS `renderHistory`/`handoffCoverage`/`selectHistory` (source run ordinals with `1-1` fallback, `withMessageSenderNote`, `run-status` header when known, truncated command output, omitted-ID reservation, and JSON byte-length budget), and uses native Codex lineage when available. Checkpoint forks share the source worktree, matching TypeScript. |
| thread.group.set | done | Honors feature gating and the expected group, and inherits a sleeping group's latest wake time when the joining thread can sleep. |
| thread.guest-message.dismiss | done | Dismisses pending submissions and durably schedules deletion of their unreferenced attachments. |
| thread.guest-share.close | done | Closes the persisted share and removes unreferenced pending attachments. Open guest streams end with `ended` when the share closes, the thread is archived or deleted, or the share expires, and close quietly when T3 Connect is unlinked or guest sharing is turned off. |
| thread.interaction-mode.set | done | Updates the thread projection and indexed interaction mode |
| thread.issue.link | done | Adds a normalized issue linkage without duplicate links |
| thread.issue.unlink | done | Removes the issue matching the normalized tracker key |
| thread.mark-unread | done | Rewinds the visit watermark to just before the latest completion and retires an expired snooze |
| thread.merge_back | done | Records a portable transfer to the parent and formats the merge-back handoff summary matching TS `makeForkDeltaSummary` (user/assistant messages, commands, file changes, checkpoints, handoffs, and empty-delta handling). |
| thread.metadata.update | done | Persists compare-and-set metadata, atomic continuation, title regeneration with provider fallback and retries, and validates `limitRecovery` against reset time, settled/archived state, pending runtime requests, and the latest failed run's root `usage_limit` error item, matching TS. |
| thread.model-selection.set | done | Checks provider availability, changes selection with compatible native resume or portable context, applies Codex `serviceTier`/`fastMode` live via `thread/settings/update` on active turns, compiles Claude selections from the bundled `model-manifest.json` catalog (`effort`, `effortMap`, `fastMode`, `thinking`, `ultracode`, `modelSuffixes`, and `pinnedAlias`), applies Claude live model selection (`applyModelSelection`/`applySelectionLive`: clears `pendingSelection` when unchanged or ineligible, defers model changes to `pendingSelection` only when permission modes match, sends `set_model` only when identity is empty or model changed followed by `apply_flag_settings`, clears identity and logs on failure without failing the command; the Rust Claude process exits after each turn so the next turn launches with the stored model), wires `plan_selection_transition` matching TS `selectionTransition.ts`/`ProviderSwitchService.ts` (non-ACP applies on next turn; ACP rejects model changes when the live session lacks `supportsModelSwitchInSession`), and rejects busy threads only when `instanceChanged` or sessions must be released while a run is active (`preparing`, `starting`, `running`, `waiting`), matching TS `OrchestratorProviderSelectionBusyError`. |
| thread.pin | done | applied to the projection |
| thread.pin.reorder | done | Persists the requested pin order key and avoids bumping unchanged keys |
| thread.pull-request-link.sync | done | Stores snapshots and stacks, normalizes known forge aliases and folds duplicate records. Forgejo and Azure DevOps links keep their authority with the port, and threads from before pull request lists use their legacy linked pull request. Legacy linked and branch pull requests take their key from the URL as the TypeScript legacyThreadPullRequestKey does, and Azure DevOps links on a port keep it. |
| thread.pull-request.link | done | Preserves legacy branch links and matches GitCafe, TanStack Source, GitLab, Bitbucket and Azure DevOps aliases. Forgejo and Azure DevOps links keep their authority with the port, re-linking a dismissed stack member moves it to the end, and a stale legacy linked pull request is cleared. Legacy linked and branch pull requests take their key from the URL as the TypeScript legacyThreadPullRequestKey does, and Azure DevOps links on a port keep it. |
| thread.pull-request.sync | done | Guards workspace, branch, legacy links and thread sequence before applying discovery and replacing the matching legacy link. |
| thread.pull-request.unlink | done | Folds known forge aliases and preserves branch and stack tombstones, including when the unlinked link is already dismissed. Forgejo and Azure DevOps links keep their authority with the port. Legacy linked and branch pull requests take their key from the URL as the TypeScript legacyThreadPullRequestKey does, and Azure DevOps links on a port keep it. |
| thread.pull-request.watch | partial | Polls GitHub CLI checks (including ACTION_REQUIRED approval wakes and 15-minute no-checks tracking), comments/remarks (skipping self and CodeRabbit acknowledgements with a 10-wake cap), merge state (`mergeStateStatus`), conflicts, merge-queue removal, and `BEHIND`/needs-rebase wakes, creates guarded, durable wake messages, resets `remarksThrough`/`remarkIds`/`wakes` on re-watch, and omits `checksPending` unless true when creating a watch like TS. Other forge transports remain. |
| thread.runtime-mode.set | done | Updates the thread projection and indexed runtime mode |
| thread.settle | done | applied to the projection; notifies settlement reactor to close `stopOnSettle` terminals and run `runOnSettle` scripts |
| thread.snooze | done | Validates the future wake time, blocks pending non-`user_input` approvals and non-automatic queued runs unless held behind a recorded usage limit, clears `limitRecovery.snooze`, and records `snoozedAt`, matching TS `Orchestrator.ts`. |
| thread.stop | done | Holds the queue, interrupts the owned provider process, closes output and can cascade to app-owned child threads. Interrupts the active Codex turn and retires an unresponsive provider process. Shared-session and other provider teardown remain. |
| thread.tag.set | done | Adds or removes a tag idempotently without changing activity |
| thread.title.regeneration.complete | done | Accepts matching regeneration results and stores their outcome and completion time |
| thread.tool-overrides.set | done | Persists overrides, guards unfinished work (allowing normalized no-op updates while busy, matching TS `threadToolOverridesEqual`), applies case-insensitive Codex/OpenCode skill switches preserving original spelling, Claude `skillOverrides`/`deniedMcpServers` via `--settings` (filtering out T3 MCP servers matching TS `isT3McpServer`), and OpenCode v1/v2 `skill` deny permission rules, and applies project/thread managed MCP overrides and case-insensitive skill overrides in `mcp_gateway` (`provider_servers` / `issue_provider_credential`) and `tools::list_tools`, matching TS. |
| thread.unarchive | done | applied to the projection |
| thread.unpin | done | applied to the projection |
| thread.unsettle | done | applied to the projection |
| thread.unsnooze | done | Clears the snooze and records the wake time when it was snoozed |
| thread.user-input.dismiss | done | Cancels a pending message-backed user input request without launching a response turn. Dismisses a live Codex or Claude question and returns an empty answer to the provider. |
| thread.visit | done | applied to the projection |

## Project mutations

| Mutation       | Rust status | Notes |
| -------------- | ----------- | ----- |
| project.create | done |  |
| project.update | done |  |
| project.delete | done |  |

## Providers

| Provider            | TS driver         | Rust status | Notes                                                                                                                                                                                                                                      |
| ------------------- | ----------------- | ----------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Codex | CodexDriver | done | App-server runs Codex sessions, including streaming, tools, plans, token usage, nested subagent activity, live approvals and questions, interrupt, resume, model discovery, and usage limits. Managed authentication and the T3 MCP gateway are tracked in their own rows. |
| Claude              | ClaudeDriver      | done        | Runs Claude Code over stream-json: sessions, streaming, approvals, questions, MCP elicitation, resume, interrupt, queueing, steering, attachments, models, skills, usage limits, reset credits and CLI auth. |
| Cursor | CursorDriver | done | Runs the native SDK worker for sessions and streaming, applies the SDK review and sandbox settings, reports account usage limits, and rewinds native conversation checkpoints. |
| Fx | FxDriver | done | Probes CLI status and models, runs ACP sessions, streams tools and reasoning, resolves native approvals, and projects subagent tasks and results into child threads. |
| OpenCode | OpenCodeDriver | done | Runs local or configured HTTP sessions, projects v1 and v2 SSE updates, forwards native approvals and questions, and rewinds native conversation history. |
| Antigravity | AntigravityDriver | done | Runs agy ACP with instance authentication and permission modes. Streams native tool items, resolves approvals and choice prompts, and reads model quota buckets and reset times. |
| Kiro | KiroDriver | done | Runs Kiro ACP v3 with model, effort and permission modes. Streams native tools, resolves approvals, handles steering and projects subagent child threads. |
| Pi | PiDriver | done | Streams Pi RPC tool items and extension requests, injects scoped HTTP MCP tools, resumes native sessions and rolls back by forking at the stored prompt boundary. |
| Muse | MuseDriver | done | Runs MSP sessions with resume, streams revisioned items and deltas, and sends approval choices, question answers and steering to the live turn. |
| ACP registry agents | AcpRegistryDriver | done | Prepares registry agents and runs ACP sessions with live tools, native approvals, typed questions and URL-auth acceptance. Passes scoped MCP connections to agents that advertise HTTP support. |

## Feature areas

| Feature                                                                                        | Rust status | Notes                                                                                  |
| ---------------------------------------------------------------------------------------------- | ----------- | -------------------------------------------------------------------------------------- |
| Provider status checks (installed, auth, models) | done | Refreshes the Codex model catalog and usage limits live, probes Claude installation, sign-in and model catalog, and runs live CLI, HTTP and RPC probes for the other providers. |
| Provider auth / install flows (provider.auth._, provider.install._) | done | Claude CLI sign-in and logout work, and other supported drivers start, complete, cancel and log out sign-in flows and vendor installs. |
| Approvals and runtime requests (runtime-request.respond) | done | Codex command, file-change and permission approvals, supported MCP elicitations, and structured input use live native callbacks. Claude tool permission, structured question and MCP elicitation callbacks are live. |
| Interrupt / stop running turn | done | Interrupts owned live Codex and Claude turns and retires the process tree. Codex turn interrupts are sent over app-server. Claude sends a native interrupt and terminates an unresponsive CLI. Force stop and timeouts retire the process tree. Externally hosted and shared provider sessions require their own lifecycle integration. |
| Checkpoints and turn diffs (orchestration.getTurnDiff, getFullThreadDiff, checkpoint.rollback) | partial | Captures tracked Git scopes, filters proven imports, restores workspaces with guards and rewinds native Codex history. Broader provider-native rollback and legacy checkpoint recovery remain. |
| Scheduled tasks / automations | done | CRUD, scheduler, run-now, webhook HTTP, deliveries and token rotation |
| Prompt suggestions | done | subscribe stream plus post-turn Codex samples when the setting is on |
| Worktrees (vcs.createWorktree, removeWorktree, worktree setup stream) | done | managed worktree add/remove and setup stream/cancel |
| Discovered local servers | done | terminal- and agent-owned web servers, configured URLs, and preview.stopLocalServer |
| Device state / simulators / device hub | done | local/SSH discovery, Expo and Simlock inventories, sessions, Android actions and hub proxy |
| Git actions (pull, refs, switch, create ref, init, stacked actions) | done | pull, refs, switch, create ref, init and stacked actions |
| Pull requests and issues | done | GitHub pull requests and issues, stacks, Linear bindings, local review diffs, and model-written review guides |
| Attachments upload and persistence | done | Signed uploads, chat image persistence, pending delete and asset download |
| Preview sessions and preview tunnel | done | sessions, events, profiles and loopback preview tunnel |
| HTML render / html preview theme | done | subscribeHtmlPreviewTheme stores the viewer palette per thread |
| Voice / dictation / read aloud (/ws/voice, /api/voice/*) | done | HTTP models, cloud speech and synthesis routes, live captions, LLM cleanup, native audio.cpp synthesis in a warm cached worker with in-process LAME MP3 streaming, and MMS-300M word-timing alignment |
| MCP gateway and MCP apps | done | gateway, model context, and live Codex/Claude MCP app toolInfo/callTool/readResource bridge |
| Peer links and thread handoff | done | peerLinks.*, link thread HTTP, and threadHandoff.* |
| Guest shares | done | guestShare.create and /api/guest/* |
| Workflows and delegated tasks | partial | workflows.* RPCs and `delegated_task.*` commands match TS; no JS engine to start workflow runs |
| Usage, diagnostics, resource telemetry | done |  |
| Keybindings (server.upsertKeybinding, server.removeKeybinding) | done |  |
| Text generation (titles, commit messages, branch names) | done | Thread titles use the TypeScript prompts and JSON replies through text generators, Codex, Claude, Cursor, Pi, Antigravity, OpenCode and Muse, with the TypeScript conversation context formatting, fork source history, attachment metadata, linked GitHub pull request and issue lookups, and the thread worktree or project cwd. Commit messages, feature branch names, pull request title and body, and launch-time worktree branch renaming follow the configured writer model and writing style. When the selected provider is disabled, not installed, signed out, cannot generate text or has an exhausted usage window, generation falls back to another ready provider, then to another model of the same provider, in the TypeScript driver order and respecting project overrides. |
| Server updates / storage cleanup | done |  |
