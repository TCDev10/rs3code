import { T, useGT } from "gt-react";
import { GitBranchIcon, FolderGit2Icon } from "lucide-react";
import { useState } from "react";

import { shouldOfferContextSummary } from "~/lib/appMode";
import { Button } from "../ui/button";

export interface RepoOption {
  readonly projectId: string;
  readonly name: string;
  readonly workspaceRoot: string;
}

export interface ChatToCodeModalProps {
  readonly repos: ReadonlyArray<RepoOption>;
  readonly estimatedTokens: number;
  readonly isTurnActive: boolean;
  readonly onCancel: () => void;
  readonly onConfirm: (choice: {
    readonly projectId: string;
    readonly envMode: "local" | "worktree";
    readonly summarizeContext: boolean;
  }) => void;
}

/**
 * Repo/worktree selector modal shown when promoting a scratch Chat thread to Code mode (Fase 4).
 * Full history is preserved by default; optional summarization is offered above ~16k tokens.
 */
export function ChatToCodeModal(props: ChatToCodeModalProps) {
  const gt = useGT();
  const [projectId, setProjectId] = useState(props.repos[0]?.projectId ?? "");
  const [envMode, setEnvMode] = useState<"local" | "worktree">("worktree");
  const offerSummary = shouldOfferContextSummary(props.estimatedTokens);
  const [summarizeContext, setSummarizeContext] = useState(false);

  return (
    <div
      role="dialog"
      aria-modal="true"
      aria-label={gt`Switch to Code mode`}
      className="fixed inset-0 z-50 flex items-center justify-center bg-background/70 p-4 backdrop-blur-xs"
    >
      <div className="flex w-full max-w-md flex-col gap-4 rounded-xl border border-border bg-card p-5 shadow-lg">
        <div>
          <h2 className="font-semibold text-sm text-foreground">
            <T>Switch to Code mode</T>
          </h2>
          <p className="mt-1 text-xs text-muted-foreground">
            <T>
              Choose a repository to unlock filesystem, shell, git, and diff tools. Your
              conversation history and artifacts are preserved.
            </T>
          </p>
        </div>

        {props.isTurnActive ? (
          <p
            role="alert"
            className="rounded-md bg-destructive/10 px-3 py-2 text-xs text-destructive"
          >
            <T>Stop the active turn before switching between Chat and Code mode.</T>
          </p>
        ) : null}

        <label className="flex flex-col gap-1.5 text-xs">
          <span className="font-medium text-foreground">
            <T>Repository</T>
          </span>
          <select
            value={projectId}
            onChange={(event) => setProjectId(event.currentTarget.value)}
            className="h-9 rounded-md border border-border bg-background px-2.5 text-xs text-foreground"
          >
            {props.repos.map((repo) => (
              <option key={repo.projectId} value={repo.projectId}>
                {repo.name} ({repo.workspaceRoot})
              </option>
            ))}
          </select>
        </label>

        <div className="flex flex-col gap-1.5 text-xs">
          <span className="font-medium text-foreground">
            <T>Workspace</T>
          </span>
          <div className="grid grid-cols-2 gap-2">
            <button
              type="button"
              onClick={() => setEnvMode("worktree")}
              className={
                envMode === "worktree"
                  ? "flex items-center justify-center gap-1.5 rounded-md border border-primary bg-primary/10 px-3 py-2 font-medium text-foreground"
                  : "flex items-center justify-center gap-1.5 rounded-md border border-border bg-background px-3 py-2 text-muted-foreground hover:text-foreground"
              }
            >
              <GitBranchIcon className="size-3.5" />
              <T>Worktree</T>
            </button>
            <button
              type="button"
              onClick={() => setEnvMode("local")}
              className={
                envMode === "local"
                  ? "flex items-center justify-center gap-1.5 rounded-md border border-primary bg-primary/10 px-3 py-2 font-medium text-foreground"
                  : "flex items-center justify-center gap-1.5 rounded-md border border-border bg-background px-3 py-2 text-muted-foreground hover:text-foreground"
              }
            >
              <FolderGit2Icon className="size-3.5" />
              <T>Local</T>
            </button>
          </div>
        </div>

        {offerSummary ? (
          <label className="flex items-start gap-2 rounded-md border border-border/70 bg-muted/30 p-2.5 text-xs text-foreground">
            <input
              type="checkbox"
              checked={summarizeContext}
              onChange={(event) => setSummarizeContext(event.currentTarget.checked)}
              className="mt-0.5"
            />
            <span>
              <T>Summarize context before continuing (optional for long chats)</T>
            </span>
          </label>
        ) : null}

        <div className="flex items-center justify-end gap-2">
          <Button type="button" variant="ghost" size="sm" onClick={props.onCancel}>
            <T>Cancel</T>
          </Button>
          <Button
            type="button"
            size="sm"
            disabled={props.isTurnActive || projectId.length === 0}
            onClick={() =>
              props.onConfirm({
                projectId,
                envMode,
                summarizeContext: offerSummary && summarizeContext,
              })
            }
          >
            <T>Switch to Code</T>
          </Button>
        </div>
      </div>
    </div>
  );
}
