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
| RPC methods and streams                                | 274   | 18   | 12      | 16         | 228     |
| HTTP endpoints                                         | 94    | 9    | 1       | 0          | 84      |
| Orchestration commands (orchestration.dispatchCommand) | 65    | 8    | 3       | 0          | 54      |
| Project mutations                                      | 3     | 3    | 0       | 0          | 0       |
| Providers                                              | 10    | 0    | 1       | 0          | 9       |
| Feature areas                                          | 24    | 0    | 2       | 8          | 14      |
| **Total**                                              | 470   | 38   | 19      | 24         | 389     |

100% parity means every row below is **done** and verified on the PC.

## RPC methods and streams

| Method                                      | Kind    | Rust status | Notes                                                                                                                                                  |
| ------------------------------------------- | ------- | ----------- | ------------------------------------------------------------------------------------------------------------------------------------------------------ |
| server.upsertKeybinding                     | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| server.removeKeybinding                     | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| server.probe                                | request | done        | returns serverTime                                                                                                                                     |
| server.getConfig                            | request | partial     | provider statuses come from the TS status cache on disk; no live provider checks                                                                       |
| server.refreshProviders                     | request | partial     | returns cached provider statuses; no refresh                                                                                                           |
| server.getProviderRuntimeModeLimits         | request | empty stub  | returns no limits                                                                                                                                      |
| server.updateProvider                       | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| provider.consumeResetCredit                 | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| provider.auth.start                         | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| provider.auth.respond                       | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| provider.auth.complete                      | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| provider.chatgpt.reconnect-profile          | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| provider.chatgpt.import-profile             | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| provider.chatgpt.handoff.subscribe          | stream  | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| provider.auth.cancel                        | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| provider.auth.removeMethod                  | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| provider.auth.logout                        | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| provider.auth.subscribe                     | stream  | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| provider.install.start                      | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| provider.install.cancel                     | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| provider.install.subscribe                  | stream  | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| provider.install.remove                     | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| server.getNpmRelease                        | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| server.updateServer                         | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| server.updateServerWithProgress             | stream  | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| server.commitDesktopUpdate                  | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| tools.list                                  | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| tools.agentMcpServers                       | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| server.runStorageCleanup                    | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| server.getStorageCleanupReport              | stream  | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| server.getDatabaseStorage                   | stream  | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| threadHandoff.options                       | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| threadHandoff.start                         | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| threadHandoff.cancel                        | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| threadHandoff.adopt                         | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| server.reclaimDatabaseSpace                 | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| peerLinks.list                              | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| peerLinks.names                             | request | empty stub  | returns no links                                                                                                                                       |
| peerLinks.link                              | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| peerLinks.unlink                            | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| peerLinks.subscribeThread                   | stream  | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| peerLinks.threadHistoryPage                 | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| peerLinks.threadItem                        | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| peerLinks.pairClient                        | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| peerLinks.pairLink                          | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| peerLinks.answerRequest                     | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| server.getSettings                          | request | done        | settings.json read/patch                                                                                                                               |
| server.updateSettings                       | request | done        | settings.json read/patch                                                                                                                               |
| server.discoverSourceControl                | request | empty stub  | returns empty VCS and provider lists                                                                                                                   |
| server.checkSecretSource                    | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| server.searchAcpRegistry                    | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| server.prepareAcpRegistryAgent              | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| server.uninstallAcpRegistryManagedBinary    | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| server.acceptAcpRegistryUrlAuth             | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| server.listAcpRegistrySessions              | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| server.importAcpRegistrySession             | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| server.deleteAcpRegistrySession             | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| server.listAcpRegistryProviders             | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| server.setAcpRegistryProvider               | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| server.disableAcpRegistryProvider           | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| server.logoutAcpRegistry                    | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| server.getTraceDiagnostics                  | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| server.getProcessDiagnostics                | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| server.getHostResources                     | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| server.getProcessResourceHistory            | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| server.getResourceTelemetryHistory          | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| server.retryResourceTelemetry               | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| server.checkOtlpEndpoint                    | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| server.listTextGeneratorModels              | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| server.prepareTriage                        | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| server.getUsageSummary                      | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| server.refreshUsageRates                    | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| server.signalProcess                        | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| cloud.getRelayClientStatus                  | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| cloud.installRelayClient                    | stream  | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| server.reportClientActivity                 | request | partial     | accepted and ignored (no idle/activity tracking)                                                                                                       |
| pullRequests.list                           | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| pullRequests.listStats                      | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| pullRequests.filterOptions                  | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| pullRequests.routing                        | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| pullRequests.routingIdentity                | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| pullRequests.summary                        | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| pullRequests.stack                          | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| pullRequests.linkedThreads                  | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| pullRequests.detail                         | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| pullRequests.preview                        | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| pullRequests.checks                         | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| pullRequests.activity                       | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| pullRequests.reviewGuide                    | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| pullRequests.generateReviewGuide            | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| pullRequests.threadComments                 | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| pullRequests.diffFileContents               | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| pullRequests.filesViewed                    | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| pullRequests.changeBreakdown                | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| pullRequests.setFilesViewed                 | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| pullRequests.runAction                      | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| pullRequests.update                         | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| pullRequests.comment                        | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| pullRequests.updateComment                  | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| pullRequests.submitReview                   | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| pullRequests.replyToThread                  | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| pullRequests.setThreadResolution            | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| pullRequests.setReaction                    | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| pullRequests.invalidate                     | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| pullRequests.reportState                    | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| pullRequests.subscribeRefreshes             | stream  | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| pullRequests.subscribeLinkedThreadRefreshes | stream  | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| pullRequests.reviewerCandidates             | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| pullRequests.requestReviewers               | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| pullRequests.labelCandidates                | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| pullRequests.setLabels                      | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| issues.list                                 | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| issues.detail                               | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| issues.linkedThreads                        | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| issues.comments                             | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| issues.templates                            | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| issues.candidates                           | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| issues.create                               | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| issues.comment                              | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| issues.update                               | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| issues.setState                             | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| issues.react                                | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| issueTrackers.list                          | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| issueTrackers.connect                       | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| issueTrackers.bindProject                   | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| sourceControl.lookupRepository              | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| sourceControl.cloneRepository               | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| sourceControl.signInStart                   | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| sourceControl.signInWait                    | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| sourceControl.signInCancel                  | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| sourceControl.appAccess                     | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| sourceControl.starred                       | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| sourceControl.star                          | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| projectClone.start                          | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| projectClone.cancel                         | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| projectClone.retry                          | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| subscribeProjectClones                      | stream  | empty stub  | stream stays open and never emits                                                                                                                      |
| sourceControl.publishRepository             | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| projects.searchEntries                      | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| projects.searchContents                     | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| projects.listEntries                        | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| projects.listIgnoredFiles                   | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| projects.readFile                           | request | done        | reads file with 1 MiB cap                                                                                                                              |
| projects.writeFile                          | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| projects.mutate                             | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| projects.ensureScratch                      | request | done        | creates scratch project                                                                                                                                |
| projects.createNew                          | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| projects.createFromThread                   | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| threads.moveWorkspace                       | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| shell.openInEditor                          | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| filesystem.getMetadata                      | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| filesystem.browse                           | request | done        | directory listing for the folder picker                                                                                                                |
| workspace.listFolders                       | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| workspace.scanFolders                       | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| workspace.taskFolder                        | request | empty stub  | returns taskFolder null                                                                                                                                |
| workspace.addTaskFolderRepository           | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| workspace.layoutCommands                    | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| workspace.approveLayoutCommands             | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| agentSessions.scan                          | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| agentSessions.import                        | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| assets.createUrl                            | request | done        | signed asset URLs served by /api/assets                                                                                                                |
| assets.persistChatAttachments               | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| attachments.createUploadUrl                 | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| attachments.delete                          | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| mcpApps.callTool                            | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| mcpApps.toolInfo                            | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| mcpApps.updateModelContext                  | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| mcpApps.readResource                        | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| provider.uploadFeedback                     | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| provider.mcpSignIn.start                    | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| provider.mcpSignIn.complete                 | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| mcpGateway.servers                          | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| mcpGateway.serverIcons                      | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| mcpGateway.signIn.start                     | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| mcpGateway.signIn.complete                  | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| mcpGateway.signOut                          | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| subscribeVcsBranch                          | stream  | partial     | git status/branch via git CLI; refreshed only on explicit refresh calls, no file watching                                                              |
| vcs.refreshBranch                           | request | partial     | git status/branch via git CLI; refreshed only on explicit refresh calls, no file watching                                                              |
| subscribeVcsStatus                          | stream  | partial     | git status/branch via git CLI; refreshed only on explicit refresh calls, no file watching                                                              |
| vcs.pull                                    | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| vcs.refreshStatus                           | request | partial     | git status/branch via git CLI; refreshed only on explicit refresh calls, no file watching                                                              |
| subscribeWorktreeSetup                      | stream  | empty stub  | returns null                                                                                                                                           |
| worktreeSetup.cancel                        | request | empty stub  | returns cancelled false                                                                                                                                |
| git.runStackedAction                        | stream  | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| git.resolvePullRequest                      | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| git.preparePullRequestThread                | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| vcs.listRefs                                | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| vcs.createWorktree                          | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| vcs.removeWorktree                          | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| vcs.createRef                               | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| vcs.switchRef                               | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| vcs.init                                    | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| review.getBranchCommits                     | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| review.getDiffPreview                       | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| review.getDiffFileContents                  | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| terminal.open                               | request | done        | portable-pty terminals                                                                                                                                 |
| terminal.attach                             | stream  | done        | portable-pty terminals                                                                                                                                 |
| terminal.observe                            | stream  | done        | portable-pty terminals                                                                                                                                 |
| terminal.write                              | request | done        | portable-pty terminals                                                                                                                                 |
| terminal.resize                             | request | done        | portable-pty terminals                                                                                                                                 |
| terminal.clear                              | request | done        | portable-pty terminals                                                                                                                                 |
| terminal.close                              | request | done        | portable-pty terminals                                                                                                                                 |
| preview.open                                | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| preview.resize                              | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| preview.adjust                              | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| preview.close                               | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| preview.list                                | request | empty stub  | returns no sessions                                                                                                                                    |
| preview.clearProfile                        | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| preview.reportProfiles                      | request | empty stub  | returns null, profiles not stored                                                                                                                      |
| preview.reportStatus                        | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| subscribePreviewEvents                      | stream  | empty stub  | stream stays open and never emits                                                                                                                      |
| subscribeHtmlPreviewTheme                   | stream  | empty stub  | stream stays open and never emits                                                                                                                      |
| preview.stopLocalServer                     | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| subscribeDiscoveredLocalServers             | stream  | empty stub  | returns empty server list                                                                                                                              |
| device.testHost                             | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| device.easAccount                           | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| device.simlockIdentity                      | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| device.list                                 | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| device.configure                            | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| device.open                                 | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| device.close                                | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| device.shutdown                             | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| device.detail                               | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| device.action                               | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| subscribeDeviceState                        | stream  | empty stub  | returns disabled empty device state                                                                                                                    |
| orchestration.dispatchCommand               | request | partial     | message.dispatch (Codex exec only) and thread archive/unarchive/delete/rename/visit/settle/pin/stop; other command types are recorded but not acted on |
| orchestration.getTurnDiff                   | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| orchestration.getFullThreadDiff             | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| orchestration.searchThread                  | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| orchestration.searchThreadStream            | stream  | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| orchestration.searchThreads                 | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| orchestration.getArchivedShellSnapshot      | request | partial     | archived threads; projects always empty                                                                                                                |
| orchestration.getThreadFamily               | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| orchestration.getThreadTitles               | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| orchestration.getThreadLinkMetadata         | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| orchestration.getWorktreeThreadIds          | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| orchestration.getOlderSettledThreads        | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| orchestration.getThreadProjection           | request | done        | thread projection from SQLite                                                                                                                          |
| orchestration.stopWorkflow                  | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| orchestration.forceStopThread               | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| orchestration.getWorkflowScript             | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| orchestration.getNativeChildWork            | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| orchestration.getTurnItem                   | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| orchestration.launchThread                  | request | partial     | creates thread shell; worktree strategies and provider checks not handled                                                                              |
| orchestration.subscribeShell                | stream  | done        | snapshot plus later project/thread changes                                                                                                             |
| orchestration.subscribeThread               | stream  | done        | snapshot plus live thread changes                                                                                                                      |
| orchestration.subscribeCommandOutput        | stream  | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| orchestration.subscribePromptSuggestion     | stream  | empty stub  | returns null                                                                                                                                           |
| subscribeTerminalMetadata                   | stream  | done        | PTY metadata snapshot and updates                                                                                                                      |
| subscribeServerConfig                       | stream  | partial     | snapshot plus settings updates; provider status changes are not pushed                                                                                 |
| subscribeServerLifecycle                    | stream  | partial     | welcome event only; no readiness/shutdown events                                                                                                       |
| workflows.subscribe                         | stream  | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| workflows.counts                            | stream  | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| workflows.get                               | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| workflows.about                             | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| workflows.answer                            | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| workflows.resume                            | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| workflows.cancel                            | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| workflows.getDefinition                     | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| workflows.saveDefinition                    | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| workflows.deleteDefinition                  | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| scheduledTasks.subscribe                    | stream  | empty stub  | returns empty task list                                                                                                                                |
| scheduledTasks.upsert                       | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| scheduledTasks.setEnabled                   | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| scheduledTasks.delete                       | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| scheduledTasks.runNow                       | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| scheduledTasks.rotateWebhookToken           | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| guestShare.create                           | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| secrets.answerRequest                       | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| agentFeedback.answerRequest                 | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| scheduledTasks.listWebhookDeliveries        | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| scheduledTasks.getWebhookDelivery           | request | missing     | unimplemented: Rust answers with a defect                                                                                                              |
| subscribeAuthAccess                         | stream  | empty stub  | stream stays open and never emits                                                                                                                      |
| subscribeResourceTelemetry                  | stream  | missing     | unimplemented: Rust answers with a defect                                                                                                              |

