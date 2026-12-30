import { describe, expect, it } from "vite-plus/test";
import {
  createLargeFileAttachmentRef,
  formatLargeFilePromptReference,
  LARGE_FILE_REFERENCE_THRESHOLD_BYTES,
  shouldAttachByPath,
} from "./largeFileAttachments";

describe("largeFileAttachments", () => {
  it("switches to path-reference above the 256 KB threshold", () => {
    expect(shouldAttachByPath(1024)).toBe(false);
    expect(shouldAttachByPath(LARGE_FILE_REFERENCE_THRESHOLD_BYTES)).toBe(true);
  });

  it("formats a concise prompt reference without embedding file contents", () => {
    const ref = createLargeFileAttachmentRef({
      path: "C:\\repo\\data\\dump.sql",
      sizeBytes: 512 * 1024,
      mimeType: "application/sql",
    });
    expect(ref.name).toBe("dump.sql");
    expect(formatLargeFilePromptReference(ref)).toBe(
      "[Attached file by path: dump.sql (512 KB): C:\\repo\\data\\dump.sql]",
    );
  });
});
