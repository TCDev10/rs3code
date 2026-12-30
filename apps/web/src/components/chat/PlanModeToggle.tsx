import { T, useGT } from "gt-react";

import { cn } from "~/lib/utils";

export type InteractionModeValue = "default" | "plan";

export interface PlanModeToggleProps {
  readonly value: InteractionModeValue;
  readonly onChange: (mode: InteractionModeValue) => void;
  readonly disabled?: boolean;
  readonly className?: string;
}

/**
 * Quick `Build | Plan` composer toggle shown in Code mode.
 */
export function PlanModeToggle({ value, onChange, disabled, className }: PlanModeToggleProps) {
  const gt = useGT();
  return (
    <div
      role="tablist"
      aria-label={gt`Interaction mode`}
      className={cn(
        "inline-flex items-center rounded-md border border-border bg-muted/40 p-0.5 text-2xs",
        disabled && "opacity-60",
        className,
      )}
    >
      {(["default", "plan"] as const).map((option) => {
        const active = value === option;
        return (
          <button
            key={option}
            type="button"
            role="tab"
            aria-selected={active}
            disabled={disabled}
            onClick={() => {
              if (!disabled && option !== value) {
                onChange(option);
              }
            }}
            className={cn(
              "rounded px-2 py-0.5 font-medium transition-colors",
              active
                ? "bg-background text-foreground shadow-xs"
                : "text-muted-foreground hover:text-foreground",
            )}
          >
            {option === "plan" ? <T>Plan</T> : <T>Build</T>}
          </button>
        );
      })}
    </div>
  );
}
