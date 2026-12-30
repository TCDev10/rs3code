/**
 * P0 Chat / Code mode preference (Fase 4 of rs3code plan).
 *
 * Persisted in localStorage and reflected as `data-rs3-mode="chat" | "code"` on the root element.
 * Chat mode centers scratch ("No project") conversations; Code mode shows full workspace UI.
 */

export type AppMode = "code" | "chat";

export const APP_MODE_STORAGE_KEY = "rs3code.appMode";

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
  }
}
