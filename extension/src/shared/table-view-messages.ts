// Typed messages between the extension host and the Table Data View webview.
// Keep free of `vscode` and DOM imports.

import type {
  Cell,
  Column,
  DriverName,
  ErrorCode,
  FilterOperator,
  FullCell,
  TableFilter,
  TableSort,
} from "../protocol/generated";
import type { ConnectionEnvironment } from "./connection-messages";

export interface TableViewInit {
  title: string;
  path: string[];
  driver: DriverName;
  profileLabel: string;
  environment: ConnectionEnvironment;
  readOnly: boolean;
  isView: boolean;
  pageSize: number;
}

export interface TableQueryState {
  queryId: string;
  status: "running" | "finished" | "failed" | "lost";
  sql: string;
  resultId: string | null;
  columns: Column[];
  rowCount: number;
  elapsedMs: number;
  truncated: boolean;
  error: {
    code: ErrorCode | "CORE_UNAVAILABLE";
    message: string;
    sqlstate?: string | null;
  } | null;
}

export interface CellDetailPayload {
  resultId: string;
  row: number;
  column: number;
  columnName: string;
  typeName: string | null;
  cell: FullCell;
}

export type TableViewHostToWebview =
  | { type: "init"; payload: TableViewInit }
  | { type: "query"; state: TableQueryState }
  | {
      type: "rows";
      requestId: number;
      resultId: string;
      offset: number;
      rows: Cell[][];
      totalKnown: number;
      complete: boolean;
    }
  | { type: "rowsError"; requestId: number; message: string }
  | { type: "cellDetail"; detail: CellDetailPayload }
  | { type: "cellError"; message: string };

export type TableViewWebviewToHost =
  | { type: "ready" }
  | {
      type: "browse";
      filters: TableFilter[];
      rawWhere: string;
      sort: TableSort[];
      limit: number;
      offset: number;
    }
  | { type: "fetchRows"; requestId: number; resultId: string; offset: number; limit: number }
  | { type: "fetchCell"; resultId: string; row: number; column: number }
  | { type: "cancel"; queryId: string }
  | { type: "openSqlInEditor"; sql: string }
  | { type: "exportResult"; resultId: string };

export interface PersistedTableViewState {
  filters: TableFilter[];
  rawWhere: string;
  sort: TableSort[];
  limit: number;
  offset: number;
  widths: Record<number, number>;
  inspectorOpen: boolean;
}

const VALID_OPS = new Set<string>([
  "eq",
  "neq",
  "lt",
  "lte",
  "gt",
  "gte",
  "like",
  "ilike",
  "isNull",
  "isNotNull",
  "in",
]);
const MAX_U32 = 0xffff_ffff;

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function isNonNegInt(value: unknown): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 0;
}

function isPosInt(value: unknown): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 1;
}

function isId(value: unknown): value is string {
  return typeof value === "string" && value.length > 0 && value.length <= 128;
}

function parseFilters(raw: unknown): TableFilter[] | undefined {
  if (!Array.isArray(raw)) {
    return undefined;
  }
  const out: TableFilter[] = [];
  for (const item of raw) {
    if (!isRecord(item)) {
      return undefined;
    }
    const column = item["column"];
    const operator = item["operator"];
    const value = item["value"];
    if (
      typeof column !== "string" ||
      !column ||
      typeof operator !== "string" ||
      !VALID_OPS.has(operator) ||
      (value !== undefined && typeof value !== "string")
    ) {
      return undefined;
    }
    out.push({
      column,
      operator: operator as FilterOperator,
      ...(value !== undefined ? { value } : {}),
    });
  }
  return out;
}

function parseSorts(raw: unknown): TableSort[] | undefined {
  if (!Array.isArray(raw)) {
    return undefined;
  }
  const out: TableSort[] = [];
  for (const item of raw) {
    if (!isRecord(item)) {
      return undefined;
    }
    const column = item["column"];
    const descending = item["descending"];
    if (typeof column !== "string" || !column || typeof descending !== "boolean") {
      return undefined;
    }
    out.push({ column, descending });
  }
  return out;
}

export function parseTableViewWebviewToHost(raw: unknown): TableViewWebviewToHost | undefined {
  if (!isRecord(raw) || typeof raw["type"] !== "string") {
    return undefined;
  }
  switch (raw["type"]) {
    case "ready":
      return { type: "ready" };
    case "browse": {
      const filters = parseFilters(raw["filters"]);
      const sort = parseSorts(raw["sort"]);
      if (
        !filters ||
        !sort ||
        typeof raw["rawWhere"] !== "string" ||
        !isPosInt(raw["limit"]) ||
        !isNonNegInt(raw["offset"])
      ) {
        return undefined;
      }
      return {
        type: "browse",
        filters,
        rawWhere: raw["rawWhere"],
        sort,
        limit: raw["limit"],
        offset: raw["offset"],
      };
    }
    case "fetchRows":
      return isNonNegInt(raw["requestId"]) &&
        isId(raw["resultId"]) &&
        isNonNegInt(raw["offset"]) &&
        isPosInt(raw["limit"])
        ? {
            type: "fetchRows",
            requestId: raw["requestId"],
            resultId: raw["resultId"],
            offset: raw["offset"],
            limit: raw["limit"],
          }
        : undefined;
    case "fetchCell":
      return isId(raw["resultId"]) &&
        isNonNegInt(raw["row"]) &&
        isNonNegInt(raw["column"]) &&
        raw["column"] <= MAX_U32
        ? {
            type: "fetchCell",
            resultId: raw["resultId"],
            row: raw["row"],
            column: raw["column"],
          }
        : undefined;
    case "cancel":
      return isId(raw["queryId"]) ? { type: "cancel", queryId: raw["queryId"] } : undefined;
    case "openSqlInEditor":
      return typeof raw["sql"] === "string"
        ? { type: "openSqlInEditor", sql: raw["sql"] }
        : undefined;
    case "exportResult":
      return isId(raw["resultId"])
        ? { type: "exportResult", resultId: raw["resultId"] }
        : undefined;
    default:
      return undefined;
  }
}

export function parseTableViewHostToWebview(raw: unknown): TableViewHostToWebview | undefined {
  if (!isRecord(raw) || typeof raw["type"] !== "string") {
    return undefined;
  }
  switch (raw["type"]) {
    case "init":
      return isRecord(raw["payload"]) ? (raw as unknown as TableViewHostToWebview) : undefined;
    case "query":
      return isRecord(raw["state"]) ? (raw as unknown as TableViewHostToWebview) : undefined;
    case "rows":
      return isNonNegInt(raw["requestId"]) &&
        isId(raw["resultId"]) &&
        isNonNegInt(raw["offset"]) &&
        Array.isArray(raw["rows"]) &&
        isNonNegInt(raw["totalKnown"]) &&
        typeof raw["complete"] === "boolean"
        ? (raw as unknown as TableViewHostToWebview)
        : undefined;
    case "rowsError":
      return isNonNegInt(raw["requestId"]) && typeof raw["message"] === "string"
        ? (raw as unknown as TableViewHostToWebview)
        : undefined;
    case "cellDetail":
      return isRecord(raw["detail"]) ? (raw as unknown as TableViewHostToWebview) : undefined;
    case "cellError":
      return typeof raw["message"] === "string"
        ? { type: "cellError", message: raw["message"] }
        : undefined;
    default:
      return undefined;
  }
}
