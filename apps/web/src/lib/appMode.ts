/**
 * Chat / Code mode contract helpers (Fase 4 of rs3code plan).
 *
 * Each thread persists its own `mode: "chat" | "code"`; `localStorage` supplies only the
 * default for new drafts. `Chat` centers scratch ("No project") conversations and chat
 * projects without host shell/git/fs writes; `Code` unlocks repository/worktree tooling.
 */

export type AppMode = "code" | "chat";

export const APP_MODE_STORAGE_KEY = "rs3code.appMode";
export const APP_MODE_CHANGE_EVENT = "rs3code:app-mode-change";
export const PLAN_MODE_STORAGE_KEY = "rs3code.planMode";
export const PLAN_MODE_CHANGE_EVENT = "rs3code:plan-mode-change";
/** Token threshold above which `Chat -> Code` offers an optional context summary. */
export const CHAT_TO_CODE_SUMMARIZE_THRESHOLD_TOKENS = 16_000;

export type PlanModeValue = "default" | "plan";

export function parseAppMode(raw: string | null | undefined): AppMode {
  return raw === "chat" ? "chat" : "code";
}

export function readStoredAppMode(): AppMode {
  if (typeof window === "undefined") {
    return "code";
  }
  try {
    return parseAppMode(window.localStorage.getItem(APP_MODE_STORAGE_KEY));
  } catch {
    return "code";
  }
}

export function applyAppMode(mode: AppMode): void {
  if (typeof document !== "undefined") {
    document.documentElement.dataset.rs3Mode = mode;
  }
  if (typeof window !== "undefined") {
    try {
      window.localStorage.setItem(APP_MODE_STORAGE_KEY, mode);
    } catch {
      // Storage may be unavailable in restricted contexts.
    }
    window.dispatchEvent(new CustomEvent<AppMode>(APP_MODE_CHANGE_EVENT, { detail: mode }));
  }
}

export function subscribeAppMode(listener: (mode: AppMode) => void): () => void {
  if (typeof window === "undefined") return () => {};
  const handler = (event: Event) => {
    const custom = event as CustomEvent<AppMode>;
    listener(parseAppMode(custom.detail));
  };
  window.addEventListener(APP_MODE_CHANGE_EVENT, handler);
  return () => window.removeEventListener(APP_MODE_CHANGE_EVENT, handler);
}

export function readPlanMode(): PlanModeValue {
  if (typeof window === "undefined") return "default";
  try {
    return window.localStorage.getItem(PLAN_MODE_STORAGE_KEY) === "plan" ? "plan" : "default";
  } catch {
    return "default";
  }
}

export function applyPlanMode(mode: PlanModeValue): void {
  if (typeof document !== "undefined") {
    document.documentElement.dataset.rs3PlanMode = mode;
  }
  if (typeof window !== "undefined") {
    try {
      window.localStorage.setItem(PLAN_MODE_STORAGE_KEY, mode);
    } catch {
      // Storage may be unavailable in restricted contexts.
    }
    window.dispatchEvent(new CustomEvent<PlanModeValue>(PLAN_MODE_CHANGE_EVENT, { detail: mode }));
  }
}

/** True when a thread belongs to a scratch ("No project") or chat-only workspace. */
export function isScratchThread(input: {
  readonly isScratchProject?: boolean | null | undefined;
  readonly projectId?: string | null | undefined;
  readonly worktreePath?: string | null | undefined;
}): boolean {
  if (input.isScratchProject === true) return true;
  if (!input.projectId && !input.worktreePath) return true;
  return false;
}

/** Switching Chat <-> Code is blocked while a turn is actively running. */
export function canSwitchAppMode(input: {
  readonly isTurnActive: boolean;
  readonly currentMode: AppMode;
  readonly targetMode: AppMode;
}):
  | { readonly allowed: true }
  | { readonly allowed: false; readonly reason: "turn-active" | "unchanged" } {
  if (input.currentMode === input.targetMode) {
    return { allowed: false, reason: "unchanged" };
  }
  if (input.isTurnActive) {
    return { allowed: false, reason: "turn-active" };
  }
  return { allowed: true };
}

/** Roughly estimates tokens from message text so Chat -> Code can offer optional summarization. */
export function estimateConversationTokens(texts: ReadonlyArray<string>): number {
  let chars = 0;
  for (const text of texts) {
    chars += text.length;
  }
  return Math.ceil(chars / 4);
}

export function shouldOfferContextSummary(estimatedTokens: number): boolean {
  return estimatedTokens >= CHAT_TO_CODE_SUMMARIZE_THRESHOLD_TOKENS;
}

/** Resolves the effective mode for a thread, preferring its persisted mode over global default. */
export function resolveThreadAppMode(input: {
  readonly persistedMode?: string | null | undefined;
  readonly isScratchProject?: boolean | null | undefined;
  readonly fallbackMode?: AppMode;
}): AppMode {
  if (input.persistedMode === "chat" || input.persistedMode === "code") {
    return input.persistedMode;
  }
  if (input.isScratchProject === true) {
    return input.fallbackMode ?? "chat";
  }
  return input.fallbackMode ?? readStoredAppMode();
}
