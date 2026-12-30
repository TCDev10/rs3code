import { useEffect, useState } from "react";
import { applyAppMode, readStoredAppMode, type AppMode } from "../lib/appMode";

export interface AppModeToggleProps {
  readonly value?: AppMode;
  readonly onChange?: (mode: AppMode) => void;
  readonly className?: string;
}

/**
 * Accessible P0 `Chat | Code` mode switcher (Fase 4 of rs3code plan).
 */
export function AppModeToggle({ value, onChange, className }: AppModeToggleProps) {
  const [internalMode, setInternalMode] = useState<AppMode>(() => readStoredAppMode());
  const mode = value ?? internalMode;

  useEffect(() => {
    applyAppMode(mode);
  }, [mode]);

  const select = (next: AppMode) => {
    if (value === undefined) {
      setInternalMode(next);
    }
    applyAppMode(next);
    onChange?.(next);
  };

  return (
    <div
      role="tablist"
      aria-label="Workspace mode"
      className={
        className ??
        "inline-flex items-center rounded-md border border-border bg-muted/40 p-0.5 text-xs"
      }
    >
      {(["chat", "code"] as const).map((option) => {
        const active = mode === option;
        return (
          <button
            key={option}
            type="button"
            role="tab"
            aria-selected={active}
            onClick={() => select(option)}
            className={
              active
                ? "rounded px-2.5 py-1 font-medium bg-background text-foreground shadow-xs"
                : "rounded px-2.5 py-1 font-medium text-muted-foreground hover:text-foreground"
            }
          >
            {option === "chat" ? "Chat" : "Code"}
          </button>
        );
      })}
    </div>
  );
}
