// Typed messages between the extension host and the Table Designer / Object Ops webview.
// Keep free of `vscode` and DOM imports.

import type {
  DdlOperation,
  DescribeTableResult,
  DriverName,
  PlanTableDdlResult,
} from "../protocol/generated";
import type { ConnectionEnvironment } from "./connection-messages";

export type ObjectOpKind =
  | "createDatabase"
  | "createSchema"
  | "renameTable"
  | "truncateTable"
  | "dropTable"
  | "dropView";

export type DesignerMode =
  | { kind: "createTable"; schema?: string }
  | { kind: "alterTable"; path: string[]; existing: DescribeTableResult }
  | { kind: "objectOp"; opKind: ObjectOpKind; path: string[] };

export interface DesignerInitPayload {
  mode: DesignerMode;
  driver: DriverName;
  profileLabel: string;
  environment: ConnectionEnvironment;
  readOnly: boolean;
}

export type DesignerHostToWebview =
  | { type: "init"; payload: DesignerInitPayload }
  | { type: "ddlPlan"; requestId: number; plan: PlanTableDdlResult }
  | { type: "ddlPlanError"; requestId: number; message: string }
  | { type: "applied"; statementsCount: number }
  | { type: "applyError"; code: string; message: string };

export type DesignerWebviewToHost =
  | { type: "ready" }
  | { type: "planDdl"; requestId: number; operation: DdlOperation }
  | { type: "applyDdl"; operation: DdlOperation }
  | { type: "openSqlInEditor"; sql: string }
  | { type: "close" };

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

const VALID_OP_KINDS = new Set<string>([
  "createTable",
  "alterTable",
  "renameTable",
  "truncateTable",
  "dropTable",
  "dropView",
  "createDatabase",
  "dropDatabase",
  "createSchema",
  "dropSchema",
]);

function isDdlOperation(raw: unknown): raw is DdlOperation {
  return isRecord(raw) && typeof raw["kind"] === "string" && VALID_OP_KINDS.has(raw["kind"]);
}

export function parseDesignerWebviewToHost(raw: unknown): DesignerWebviewToHost | undefined {
  if (!isRecord(raw) || typeof raw["type"] !== "string") {
    return undefined;
  }
  switch (raw["type"]) {
    case "ready":
      return { type: "ready" };
    case "close":
      return { type: "close" };
    case "planDdl":
      return typeof raw["requestId"] === "number" &&
        Number.isSafeInteger(raw["requestId"]) &&
        isDdlOperation(raw["operation"])
        ? { type: "planDdl", requestId: raw["requestId"], operation: raw["operation"] }
        : undefined;
    case "applyDdl":
      return isDdlOperation(raw["operation"])
        ? { type: "applyDdl", operation: raw["operation"] }
        : undefined;
    case "openSqlInEditor":
      return typeof raw["sql"] === "string"
        ? { type: "openSqlInEditor", sql: raw["sql"] }
        : undefined;
    default:
      return undefined;
  }
}

export function parseDesignerHostToWebview(raw: unknown): DesignerHostToWebview | undefined {
  if (!isRecord(raw) || typeof raw["type"] !== "string") {
    return undefined;
  }
  switch (raw["type"]) {
    case "init":
      return isRecord(raw["payload"]) ? (raw as unknown as DesignerHostToWebview) : undefined;
    case "ddlPlan":
      return typeof raw["requestId"] === "number" && isRecord(raw["plan"])
        ? (raw as unknown as DesignerHostToWebview)
        : undefined;
    case "ddlPlanError":
      return typeof raw["requestId"] === "number" && typeof raw["message"] === "string"
        ? { type: "ddlPlanError", requestId: raw["requestId"], message: raw["message"] }
        : undefined;
    case "applied":
      return typeof raw["statementsCount"] === "number"
        ? { type: "applied", statementsCount: raw["statementsCount"] }
        : undefined;
    case "applyError":
      return typeof raw["code"] === "string" && typeof raw["message"] === "string"
        ? { type: "applyError", code: raw["code"], message: raw["message"] }
        : undefined;
    default:
      return undefined;
  }
}
