import { describe, expect, it } from "vitest";
import { parseAppMode } from "./appMode";

describe("appMode", () => {
  it("defaults unknown values to code mode", () => {
    expect(parseAppMode(undefined)).toBe("code");
    expect(parseAppMode(null)).toBe("code");
    expect(parseAppMode("other")).toBe("code");
    expect(parseAppMode("code")).toBe("code");
  });

  it("accepts explicit chat mode", () => {
    expect(parseAppMode("chat")).toBe("chat");
  });
});
