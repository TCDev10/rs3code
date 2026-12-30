import { describe, expect, it } from "vite-plus/test";
import { formatThreadAsMarkdown } from "./exportThreadMarkdown";

describe("exportThreadMarkdown", () => {
  it("formats title, roles, and timestamps while skipping blank messages", () => {
    const md = formatThreadAsMarkdown({
      title: "Fix build",
      messages: [
        { role: "user", text: "Why did it fail?", createdAt: "2026-12-30T01:00:00Z" },
        { role: "assistant", text: "   " },
        { role: "assistant", text: "Missing import." },
      ],
    });
    expect(md).toContain("# Fix build");
    expect(md).toContain("## User (2026-12-30T01:00:00Z)");
    expect(md).toContain("## Assistant\n\nMissing import.");
    expect(md).not.toContain("   ");
  });
});
