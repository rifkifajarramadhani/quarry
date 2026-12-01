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
    expect(parseWebviewToHost({ type: "selectResult", resultId: "r-1" })).toEqual({
      type: "selectResult",
      resultId: "r-1",
    });
    expect(parseWebviewToHost({ type: "selectResult", resultId: null })).toEqual({
      type: "selectResult",
      resultId: null,
    });
    expect(parseWebviewToHost({ type: "inspect", resultId: "r-1", row: 4, column: 2 })).toEqual({
      type: "inspect",
      resultId: "r-1",
      row: 4,
      column: 2,
    });
  });

  it("drops unknown or malformed messages", () => {
    for (const raw of [
      null,
      "ready",
      [],
      { type: "exec", sql: "DROP TABLE t" },
      { type: "fetchRows", requestId: 1, resultId: "r", offset: -1, limit: 10 },
      { type: "fetchRows", requestId: 1, resultId: "r", offset: 0, limit: 0 },
      { type: "fetchRows", requestId: 1, resultId: "r", offset: 0, limit: 1.5 },
      { type: "fetchRows", requestId: 1, resultId: "", offset: 0, limit: 10 },
      { type: "fetchRows", requestId: "1", resultId: "r", offset: 0, limit: 10 },
      { type: "selectResult", resultId: "" },
      { type: "inspect", resultId: "r-1", row: -1, column: 0 },
      { type: "inspect", resultId: "r-1", row: 0, column: 0x1_0000_0000 },
      { type: "cancel", queryId: 7 },
      { type: "cancel", queryId: "q".repeat(500) },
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
    expect(
      parseHostToWebview({
        type: "rows",
        requestId: 1,
        resultId: "r-1",
        offset: 0,
        rows: [],
        totalKnown: 0,
        complete: true,
      }),
    ).toBeDefined();
    expect(parseHostToWebview({ type: "rows", requestId: 1, rows: [] })).toBeUndefined();
    expect(parseHostToWebview({ type: "rows", requestId: 1 })).toBeUndefined();
    expect(parseHostToWebview({ type: "query", state: {} })).toBeUndefined();
    expect(parseHostToWebview({ type: "nope" })).toBeUndefined();
  });
});
