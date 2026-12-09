import { describe, expect, it } from "vitest";

import { fullRunCalls } from "~/domain/full-run";

describe("fullRunCalls", () => {
  it("is the fewest calls: one per lecture plus a synthesis call when there are lectures to link", () => {
    expect(fullRunCalls(12)).toBe(13);
    expect(fullRunCalls(1)).toBe(1);
    expect(fullRunCalls(0)).toBe(0);
  });
});
