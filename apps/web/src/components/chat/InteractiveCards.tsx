import { T, useGT } from "gt-react";
import { ChevronDownIcon, ChevronRightIcon, HelpCircleIcon } from "lucide-react";
import { useState, type ReactNode } from "react";

import { Button } from "../ui/button";
import { Input } from "../ui/input";
import { cn } from "~/lib/utils";

/**
 * Collapsible MCP App group card by server name.
 */
export function McpAppGroupCard(props: {
  readonly serverName: string;
  readonly count: number;
  readonly defaultOpen?: boolean;
  readonly children: ReactNode;
}) {
  const [open, setOpen] = useState(props.defaultOpen ?? false);
  return (
    <div data-mcp-app-group={props.serverName} className="rounded-lg border border-border bg-card">
      <button
        type="button"
        aria-expanded={open}
        onClick={() => setOpen((prev) => !prev)}
        className="flex w-full items-center justify-between gap-2 px-3 py-2 text-left text-xs font-medium text-foreground hover:bg-muted/40"
      >
        <span className="flex min-w-0 items-center gap-1.5">
          {open ? (
            <ChevronDownIcon className="size-3.5 shrink-0 text-muted-foreground" />
          ) : (
            <ChevronRightIcon className="size-3.5 shrink-0 text-muted-foreground" />
          )}
          <span className="truncate">{props.serverName}</span>
        </span>
        <span className="shrink-0 rounded bg-muted px-1.5 py-0.5 text-2xs text-muted-foreground">
          {props.count}
        </span>
      </button>
      {open ? <div className="border-t border-border/70 p-2">{props.children}</div> : null}
    </div>
  );
}

export interface ParsedInlineQuestion {
  readonly question: string;
  readonly options?: ReadonlyArray<string>;
}

/**
 * Extracts a structured inline question block from assistant markdown (` ```question ` fence).
 */
export function extractInlineQuestion(markdown: string): ParsedInlineQuestion | null {
  const match = markdown.match(/```question\s*\r?\n([\s\S]*?)```/i);
  if (!match) return null;
  const raw = (match[1] ?? "").trim();
  if (!raw) return null;
  const lines = raw
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) => line.length > 0);
  if (lines.length === 0) return null;
  const question = lines[0] ?? "";
  const options = lines
    .slice(1)
    .map((line) => line.replace(/^[-*]\s+/, "").trim())
    .filter((line) => line.length > 0);
  return options.length > 0 ? { question, options } : { question };
}

/**
 * Inline interactive question card inside the thread timeline.
 */
export function InlineQuestionCard(props: {
  readonly question: string;
  readonly options?: ReadonlyArray<string>;
  readonly onAnswer: (answer: string) => void;
  readonly disabled?: boolean;
}) {
  const gt = useGT();
  const [custom, setCustom] = useState("");
  const [answered, setAnswered] = useState<string | null>(null);

  const submit = (value: string) => {
    const trimmed = value.trim();
    if (!trimmed || props.disabled || answered !== null) return;
    setAnswered(trimmed);
    props.onAnswer(trimmed);
  };

  return (
    <div
      data-inline-question-card
      className="flex flex-col gap-2.5 rounded-lg border border-border bg-card p-3"
    >
      <div className="flex items-start gap-2 text-xs font-medium text-foreground">
        <HelpCircleIcon className="mt-0.5 size-3.5 shrink-0 text-primary" />
        <span>{props.question}</span>
      </div>
      {answered !== null ? (
        <div className="rounded bg-muted/50 px-2.5 py-1.5 text-xs text-muted-foreground">
          <T>Answered:</T> <span className="text-foreground">{answered}</span>
        </div>
      ) : (
        <>
          {props.options && props.options.length > 0 ? (
            <div className="flex flex-wrap gap-1.5">
              {props.options.map((option) => (
                <button
                  key={option}
                  type="button"
                  disabled={props.disabled}
                  onClick={() => submit(option)}
                  className={cn(
                    "rounded-md border border-border bg-background px-2.5 py-1 text-xs text-foreground transition-colors hover:bg-muted",
                    props.disabled && "opacity-60",
                  )}
                >
                  {option}
                </button>
              ))}
            </div>
          ) : null}
          <div className="flex items-center gap-2">
            <Input
              value={custom}
              disabled={props.disabled}
              onChange={(event) => setCustom(event.currentTarget.value)}
              onKeyDown={(event) => {
                if (event.key === "Enter") {
                  event.preventDefault();
                  submit(custom);
                }
              }}
              placeholder={gt`Write a custom answer…`}
              size="sm"
              className="flex-1"
            />
            <Button
              type="button"
              size="sm"
              disabled={props.disabled || custom.trim().length === 0}
              onClick={() => submit(custom)}
            >
              <T>Send</T>
            </Button>
          </div>
        </>
      )}
    </div>
  );
}
