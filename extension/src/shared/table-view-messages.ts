// Typed messages between the extension host and the Table Data View webview.
// Keep free of `vscode` and DOM imports.

import type {
  ApplyTableEditsResult,
  Cell,
  Column,
  ColumnValuePair,
  DriverName,
  EditValue,
  ErrorCode,
  FilterOperator,
  FullCell,
  PlanTableEditsResult,
  TableEdit,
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
  | { type: "cellError"; message: string }
  | { type: "editPlan"; plan: PlanTableEditsResult }
  | { type: "editApplied"; result: ApplyTableEditsResult }
  | { type: "editError"; code: string; message: string };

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
  | { type: "exportResult"; resultId: string }
  | { type: "planEdits"; edits: TableEdit[] }
  | { type: "applyEdits"; edits: TableEdit[] };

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

function parseEditValue(raw: unknown): EditValue | undefined {
  if (!isRecord(raw) || typeof raw["kind"] !== "string") {
    return undefined;
  }
  switch (raw["kind"]) {
    case "null":
      return { kind: "null" };
    case "bool":
      return typeof raw["value"] === "boolean" ? { kind: "bool", value: raw["value"] } : undefined;
    case "int":
      return typeof raw["value"] === "string" ? { kind: "int", value: raw["value"] } : undefined;
    case "float":
      return typeof raw["value"] === "number" && Number.isFinite(raw["value"])
        ? { kind: "float", value: raw["value"] }
        : undefined;
    case "decimal":
      return typeof raw["value"] === "string"
        ? { kind: "decimal", value: raw["value"] }
        : undefined;
    case "text":
      return typeof raw["value"] === "string" ? { kind: "text", value: raw["value"] } : undefined;
    case "json":
      return typeof raw["value"] === "string" ? { kind: "json", value: raw["value"] } : undefined;
    case "bytesHex":
      return typeof raw["value"] === "string"
        ? { kind: "bytesHex", value: raw["value"] }
        : undefined;
    default:
      return undefined;
  }
}

function parsePairs(raw: unknown): ColumnValuePair[] | undefined {
  if (!Array.isArray(raw)) return undefined;
  const out: ColumnValuePair[] = [];
  for (const item of raw) {
    if (!isRecord(item) || typeof item["column"] !== "string" || !item["column"]) {
      return undefined;
    }
    const value = parseEditValue(item["value"]);
    if (!value) return undefined;
    out.push({ column: item["column"], value });
  }
  return out;
}

function parseEdits(raw: unknown): TableEdit[] | undefined {
  if (!Array.isArray(raw)) return undefined;
  const out: TableEdit[] = [];
  for (const item of raw) {
    if (!isRecord(item) || typeof item["kind"] !== "string") return undefined;
    switch (item["kind"]) {
      case "insert": {
        const values = parsePairs(item["values"]);
        if (!values) return undefined;
        out.push({ kind: "insert", values });
        break;
      }
      case "update": {
        const primaryKey = parsePairs(item["primaryKey"]);
        const changes = parsePairs(item["changes"]);
        if (!primaryKey || !changes) return undefined;
        out.push({ kind: "update", primaryKey, changes });
        break;
      }
      case "delete": {
        const primaryKey = parsePairs(item["primaryKey"]);
        if (!primaryKey) return undefined;
        out.push({ kind: "delete", primaryKey });
        break;
      }
      default:
        return undefined;
    }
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
    case "planEdits": {
      const edits = parseEdits(raw["edits"]);
      return edits ? { type: "planEdits", edits } : undefined;
    }
    case "applyEdits": {
      const edits = parseEdits(raw["edits"]);
      return edits ? { type: "applyEdits", edits } : undefined;
    }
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
    case "editPlan":
      return isRecord(raw["plan"]) ? (raw as unknown as TableViewHostToWebview) : undefined;
    case "editApplied":
      return isRecord(raw["result"]) ? (raw as unknown as TableViewHostToWebview) : undefined;
    case "editError":
      return typeof raw["code"] === "string" && typeof raw["message"] === "string"
        ? { type: "editError", code: raw["code"], message: raw["message"] }
        : undefined;
    default:
      return undefined;
  }
}