## HTTP endpoints

| Method | Path                                            | Rust status | Notes                                                                        |
| ------ | ----------------------------------------------- | ----------- | ---------------------------------------------------------------------------- |
| GET    | /.well-known/t3/environment                     | done        | environment descriptor                                                       |
| GET    | /api/auth/session                               | done        | session state                                                                |
| POST   | /api/auth/browser-session                       | done        | bootstrap credential exchange                                                |
| POST   | /oauth/token                                    | partial     | token exchange for the desktop bootstrap flow; other grant types not checked |
| POST   | /api/auth/websocket-ticket                      | done        | issues WS ticket                                                             |
| POST   | /api/auth/websocket-ticket/:use                 | missing     | not routed (404)                                                             |
| POST   | /api/auth/pairing-token                         | missing     | not routed (404)                                                             |
| POST   | /api/auth/pairing-links/revoke                  | missing     | not routed (404)                                                             |
| POST   | /api/auth/clients/revoke                        | missing     | not routed (404)                                                             |
| POST   | /api/auth/connect-devices/approve               | missing     | not routed (404)                                                             |
| POST   | /api/auth/connect-devices/revoke                | missing     | not routed (404)                                                             |
| POST   | /api/auth/clients/revoke-others                 | missing     | not routed (404)                                                             |
| GET    | /.well-known/oauth-protected-resource           | missing     | not routed (404)                                                             |
| GET    | /.well-known/oauth-protected-resource/mcp       | missing     | not routed (404)                                                             |
| GET    | /.well-known/oauth-authorization-server         | missing     | not routed (404)                                                             |
| POST   | /oauth/mcp/register                             | missing     | not routed (404)                                                             |
| GET    | /oauth/mcp/authorize                            | missing     | not routed (404)                                                             |
| POST   | /oauth/mcp/approval                             | missing     | not routed (404)                                                             |
| POST   | /oauth/mcp/decision                             | missing     | not routed (404)                                                             |
| POST   | /oauth/mcp/token                                | missing     | not routed (404)                                                             |
| POST   | /oauth/mcp/revoke                               | missing     | not routed (404)                                                             |
| GET    | /api/orchestration/shell                        | missing     | not routed (404)                                                             |
| GET    | /api/orchestration/threads/:threadId            | missing     | not routed (404)                                                             |
| GET    | /api/orchestration/threads/:threadId/transcript | missing     | not routed (404)                                                             |
| GET    | /api/orchestration/threads/:threadId/bounded    | missing     | not routed (404)                                                             |
| GET    | /api/orchestration/threads/:threadId/history    | missing     | not routed (404)                                                             |
| GET    | /api/projects                                   | done        | project snapshot                                                             |
| POST   | /api/projects/mutate                            | done        | project.create/update/delete                                                 |
| POST   | /api/pull-requests/diff                         | missing     | not routed (404)                                                             |
| GET    | /api/voice/synthesis/:provider/models           | missing     | not routed (404)                                                             |
| POST   | /api/voice/synthesis/:provider/stream           | missing     | not routed (404)                                                             |
| POST   | /api/voice/synthesis/timings                    | missing     | not routed (404)                                                             |
| POST   | /api/voice/synthesis/math                       | missing     | not routed (404)                                                             |
| POST   | /api/voice/synthesis/local/prepare              | missing     | not routed (404)                                                             |
| POST   | /api/voice/synthesis/local/models/download      | missing     | not routed (404)                                                             |
| POST   | /api/voice/synthesis/local/models/cancel        | missing     | not routed (404)                                                             |
| POST   | /api/voice/synthesis/local/models/link          | missing     | not routed (404)                                                             |
| POST   | /api/voice/synthesis/local/models/remove        | missing     | not routed (404)                                                             |
| GET    | /api/voice/cloud/keys                           | missing     | not routed (404)                                                             |
| POST   | /api/voice/cloud/:provider/key                  | missing     | not routed (404)                                                             |
| POST   | /api/voice/cloud/openrouter/sign-in             | missing     | not routed (404)                                                             |
| POST   | /api/voice/cloud/openrouter/sign-in/code        | missing     | not routed (404)                                                             |
| POST   | /api/voice/cloud/openrouter/sign-in/status      | missing     | not routed (404)                                                             |
| GET    | /api/voice/cloud/openrouter/callback            | missing     | not routed (404)                                                             |
| GET    | /api/voice/cloud/openrouter/models              | missing     | not routed (404)                                                             |
| POST   | /api/voice/cloud/:provider/transcribe           | missing     | not routed (404)                                                             |
| GET    | /api/voice/status                               | missing     | not routed (404)                                                             |
| POST   | /api/voice/models/prepare                       | missing     | not routed (404)                                                             |
| POST   | /api/voice/models/unload                        | missing     | not routed (404)                                                             |
| GET    | /api/voice/models                               | missing     | not routed (404)                                                             |
| POST   | /api/voice/models/download                      | missing     | not routed (404)                                                             |
| POST   | /api/voice/models/select                        | missing     | not routed (404)                                                             |
| POST   | /api/voice/models/cancel                        | missing     | not routed (404)                                                             |
| POST   | /api/voice/models/remove                        | missing     | not routed (404)                                                             |
| POST   | /api/voice/models/link                          | missing     | not routed (404)                                                             |
| POST   | /api/voice/acceleration                         | missing     | not routed (404)                                                             |
| POST   | /api/voice/model-unload-timeout                 | missing     | not routed (404)                                                             |
| POST   | /api/voice/transcribe                           | missing     | not routed (404)                                                             |
| POST   | /api/voice/post-process                         | missing     | not routed (404)                                                             |
| POST   | /api/connect/link-proof                         | missing     | not routed (404)                                                             |
| POST   | /api/connect/relay-config                       | missing     | not routed (404)                                                             |
| GET    | /api/connect/link-state                         | missing     | not routed (404)                                                             |
| POST   | /api/connect/reachability                       | missing     | not routed (404)                                                             |
| POST   | /api/connect/unlink                             | missing     | not routed (404)                                                             |
| POST   | /api/connect/preferences                        | missing     | not routed (404)                                                             |
| POST   | /api/connect/live-activity-preference           | missing     | not routed (404)                                                             |
| POST   | /api/t3-connect/health                          | missing     | not routed (404)                                                             |
| POST   | /api/t3-connect/mint-credential                 | missing     | not routed (404)                                                             |
| POST   | /api/peer-link/client-pairing                   | missing     | not routed (404)                                                             |
| GET    | /.well-known/t3/desktop-readiness               | missing     | not routed (404)                                                             |
| POST   | /api/observability/v1/traces                    | missing     | not routed (404)                                                             |
| GET    | /api/assets/*                                   | done        | signed asset files                                                           |
| POST   | /api/attachments/upload/*                       | missing     | not routed (404)                                                             |
| GET    | /ws                                             | done        | Effect RPC over WebSocket                                                    |
| GET    | /ws/voice                                       | missing     | not routed (404)                                                             |
| GET    | /api/voice/synthesis/audio                      | missing     | not routed (404)                                                             |
| GET    | /api/preview/tunnel                             | missing     | not routed (404)                                                             |
| *      | /mcp/up/*                                       | missing     | not routed (404)                                                             |
| *      | /api/device-hub/*                               | missing     | not routed (404)                                                             |
| GET    | /api/links/thread/stream                        | missing     | not routed (404)                                                             |
| GET    | /api/links/thread/history                       | missing     | not routed (404)                                                             |
| GET    | /api/links/thread/item                          | missing     | not routed (404)                                                             |
| POST   | /api/guest/redeem                               | missing     | not routed (404)                                                             |
| POST   | /api/guest/messages                             | missing     | not routed (404)                                                             |
| GET    | /api/guest/stream                               | missing     | not routed (404)                                                             |
| GET    | /api/guest/session                              | missing     | not routed (404)                                                             |
| GET    | /api/guest/render                               | missing     | not routed (404)                                                             |
| GET    | /api/guest/item                                 | missing     | not routed (404)                                                             |
| GET    | /api/guest/history                              | missing     | not routed (404)                                                             |
| GET    | /api/guest/command-output                       | missing     | not routed (404)                                                             |
| GET    | /api/guest/attachment                           | missing     | not routed (404)                                                             |
| GET    | /api/guest/media                                | missing     | not routed (404)                                                             |
| GET    | /callback                                       | missing     | not routed (404)                                                             |
| GET    | * (static web client + SPA fallback)            | done        | serves apps/web build                                                        |

## Orchestration commands

| Command                                        | Rust status | Notes                                                                                                                       |
| ---------------------------------------------- | ----------- | --------------------------------------------------------------------------------------------------------------------------- |
| checkpoint.rollback                            | missing     | event appended, command has no effect                                                                                       |
| defer_start                                    | missing     | event appended, command has no effect                                                                                       |
| delegated_task.completion-delivery.acknowledge | missing     | event appended, command has no effect                                                                                       |
| delegated_task.completion-delivery.dispose     | missing     | event appended, command has no effect                                                                                       |
| delegated_task.request                         | missing     | event appended, command has no effect                                                                                       |
| delegated_task.wake-policy                     | missing     | event appended, command has no effect                                                                                       |
| message.dispatch                               | partial     | starts a Codex `exec`/`exec resume` turn; attachments, steering, queueing, runtime requests and other providers not handled |
| notification.delivery.accept                   | missing     | event appended, command has no effect                                                                                       |
| prepared-run.fail                              | missing     | event appended, command has no effect                                                                                       |
| prepared-run.progress                          | missing     | event appended, command has no effect                                                                                       |
| prepared-run.release                           | missing     | event appended, command has no effect                                                                                       |
| prepared-run.retry                             | missing     | event appended, command has no effect                                                                                       |
| provider-session.detach                        | missing     | event appended, command has no effect                                                                                       |
| provider.switch                                | missing     | event appended, command has no effect                                                                                       |
| queue.resume                                   | missing     | event appended, command has no effect                                                                                       |
| queue_after_active                             | missing     | event appended, command has no effect                                                                                       |
| queued-message.promote-to-steer                | missing     | event appended, command has no effect                                                                                       |
| queued-run.cancel                              | missing     | event appended, command has no effect                                                                                       |
| queued-run.edit                                | missing     | event appended, command has no effect                                                                                       |
| queued-run.reorder                             | missing     | event appended, command has no effect                                                                                       |
| queued-run.start                               | missing     | event appended, command has no effect                                                                                       |
| restart_active                                 | missing     | event appended, command has no effect                                                                                       |
| run.interrupt                                  | missing     | event appended, command has no effect                                                                                       |
| runtime-request.respond                        | missing     | event appended, command has no effect                                                                                       |
| start_immediately                              | missing     | event appended, command has no effect                                                                                       |
| steer_active                                   | missing     | event appended, command has no effect                                                                                       |
| subagent.stop                                  | missing     | event appended, command has no effect                                                                                       |
| thread.active.reorder                          | missing     | event appended, command has no effect                                                                                       |
| thread.archive                                 | done        | applied to the projection                                                                                                   |
| thread.auto-settle                             | missing     | event appended, command has no effect                                                                                       |
| thread.auto-settle.set                         | missing     | event appended, command has no effect                                                                                       |
| thread.create                                  | missing     | event appended, command has no effect                                                                                       |
| thread.created.record                          | missing     | event appended, command has no effect                                                                                       |
| thread.delete                                  | done        | applied to the projection                                                                                                   |
| thread.fork                                    | missing     | event appended, command has no effect                                                                                       |
| thread.group.set                               | missing     | event appended, command has no effect                                                                                       |
| thread.guest-message.dismiss                   | missing     | event appended, command has no effect                                                                                       |
| thread.guest-share.close                       | missing     | event appended, command has no effect                                                                                       |
| thread.interaction-mode.set                    | missing     | event appended, command has no effect                                                                                       |
| thread.issue.link                              | missing     | event appended, command has no effect                                                                                       |
| thread.issue.unlink                            | missing     | event appended, command has no effect                                                                                       |
| thread.mark-unread                             | missing     | event appended, command has no effect                                                                                       |
| thread.merge_back                              | missing     | event appended, command has no effect                                                                                       |
| thread.metadata.update                         | partial     | title only                                                                                                                  |
| thread.model-selection.set                     | missing     | event appended, command has no effect                                                                                       |
| thread.pin                                     | done        | applied to the projection                                                                                                   |
| thread.pin.reorder                             | missing     | event appended, command has no effect                                                                                       |
| thread.pull-request-link.sync                  | missing     | event appended, command has no effect                                                                                       |
| thread.pull-request.link                       | missing     | event appended, command has no effect                                                                                       |
| thread.pull-request.sync                       | missing     | event appended, command has no effect                                                                                       |
| thread.pull-request.unlink                     | missing     | event appended, command has no effect                                                                                       |
| thread.pull-request.watch                      | missing     | event appended, command has no effect                                                                                       |
| thread.runtime-mode.set                        | missing     | event appended, command has no effect                                                                                       |
| thread.settle                                  | done        | applied to the projection                                                                                                   |
| thread.snooze                                  | missing     | event appended, command has no effect                                                                                       |
| thread.stop                                    | partial     | marks active runs interrupted in the DB; the Codex process is not killed                                                    |
| thread.tag.set                                 | missing     | event appended, command has no effect                                                                                       |
| thread.title.regeneration.complete             | missing     | event appended, command has no effect                                                                                       |
| thread.tool-overrides.set                      | missing     | event appended, command has no effect                                                                                       |
| thread.unarchive                               | done        | applied to the projection                                                                                                   |
| thread.unpin                                   | done        | applied to the projection                                                                                                   |
| thread.unsettle                                | done        | applied to the projection                                                                                                   |
| thread.unsnooze                                | missing     | event appended, command has no effect                                                                                       |
| thread.user-input.dismiss                      | missing     | event appended, command has no effect                                                                                       |
| thread.visit                                   | done        | applied to the projection                                                                                                   |

## Project mutations

| Mutation       | Rust status | Notes |
| -------------- | ----------- | ----- |
| project.create | done        |       |
| project.update | done        |       |
| project.delete | done        |       |

## Providers

| Provider            | TS driver         | Rust status | Notes                                                                                                                                                                                                                                      |
| ------------------- | ----------------- | ----------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Codex               | CodexDriver       | partial     | runs `codex exec --json` and `codex exec resume`; no app-server protocol, so no approvals, runtime requests, user-input questions, interrupts that kill the process, streaming tool items, plans, subagents, model catalog or usage limits |
| Claude              | ClaudeDriver      | missing     | no Rust driver                                                                                                                                                                                                                             |
| Cursor              | CursorDriver      | missing     | no Rust driver                                                                                                                                                                                                                             |
| Fx                  | FxDriver          | missing     | no Rust driver                                                                                                                                                                                                                             |
| OpenCode            | OpenCodeDriver    | missing     | no Rust driver                                                                                                                                                                                                                             |
| Antigravity         | AntigravityDriver | missing     | no Rust driver                                                                                                                                                                                                                             |
| Kiro                | KiroDriver        | missing     | no Rust driver                                                                                                                                                                                                                             |
| Pi                  | PiDriver          | missing     | no Rust driver                                                                                                                                                                                                                             |
| Muse                | MuseDriver        | missing     | no Rust driver                                                                                                                                                                                                                             |
| ACP registry agents | AcpRegistryDriver | missing     | no Rust driver                                                                                                                                                                                                                             |

## Feature areas

| Feature                                                                                        | Rust status | Notes                                                                |
| ---------------------------------------------------------------------------------------------- | ----------- | -------------------------------------------------------------------- |
| Provider status checks (installed, auth, models)                                               | partial     | seeded from the TS status cache files only                           |
| Provider auth / install flows (provider.auth._, provider.install._)                            | missing     |                                                                      |
| Approvals and runtime requests (runtime-request.respond)                                       | missing     | Codex exec never asks for approvals                                  |
| Interrupt / stop running turn                                                                  | partial     | thread.stop updates DB only                                          |
| Checkpoints and turn diffs (orchestration.getTurnDiff, getFullThreadDiff, checkpoint.rollback) | missing     |                                                                      |
| Scheduled tasks / automations                                                                  | empty stub  | scheduledTasks.subscribe returns no tasks; upsert/run/delete missing |
| Prompt suggestions                                                                             | empty stub  |                                                                      |
| Worktrees (vcs.createWorktree, removeWorktree, worktree setup stream)                          | empty stub  | setup stream returns null; create/remove missing                     |
| Discovered local servers                                                                       | empty stub  |                                                                      |
| Device state / simulators / device hub                                                         | empty stub  |                                                                      |
| Git actions (pull, refs, switch, create ref, init, stacked actions)                            | missing     | status and branch reads exist                                        |
| Pull requests and issues                                                                       | missing     |                                                                      |
| Attachments upload and persistence                                                             | missing     | POST /api/attachments/upload/* not routed                            |
| Preview sessions and preview tunnel                                                            | empty stub  | preview.list empty                                                   |
| HTML render / html preview theme                                                               | empty stub  |                                                                      |
| Voice / dictation / read aloud (/ws/voice, /api/voice/*)                                       | missing     |                                                                      |
| MCP gateway and MCP apps                                                                       | missing     |                                                                      |
| Peer links and thread handoff                                                                  | empty stub  | peerLinks.names returns no links                                     |
| Guest shares                                                                                   | missing     |                                                                      |
| Workflows and delegated tasks                                                                  | missing     |                                                                      |
| Usage, diagnostics, resource telemetry                                                         | missing     |                                                                      |
| Keybindings (server.upsertKeybinding, server.removeKeybinding)                                 | missing     |                                                                      |
| Text generation (titles, commit messages, branch names)                                        | missing     |                                                                      |
| Server updates / storage cleanup                                                               | missing     |                                                                      |
