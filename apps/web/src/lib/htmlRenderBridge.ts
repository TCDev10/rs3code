/**
 * Structured `t3.submit` response bridge for interactive `html_render` cards (Fase 3 / PR #49492).
 *
 * Sandboxed `html_render` iframes post messages of shape:
 * `{ type: "t3.submit", label?: string, value: unknown }`
 */

export const HTML_RENDER_SUBMIT_TYPE = "t3.submit" as const;
const MAX_LABEL_LENGTH = 200;
const MAX_VALUE_JSON_BYTES = 16_384;

export interface HtmlRenderSubmission {
  readonly label?: string;
  readonly value: unknown;
}

export function parseHtmlRenderSubmission(data: unknown): HtmlRenderSubmission | null {
  if (typeof data !== "object" || data === null) {
    return null;
  }
  const record = data as Record<string, unknown>;
  if (record.type !== HTML_RENDER_SUBMIT_TYPE) {
    return null;
  }
  if (!("value" in record)) {
    return null;
  }
  let serialized: string;
  try {
    serialized = JSON.stringify(record.value);
  } catch {
    return null;
  }
  if (serialized === undefined || serialized.length > MAX_VALUE_JSON_BYTES) {
    return null;
  }
  const rawLabel = typeof record.label === "string" ? record.label.trim() : "";
  if (rawLabel.length > MAX_LABEL_LENGTH) {
    return null;
  }
  return rawLabel.length > 0
    ? { label: rawLabel, value: record.value }
    : { value: record.value };
}

export function formatHtmlRenderSubmissionMessage(submission: HtmlRenderSubmission): string {
  const header = submission.label ? `**${submission.label}**` : "Interactive card response";
  if (typeof submission.value === "string") {
    return `${header}\n\n${submission.value}`;
  }
  return `${header}\n\n\`\`\`json\n${JSON.stringify(submission.value, null, 2)}\n\`\`\``;
}
