import { describe, expect, it } from "vitest";
import { isRecoveredMount } from "./recovery";

describe("isRecoveredMount", () => {
  it("recognizes the shell's recovery fragment", () => {
    expect(isRecoveredMount("#recovered")).toBe(true);
    expect(isRecoveredMount("recovered")).toBe(true);
  });
  it("treats a first launch and anything else as a normal mount", () => {
    expect(isRecoveredMount("")).toBe(false);
    expect(isRecoveredMount("#")).toBe(false);
    expect(isRecoveredMount("#/")).toBe(false);
    expect(isRecoveredMount("#recovered2")).toBe(false);
  });
});
