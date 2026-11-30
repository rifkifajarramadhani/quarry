import { describe, expect, it } from "vitest";
import { parseHostToWebview, parseWebviewToHost } from "../../src/shared/webview-messages";

describe("parseWebviewToHost", () => {
  it("accepts well-formed messages", () => {
    expect(parseWebviewToHost({ type: "ready" })).toEqual({ type: "ready" });
    expect(
      parseWebviewToHost({
        type: "fetchRows",
        requestId: 3,
        resultId: "r-1",
        offset: 200,
        limit: 200,
      }),
    ).toEqual({ type: "fetchRows", requestId: 3, resultId: "r-1", offset: 200, limit: 200 });
    expect(parseWebviewToHost({ type: "cancel", queryId: "q-1" })).toEqual({
      type: "cancel",
      queryId: "q-1",
    });
    expect(
      parseWebviewToHost({ type: "rendered", resultId: "r-1", offset: 0, rowCount: 5 }),
    ).toEqual({ type: "rendered", resultId: "r-1", offset: 0, rowCount: 5 });
  });

  it("drops unknown or malformed messages", () => {
    for (const raw of [
      null,
      "ready",
      [],
      { type: "exec", sql: "DROP TABLE t" },
      { type: "fetchRows", requestId: 1, resultId: "r", offset: -1, limit: 10 },
      { type: "fetchRows", requestId: 1, resultId: "r", offset: 0, limit: 1.5 },
      { type: "fetchRows", requestId: 1, resultId: "", offset: 0, limit: 10 },
      { type: "fetchRows", requestId: "1", resultId: "r", offset: 0, limit: 10 },
      { type: "cancel", queryId: 7 },
      { type: "cancel", queryId: "q".repeat(500) },
      { type: "rendered", resultId: "r", offset: 0 },
    ]) {
      expect(parseWebviewToHost(raw)).toBeUndefined();
    }
  });

  it("copies only known fields", () => {
    const parsed = parseWebviewToHost({ type: "cancel", queryId: "q-1", extra: "<script>" });
    expect(parsed).toEqual({ type: "cancel", queryId: "q-1" });
  });
});

describe("parseHostToWebview", () => {
  it("checks the message shape", () => {
    expect(parseHostToWebview({ type: "query", state: null })).toEqual({
      type: "query",
      state: null,
    });
    expect(parseHostToWebview({ type: "rows", requestId: 1, rows: [] })).toBeDefined();
    expect(parseHostToWebview({ type: "rows", requestId: 1 })).toBeUndefined();
    expect(parseHostToWebview({ type: "nope" })).toBeUndefined();
  });
});
