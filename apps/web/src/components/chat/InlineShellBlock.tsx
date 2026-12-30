import { T, useGT } from "gt-react";
import {
  CheckIcon,
  CopyIcon,
  PlayIcon,
  RotateCwIcon,
  SquareIcon,
  TerminalIcon,
} from "lucide-react";
import { useState } from "react";

import { Button } from "../ui/button";
import { cn } from "~/lib/utils";

export type InlineShellStatus = "idle" | "running" | "completed" | "failed" | "stopped";

export interface InlineShellBlockProps {
  readonly command: string;
  readonly output?: string;
  readonly status?: InlineShellStatus;
  readonly exitCode?: number | null;
  readonly onRun?: (command: string) => void;
  readonly onStop?: () => void;
  readonly className?: string;
}

/**
 * Runnable inline shell block rendered in Code mode with output, stop, rerun, and copy controls.
 */
export function InlineShellBlock(props: InlineShellBlockProps) {
  const gt = useGT();
  const status = props.status ?? "idle";
  const [copied, setCopied] = useState(false);

  const handleCopy = async () => {
    try {
      await navigator.clipboard.writeText(props.command);
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1500);
    } catch {
      // Clipboard may be unavailable in restricted contexts.
    }
  };

  return (
    <div
      data-inline-shell-block
      data-workspace-area="terminal"
      className={cn("overflow-hidden rounded-lg border border-border bg-card", props.className)}
    >
      <div className="flex items-center justify-between gap-2 border-b border-border/70 bg-muted/40 px-3 py-1.5">
        <div className="flex min-w-0 items-center gap-1.5 text-2xs font-medium text-muted-foreground">
          <TerminalIcon className="size-3.5 shrink-0" />
          <span className="truncate font-mono text-foreground">{props.command}</span>
        </div>
        <div className="flex shrink-0 items-center gap-1">
          {props.exitCode !== undefined && props.exitCode !== null ? (
            <span
              className={cn(
                "rounded px-1.5 py-0.5 font-mono text-2xs",
                props.exitCode === 0
                  ? "bg-muted text-muted-foreground"
                  : "bg-destructive/10 text-destructive",
              )}
            >
              {props.exitCode}
            </span>
          ) : null}
          {status === "running" && props.onStop ? (
            <Button
              type="button"
              variant="ghost"
              size="icon-xs"
              aria-label={gt`Stop command`}
              onClick={props.onStop}
            >
              <SquareIcon className="size-3" />
            </Button>
          ) : props.onRun ? (
            <Button
              type="button"
              variant="ghost"
              size="icon-xs"
              aria-label={status === "idle" ? gt`Run command` : gt`Rerun command`}
              onClick={() => props.onRun?.(props.command)}
            >
              {status === "idle" ? (
                <PlayIcon className="size-3" />
              ) : (
                <RotateCwIcon className="size-3" />
              )}
            </Button>
          ) : null}
          <Button
            type="button"
            variant="ghost"
            size="icon-xs"
            aria-label={gt`Copy command`}
            onClick={() => {
              void handleCopy();
            }}
          >
            {copied ? <CheckIcon className="size-3" /> : <CopyIcon className="size-3" />}
          </Button>
        </div>
      </div>
      {props.output ? (
        <pre className="m-0 max-h-60 overflow-auto p-3 font-mono text-xs leading-relaxed text-foreground whitespace-pre-wrap break-words">
          {props.output}
        </pre>
      ) : status === "running" ? (
        <div className="px-3 py-2 text-xs text-muted-foreground">
          <T>Running…</T>
        </div>
      ) : null}
    </div>
  );
}
