// Tests for the pure Linux title bar choice.
import { describe, it, expect } from "vitest";
import { titlebarMode } from "./titlebar.js";

const mode = (cfg, platform = "linux") => titlebarMode(platform, JSON.stringify(cfg));

describe("titlebarMode", () => {
  it("keeps the native title bar unless merging is turned on", () => {
    expect(mode({})).toBe("native");
    expect(mode({ trafficLightButtons: true })).toBe("native");
  });
  it("uses the system-placed buttons when merged", () => {
    expect(mode({ mergeTitlebar: true })).toBe("system");
  });
  it("draws traffic lights only when both are on", () => {
    expect(mode({ mergeTitlebar: true, trafficLightButtons: true })).toBe("lights");
  });
  it("is Linux-only", () => {
    expect(mode({ mergeTitlebar: true }, "darwin")).toBe("native");
  });
  it("falls back to native on a missing or corrupt config", () => {
    expect(titlebarMode("linux", "")).toBe("native");
    expect(titlebarMode("linux", "null")).toBe("native");
  });
});
