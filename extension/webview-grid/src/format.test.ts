import { describe, expect, it } from "vitest";
import {
  formatCell,
  formatCount,
  formatDuration,
  isNumericTypeName,
  MAX_CELL_CHARS,
} from "./format";

describe("formatCell", () => {
  it("keeps NULL distinct from an empty string", () => {
    expect(formatCell(null)).toEqual({ text: "NULL", kind: "null" });
    expect(formatCell("")).toEqual({ text: "", kind: "text" });
    expect(formatCell("NULL")).toEqual({ text: "NULL", kind: "text" });
  });

  it("keeps large integers and decimals exact and numeric", () => {
    expect(formatCell("9007199254740993")).toEqual({ text: "9007199254740993", kind: "number" });
    expect(formatCell("-12.3400")).toEqual({ text: "-12.3400", kind: "number" });
    expect(formatCell("1.23e+10")).toEqual({ text: "1.23e+10", kind: "number" });
    expect(formatCell("NaN")).toEqual({ text: "NaN", kind: "number" });
    expect(formatCell(42)).toEqual({ text: "42", kind: "number" });
    expect(formatCell(2.5)).toEqual({ text: "2.5", kind: "number" });
  });

  it("uses declared column types to avoid right-aligning numeric-looking text", () => {
    expect(isNumericTypeName("varchar")).toBe(false);
    expect(isNumericTypeName("numeric")).toBe(true);
    expect(isNumericTypeName("LONGLONG")).toBe(true);
    expect(isNumericTypeName(null)).toBeUndefined();
    expect(formatCell("02138", isNumericTypeName("varchar"))).toEqual({
      text: "02138",
      kind: "text",
    });
    expect(formatCell("9007199254740993", isNumericTypeName("bigint"))).toEqual({
      text: "9007199254740993",
      kind: "number",
    });
  });

  it("renders markup as plain text", () => {
    expect(formatCell("<script>alert(1)</script>")).toEqual({
      text: "<script>alert(1)</script>",
      kind: "text",
    });
  });

  it("summarizes binary values and booleans", () => {
    expect(formatCell({ len: 12_700, previewHex: "00ff" })).toEqual({
      text: "<binary 12.4 KB>",
      kind: "binary",
      partial: true,
    });
    expect(formatCell({ len: 3, previewHex: "000102" }).text).toBe("<binary 3 B>");
    expect(formatCell(true)).toEqual({ text: "true", kind: "bool" });
  });

  it("marks text the core cut as partial", () => {
    expect(formatCell({ len: 70_000, preview: "abc", truncated: true })).toEqual({
      text: "abc… <68.4 KB>",
      kind: "text",
      partial: true,
    });
  });

  it("cuts very long text", () => {
    const long = "x".repeat(MAX_CELL_CHARS + 50);
    expect(formatCell(long).text).toHaveLength(MAX_CELL_CHARS + 1);
  });
});

describe("summaries", () => {
  it("formats durations and counts", () => {
    expect(formatDuration(12)).toBe("12 ms");
    expect(formatDuration(1234)).toBe("1.23 s");
    expect(formatDuration(65_000)).toBe("65.0 s");
    expect(formatCount(1_000_000)).toBe("1,000,000");
  });
});
