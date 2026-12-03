import { describe, expect, it } from "vitest";
import {
  buildExecuteParams,
  buildPreviewSql,
  statementPreview,
} from "../../src/query/execute-params";

describe("buildExecuteParams", () => {
  const text = "SELECT 1;\nSELECT 'é';\n";

  it("sends a selection verbatim, without a cursor", () => {
    const params = buildExecuteParams("s-1", {
      text,
      selectionStart: 10,
      selectionEnd: 21,
      cursor: 21,
    });
    expect(params).toEqual({ sessionId: "s-1", sql: "SELECT 'é';" });
  });

  it("sends the whole text and the cursor when nothing is selected", () => {
    const params = buildExecuteParams("s-1", {
      text,
      selectionStart: 12,
      selectionEnd: 12,
      cursor: 12,
    });
    expect(params).toEqual({ sessionId: "s-1", sql: text, cursorOffset: 12 });
  });
});

describe("statementPreview", () => {
  it("collapses whitespace and truncates", () => {
    expect(statementPreview("SELECT\n  a,\n  b\nFROM t")).toBe("SELECT a, b FROM t");
    expect(statementPreview("x".repeat(10), 5)).toBe("xxxx…");
  });
});

describe("buildPreviewSql", () => {
  it("qualifies and quotes each identifier for the explorer's driver", () => {
    expect(buildPreviewSql("sqlite", ['sales"2026'])).toBe(
      'SELECT * FROM "main"."sales""2026" LIMIT 200;',
    );
    expect(buildPreviewSql("postgres", ["reports.archive", 'daily"totals'])).toBe(
      'SELECT * FROM "reports.archive"."daily""totals" LIMIT 200;',
    );
    expect(buildPreviewSql("mysql", ["north region", "sales`daily"])).toBe(
      "SELECT * FROM `north region`.`sales``daily` LIMIT 200;",
    );
  });

  it("rejects incomplete or invalid relation paths", () => {
    expect(buildPreviewSql("mysql", ["table"])).toBeUndefined();
    expect(buildPreviewSql("sqlite", ["main", "table"])).toBeUndefined();
    expect(buildPreviewSql("postgres", ["schema", ""])).toBeUndefined();
    expect(buildPreviewSql("sqlite", ["invalid\0name"])).toBeUndefined();
    expect(buildPreviewSql("sqlite", [42])).toBeUndefined();
  });
});
