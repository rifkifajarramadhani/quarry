import { describe, expect, it } from "vitest";
import { MAX_PAGE_LIMIT, Methods, PROTOCOL_VERSION } from "../../src/protocol/generated";

describe("generated protocol constants", () => {
  it("match the Phase 0 contract", () => {
    expect(PROTOCOL_VERSION).toBe(1);
    expect(MAX_PAGE_LIMIT).toBe(2000);
    expect(Methods.fetchRows).toBe("db/fetchRows");
  });
});
