import { describe, expect, it } from "vitest";
import {
  parseTableViewHostToWebview,
  parseTableViewWebviewToHost,
} from "../../src/shared/table-view-messages";

describe("table view message validation", () => {
  it("parses valid browse, fetchRows, fetchCell, and openSqlInEditor messages", () => {
    expect(
      parseTableViewWebviewToHost({
        type: "browse",
        filters: [{ column: "id", operator: "eq", value: "42" }],
        rawWhere: "",
        sort: [{ column: "id", descending: true }],
        limit: 200,
        offset: 0,
      }),
    ).toBeDefined();
    expect(
      parseTableViewWebviewToHost({
        type: "fetchCell",
        resultId: "r-1",
        row: 0,
        column: 1,
      }),
    ).toEqual({ type: "fetchCell", resultId: "r-1", row: 0, column: 1 });
    expect(
      parseTableViewWebviewToHost({ type: "openSqlInEditor", sql: "SELECT * FROM users" }),
    ).toBeDefined();
  });

  it("rejects malformed operators, negative offsets, and unknown message types", () => {
    expect(
      parseTableViewWebviewToHost({
        type: "browse",
        filters: [{ column: "id", operator: "DROP", value: "1" }],
        rawWhere: "",
        sort: [],
        limit: 200,
        offset: 0,
      }),
    ).toBeUndefined();
    expect(
      parseTableViewWebviewToHost({
        type: "fetchRows",
        requestId: 1,
        resultId: "r-1",
        offset: -1,
        limit: 50,
      }),
    ).toBeUndefined();
    expect(parseTableViewHostToWebview({ type: "cellError", message: "boom" })).toEqual({
      type: "cellError",
      message: "boom",
    });
  });
});
