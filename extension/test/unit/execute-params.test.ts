import { describe, expect, it } from "vitest";
import { buildExecuteParams, statementPreview } from "../../src/query/execute-params";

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
