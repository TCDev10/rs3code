/**
 * Finite state machine for the desktop continuous conversational voice loop.
 */

export type ConversationalVoicePhase = "idle" | "listening" | "thinking" | "speaking";

export type ConversationalVoiceEvent =
  | { readonly type: "start" }
  | { readonly type: "stop" }
  | { readonly type: "transcript-final" }
  | { readonly type: "response-ready" }
  | { readonly type: "playback-ended" }
  | { readonly type: "barge-in" }
  | { readonly type: "error" };

export function nextConversationalVoicePhase(
  phase: ConversationalVoicePhase,
  event: ConversationalVoiceEvent,
): ConversationalVoicePhase {
  if (event.type === "stop" || event.type === "error") {
    return "idle";
  }
  switch (phase) {
    case "idle":
      return event.type === "start" ? "listening" : "idle";
    case "listening":
      return event.type === "transcript-final" ? "thinking" : "listening";
    case "thinking":
      if (event.type === "response-ready") return "speaking";
      if (event.type === "barge-in") return "listening";
      return "thinking";
    case "speaking":
      if (event.type === "playback-ended" || event.type === "barge-in") return "listening";
      return "speaking";
  }
}
