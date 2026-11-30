import { describe, expect, it } from "vitest";
import type { QueryViewState } from "../../src/shared/webview-messages";
import { initialViewState, isCurrentPage, reduceView } from "./results-state";

function query(resultId: string, rowCount: number): QueryViewState {
  return {
    queryId: `query-${resultId}`,
    status: "running",
    statement: "SELECT * FROM t",
    resultId,
    columns: [],
    rowCount,
    rowsAffected: null,
    elapsedMs: 0,
    truncated: false,
    error: null,
    pageSize: 200,
  };
}

describe("results paging", () => {
  it("keeps the requested page across progress updates and ignores late replies", () => {
    const first = reduceView(initialViewState, { type: "query", query: query("a", 300) });
    const page = { resultId: "a", offset: 0, rows: [[1]], totalKnown: 300, complete: false };
    const loaded = reduceView(first, { type: "page", page });
    const next = reduceView(loaded, { type: "goto", offset: 200 });
    const progressed = reduceView(next, { type: "query", query: query("a", 400) });

    expect(progressed.offset).toBe(200);
    expect(isCurrentPage(page, progressed.query?.resultId, progressed.offset)).toBe(false);
    expect(reduceView(progressed, { type: "page", page })).toBe(progressed);
    expect(reduceView(progressed, { type: "pageError", target: page, message: "stale" })).toBe(
      progressed,
    );

    const replacement = reduceView(progressed, { type: "query", query: query("b", 1) });
    expect(replacement.offset).toBe(0);
    expect(replacement.page).toBeNull();
    expect(reduceView(replacement, { type: "page", page })).toBe(replacement);
  });
});
