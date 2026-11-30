import { describe, expect, it } from "vitest";
import { MAX_PAGE_LIMIT } from "../../src/protocol/generated";

describe("webview build inputs", () => {
  it("can import the shared protocol constants", () => {
    expect(MAX_PAGE_LIMIT).toBeGreaterThan(0);
  });
});
