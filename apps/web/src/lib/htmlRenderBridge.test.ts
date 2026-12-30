import { describe, expect, it } from "vitest";
import {
  formatHtmlRenderSubmissionMessage,
  parseHtmlRenderSubmission,
} from "./htmlRenderBridge";

describe("htmlRenderBridge", () => {
  it("parses valid t3.submit payloads", () => {
    expect(
      parseHtmlRenderSubmission({ type: "t3.submit", label: " Choice ", value: { ok: true } }),
    ).toEqual({ label: "Choice", value: { ok: true } });
    expect(parseHtmlRenderSubmission({ type: "t3.submit", value: "yes" })).toEqual({
      value: "yes",
    });
  });

  it("rejects malformed or oversized payloads", () => {
    expect(parseHtmlRenderSubmission(null)).toBeNull();
    expect(parseHtmlRenderSubmission({ type: "other", value: 1 })).toBeNull();
    expect(parseHtmlRenderSubmission({ type: "t3.submit" })).toBeNull();
    expect(
      parseHtmlRenderSubmission({ type: "t3.submit", value: "x".repeat(20_000) }),
    ).toBeNull();
  });

  it("formats string and structured responses as Markdown", () => {
    expect(formatHtmlRenderSubmissionMessage({ label: "Confirm", value: "Proceed" })).toBe(
      "**Confirm**\n\nProceed",
    );
    expect(formatHtmlRenderSubmissionMessage({ value: { count: 2 } })).toContain('"count": 2');
  });
});
