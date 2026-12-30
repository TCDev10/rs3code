import { describe, expect, it } from "vite-plus/test";
import {
  canSwitchAppMode,
  CHAT_TO_CODE_SUMMARIZE_THRESHOLD_TOKENS,
  estimateConversationTokens,
  isScratchThread,
  parseAppMode,
  resolveThreadAppMode,
  shouldOfferContextSummary,
} from "./appMode";

describe("appMode", () => {
  it("parses valid modes and defaults safely to code", () => {
    expect(parseAppMode("chat")).toBe("chat");
    expect(parseAppMode("code")).toBe("code");
    expect(parseAppMode(null)).toBe("code");
    expect(parseAppMode("unknown")).toBe("code");
  });

  it("detects scratch threads accurately", () => {
    expect(isScratchThread({ isScratchProject: true })).toBe(true);
    expect(isScratchThread({ projectId: null, worktreePath: null })).toBe(true);
    expect(isScratchThread({ isScratchProject: false, projectId: "proj-1" })).toBe(false);
    expect(isScratchThread({ worktreePath: "/repo" })).toBe(false);
  });

  it("blocks mode switching while a turn is active", () => {
    expect(
      canSwitchAppMode({ isTurnActive: true, currentMode: "chat", targetMode: "code" }),
    ).toEqual({ allowed: false, reason: "turn-active" });
    expect(
      canSwitchAppMode({ isTurnActive: false, currentMode: "chat", targetMode: "code" }),
    ).toEqual({ allowed: true });
    expect(
      canSwitchAppMode({ isTurnActive: false, currentMode: "chat", targetMode: "chat" }),
    ).toEqual({ allowed: false, reason: "unchanged" });
  });

  it("offers context summary above the 16k token threshold", () => {
    expect(shouldOfferContextSummary(estimateConversationTokens(["hi"]))).toBe(false);
    expect(shouldOfferContextSummary(CHAT_TO_CODE_SUMMARIZE_THRESHOLD_TOKENS)).toBe(true);
  });

  it("prefers persisted thread mode over fallback", () => {
    expect(
      resolveThreadAppMode({
        persistedMode: "chat",
        isScratchProject: false,
        fallbackMode: "code",
      }),
    ).toBe("chat");
    expect(
      resolveThreadAppMode({
        persistedMode: null,
        isScratchProject: true,
        fallbackMode: "code",
      }),
    ).toBe("code");
  });
});
