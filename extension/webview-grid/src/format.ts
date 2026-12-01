import type { Cell } from "../../src/protocol/generated";

export type CellKind = "null" | "number" | "text" | "bool" | "binary";

export interface FormattedCell {
  /** Plain text. Rendered as a text node, never as HTML. */
  text: string;
  kind: CellKind;
  /** The page carries only part of the value; the inspector fetches all. */
  partial?: boolean;
}

/** Characters shown per cell before the text is cut. */
export const MAX_CELL_CHARS = 1000;

const NUMERIC_TEXT = /^[+-]?\d+(\.\d+)?([eE][+-]?\d+)?$/;
const NON_FINITE_TEXT = new Set(["NaN", "Infinity", "-Infinity"]);
const NUMERIC_TYPE =
  /(^|[^a-z])(int|int2|int4|int8|tinyint|smallint|mediumint|bigint|integer|numeric|decimal|real|float|float4|float8|double|money|oid|serial|bigserial|smallserial|longlong|long|short|tiny|int24|year)([^a-z]|$)/i;

/** Whether a database column type represents numeric values (for alignment). */
export function isNumericTypeName(typeName: string | null | undefined): boolean | undefined {
  if (!typeName) {
    return undefined;
  }
  return NUMERIC_TYPE.test(typeName);
}

function formatBytes(len: number): string {
  if (len < 1024) {
    return `${len} B`;
  }
  if (len < 1024 * 1024) {
    return `${(len / 1024).toFixed(1)} KB`;
  }
  if (len < 1024 * 1024 * 1024) {
    return `${(len / (1024 * 1024)).toFixed(1)} MB`;
  }
  return `${(len / (1024 * 1024 * 1024)).toFixed(1)} GB`;
}

/**
 * Turns a wire cell into display text. Large integers and decimals arrive as
 * strings and stay exact; they align as numbers based on the column type when
 * available, or by value shape when the column has no declared type.
 */
export function formatCell(cell: Cell, columnNumeric?: boolean): FormattedCell {
  if (cell === null) {
    return { text: "NULL", kind: "null" };
  }
  switch (typeof cell) {
    case "boolean":
      return { text: cell ? "true" : "false", kind: "bool" };
    case "number":
      return { text: String(cell), kind: "number" };
    case "string": {
      const text = cell.length > MAX_CELL_CHARS ? `${cell.slice(0, MAX_CELL_CHARS)}…` : cell;
      const numeric =
        columnNumeric !== undefined
          ? columnNumeric
          : cell.length <= 64 && (NUMERIC_TEXT.test(cell) || NON_FINITE_TEXT.has(cell));
      return { text, kind: numeric ? "number" : "text" };
    }
    default:
      if ("truncated" in cell) {
        return {
          text: `${cell.preview.slice(0, MAX_CELL_CHARS)}… <${formatBytes(cell.len)}>`,
          kind: "text",
          partial: true,
        };
      }
      return { text: `<binary ${formatBytes(cell.len)}>`, kind: "binary", partial: true };
  }
}

export function formatDuration(ms: number): string {
  if (ms < 1000) {
    return `${ms} ms`;
  }
  return `${(ms / 1000).toFixed(ms < 10_000 ? 2 : 1)} s`;
}

export function formatCount(n: number): string {
  return n.toLocaleString("en-US");
}
