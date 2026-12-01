// Typed messages between the extension host and the results webview.
// Shared by both packages; keep it free of `vscode` and DOM imports.
//
// Anything arriving through postMessage is untrusted until parsed here.

import type { Cell, Column, ErrorCode } from "../protocol/generated";

export interface ResultTab {
  resultId: string;
  statementIndex: number;
  columns: Column[];
  rowCount: number;
  complete: boolean;
  truncated: boolean;
}

export type QueryStatus = "running" | "finished" | "failed" | "lost";

/** Everything the webview needs to render the current query. */
export interface QueryViewState {
  queryId: string;
  status: QueryStatus;
  /** One-line preview of the statement that ran. */
  statement: string;
  resultId: string | null;
  columns: Column[];
  rowCount: number;
  rowsAffected: number | null;
  elapsedMs: number;
  truncated: boolean;
  error: {
    code: ErrorCode | "CORE_UNAVAILABLE";
    message: string;
    position: number | null;
    sqlstate?: string | null;
  } | null;
  pageSize: number;
  results?: ResultTab[];
  messages?: string[];
}

export type HostToWebview =
  | { type: "query"; state: QueryViewState | null }
  | {
      type: "rows";
      requestId: number;
      resultId: string;
      offset: number;
      rows: Cell[][];
      totalKnown: number;
      complete: boolean;
    }
  | { type: "rowsError"; requestId: number; message: string };

export type WebviewToHost =
  | { type: "ready" }
  | { type: "fetchRows"; requestId: number; resultId: string; offset: number; limit: number }
  | { type: "cancel"; queryId: string }
  | { type: "selectResult"; resultId: string | null }
  | { type: "inspect"; resultId: string; row: number; column: number };

const MAX_U32 = 0xffff_ffff;

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function isNonNegativeInteger(value: unknown): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 0;
}

function isPositiveInteger(value: unknown): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 1;
}

function isId(value: unknown): value is string {
  return typeof value === "string" && value.length > 0 && value.length <= 128;
}

/**
 * Validates a message from the webview. Returns `undefined` for anything
 * malformed; the caller drops it.
 */
export function parseWebviewToHost(raw: unknown): WebviewToHost | undefined {
  if (!isRecord(raw)) {
    return undefined;
  }
  switch (raw["type"]) {
    case "ready":
      return { type: "ready" };
    case "fetchRows": {
      const { requestId, resultId, offset, limit } = raw;
      if (
        isNonNegativeInteger(requestId) &&
        isId(resultId) &&
        isNonNegativeInteger(offset) &&
        isPositiveInteger(limit)
      ) {
        return { type: "fetchRows", requestId, resultId, offset, limit };
      }
      return undefined;
    }
    case "selectResult": {
      const resultId = raw["resultId"];
      if (resultId === null || isId(resultId)) {
        return { type: "selectResult", resultId };
      }
      return undefined;
    }
    case "inspect": {
      const { resultId, row, column } = raw;
      return isId(resultId) &&
        isNonNegativeInteger(row) &&
        isNonNegativeInteger(column) &&
        column <= MAX_U32
        ? { type: "inspect", resultId, row, column }
        : undefined;
    }
    case "cancel": {
      const { queryId } = raw;
      return isId(queryId) ? { type: "cancel", queryId } : undefined;
    }
    default:
      return undefined;
  }
}

/**
 * Structural check for host messages inside the webview. The host is trusted,
 * but validating fields keeps a protocol mismatch from crashing the UI.
 */
export function parseHostToWebview(raw: unknown): HostToWebview | undefined {
  if (!isRecord(raw)) {
    return undefined;
  }
  switch (raw["type"]) {
    case "query": {
      const state = raw["state"];
      if (state === null) {
        return { type: "query", state: null };
      }
      if (
        isRecord(state) &&
        typeof state["queryId"] === "string" &&
        typeof state["status"] === "string" &&
        typeof state["statement"] === "string" &&
        Array.isArray(state["columns"]) &&
        isPositiveInteger(state["pageSize"])
      ) {
        return raw as unknown as HostToWebview;
      }
      return undefined;
    }
    case "rows":
      return isNonNegativeInteger(raw["requestId"]) &&
        isId(raw["resultId"]) &&
        isNonNegativeInteger(raw["offset"]) &&
        Array.isArray(raw["rows"]) &&
        isNonNegativeInteger(raw["totalKnown"]) &&
        typeof raw["complete"] === "boolean"
        ? (raw as unknown as HostToWebview)
        : undefined;
    case "rowsError":
      return isNonNegativeInteger(raw["requestId"]) && typeof raw["message"] === "string"
        ? (raw as unknown as HostToWebview)
        : undefined;
    default:
      return undefined;
  }
}
