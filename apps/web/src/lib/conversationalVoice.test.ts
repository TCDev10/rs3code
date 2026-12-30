import { describe, expect, it } from "vite-plus/test";
import { nextConversationalVoicePhase } from "./conversationalVoice";

describe("conversationalVoice", () => {
  it("walks the full continuous voice turn cycle and supports barge-in", () => {
    let phase = nextConversationalVoicePhase("idle", { type: "start" });
    expect(phase).toBe("listening");
    phase = nextConversationalVoicePhase(phase, { type: "transcript-final" });
    expect(phase).toBe("thinking");
    phase = nextConversationalVoicePhase(phase, { type: "response-ready" });
    expect(phase).toBe("speaking");
    phase = nextConversationalVoicePhase(phase, { type: "barge-in" });
    expect(phase).toBe("listening");
    phase = nextConversationalVoicePhase(phase, { type: "stop" });
    expect(phase).toBe("idle");
  });

  it("resets to idle on error from any phase", () => {
    expect(nextConversationalVoicePhase("speaking", { type: "error" })).toBe("idle");
    expect(nextConversationalVoicePhase("thinking", { type: "error" })).toBe("idle");
  });
});
