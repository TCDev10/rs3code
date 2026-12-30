import { T, useGT } from "gt-react";
import { CheckIcon, ChevronDownIcon, CircleIcon } from "lucide-react";
import { useState } from "react";

import { cn } from "../../lib/utils";
import { type TaskListPlan } from "../../session-logic";

/** The agent's latest task list, pinned above the composer; collapses to a one-line summary. */
export function PinnedTaskPanel({ plan }: { readonly plan: TaskListPlan }) {
  const gt = useGT();
  const [expanded, setExpanded] = useState(true);
  const done = plan.steps.filter((step) => step.status === "completed").length;
  const total = plan.steps.length;
  const current =
    plan.steps.find((step) => step.status === "running") ??
    plan.steps.find((step) => step.status === "pending");
  const percent = total === 0 ? 0 : Math.round((done / total) * 100);

  return (
    <div
      data-pinned-task-panel
      className="mx-2 mb-2 overflow-hidden rounded-2xl border border-border bg-card shadow-md"
    >
      <button
        type="button"
        aria-expanded={expanded}
        aria-label={expanded ? gt`Collapse tasks` : gt`Expand tasks`}
        onClick={() => setExpanded((value) => !value)}
        className="flex w-full items-center gap-2 px-3.5 pt-3 pb-2 text-left"
      >
        <ChevronDownIcon
          aria-hidden
          className={cn(
            "size-3.5 shrink-0 text-muted-foreground transition-transform",
            !expanded && "-rotate-90",
          )}
        />
        <span className="text-sm font-medium text-foreground">
          <T>Tasks</T>
        </span>
        <span
          className={cn(
            "text-xs tabular-nums",
            done === total ? "text-success-foreground" : "text-primary",
          )}
        >
          {done}/{total}
        </span>
        <span className="min-w-0 flex-1 truncate text-right text-xs text-muted-foreground">
          {current?.text ?? <T>All done</T>}
        </span>
      </button>
      <div className="mx-3.5 mb-1.5 h-0.5 overflow-hidden rounded-full bg-muted">
        <div
          className="h-full rounded-full bg-linear-to-r from-primary to-primary/60"
          style={{ width: `${percent}%` }}
        />
      </div>
      {expanded ? (
        <ul className="flex max-h-56 flex-col gap-px overflow-y-auto px-2 pb-2.5">
          {plan.steps.map((step) => (
            <li
              key={step.id}
              className={cn(
                "flex items-start gap-2.5 rounded-lg px-2.5 py-1.5 text-sm leading-snug",
                step.status === "completed" && "text-muted-foreground/60",
                step.status === "running" && "bg-primary/10 text-foreground",
                step.status === "pending" && "text-muted-foreground",
              )}
            >
              <span className="sr-only">
                {step.status === "completed" ? (
                  <T>Completed</T>
                ) : step.status === "running" ? (
                  <T>Running</T>
                ) : (
                  <T>Pending</T>
                )}
              </span>
              <span
                className="mt-0.5 flex size-3.5 shrink-0 items-center justify-center"
                aria-hidden
              >
                {step.status === "completed" ? (
                  <CheckIcon aria-hidden className="size-3.5 text-success" strokeWidth={2.6} />
                ) : step.status === "running" ? (
                  <span className="size-3 animate-spin rounded-full border-2 border-primary/25 border-t-primary" />
                ) : (
                  <CircleIcon aria-hidden className="size-3.5 text-muted-foreground/40" />
                )}
              </span>
              <span className="min-w-0 flex-1 wrap-anywhere">{step.text}</span>
            </li>
          ))}
        </ul>
      ) : null}
    </div>
  );
}
