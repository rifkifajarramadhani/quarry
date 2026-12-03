import type {
  DriverName,
  ExportFormat,
  ExportOptions,
  ImportColumnMapping,
  ImportFormat,
  ImportOptions,
  JobKind,
} from "../protocol/generated";
import type { HistoryEntry, SavedQuery } from "../query/history-store";

export type OpsMode = "export" | "import" | "backup" | "history";

export interface OpsExportContext {
  mode: "export";
  resultId: string;
  rowCount: number;
  columns: string[];
  defaultTableName: string;
}

export interface OpsImportColumn {
  name: string;
  dataType: string;
  nullable: boolean;
}

export interface OpsImportContext {
  mode: "import";
  profileId: string;
  profileLabel: string;
  driver: DriverName;
  path: string[];
  tableName: string;
  columns: OpsImportColumn[];
  readOnly: boolean;
}

export interface OpsBackupContext {
  mode: "backup";
  profileId: string;
  profileLabel: string;
  driver: DriverName;
  readOnly: boolean;
  sourceSummary: string;
  sourceSizeBytes?: number | undefined;
  largeDbWarning?: string | undefined;
  supportsBackup: boolean;
  supportsRestore: boolean;
  restoreNote?: string | undefined;
}

export interface OpsProfileRef {
  id: string;
  label: string;
  driver: DriverName;
}

export interface OpsHistoryContext {
  mode: "history";
  initialTab: "history" | "saved";
  profiles: OpsProfileRef[];
  history: HistoryEntry[];
  savedQueries: SavedQuery[];
}

export type OpsInitContext =
  | OpsExportContext
  | OpsImportContext
  | OpsBackupContext
  | OpsHistoryContext;

export interface OpsJobState {
  jobId: string;
  jobKind: JobKind;
  status: "running" | "finished" | "failed" | "cancelled";
  completed: number;
  total?: number | undefined;
  unit: string;
  message?: string | undefined;
  rowsProcessed?: number | undefined;
  bytesWritten?: number | undefined;
  targetPath?: string | undefined;
  errorMessage?: string | undefined;
}

export type OpsHostToWebview =
  | { type: "init"; context: OpsInitContext }
  | { type: "notice"; tone: "info" | "success" | "warning" | "error"; message: string }
  | { type: "exportDone"; rowsWritten: number; targetPath: string }
  | {
      type: "importPreview";
      sourcePath: string;
      headers: string[];
      rows: Array<Array<string | null>>;
    }
  | { type: "backupTargetPicked"; path: string }
  | { type: "restoreSourcePicked"; path: string }
  | { type: "jobUpdate"; job: OpsJobState }
  | {
      type: "historyData";
      profiles: OpsProfileRef[];
      history: HistoryEntry[];
      savedQueries: SavedQuery[];
    };

export type OpsWebviewToHost =
  | { type: "ready" }
  | { type: "runExport"; format: ExportFormat; options: ExportOptions }
  | { type: "pickImportFile"; format: ImportFormat; delimiter?: string; hasHeader?: boolean }
  | {
      type: "previewImport";
      sourcePath: string;
      format: ImportFormat;
      delimiter?: string;
      hasHeader?: boolean;
    }
  | {
      type: "startImport";
      sourcePath: string;
      format: ImportFormat;
      mapping: ImportColumnMapping[];
      options: ImportOptions;
    }
  | { type: "pickBackupTarget" }
  | { type: "pickRestoreSource" }
  | { type: "startBackup"; targetPath: string }
  | { type: "startRestore"; sourcePath: string }
  | { type: "cancelJob"; jobId: string }
  | { type: "refreshHistory" }
  | { type: "clearHistory" }
  | { type: "openSql"; sql: string; profileId?: string; run: boolean }
  | {
      type: "saveQuery";
      id?: string;
      name: string;
      sql: string;
      profileId?: string;
      pinned?: boolean;
    }
  | { type: "togglePinQuery"; id: string }
  | { type: "deleteSavedQuery"; id: string };

const EXPORT_FORMATS = new Set<ExportFormat>(["csv", "json", "sql"]);
const IMPORT_FORMATS = new Set<ImportFormat>(["csv", "json"]);

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function isExportOptions(value: unknown): value is ExportOptions {
  if (!isRecord(value)) {
    return false;
  }
  const csvDelimiter = value["csvDelimiter"];
  const csvIncludeHeader = value["csvIncludeHeader"];
  const csvQuoteAll = value["csvQuoteAll"];
  const jsonNdjson = value["jsonNdjson"];
  const sqlTableName = value["sqlTableName"];
  const sqlBatchSize = value["sqlBatchSize"];
  return (
    (csvDelimiter === undefined || typeof csvDelimiter === "string") &&
    (csvIncludeHeader === undefined || typeof csvIncludeHeader === "boolean") &&
    (csvQuoteAll === undefined || typeof csvQuoteAll === "boolean") &&
    (jsonNdjson === undefined || typeof jsonNdjson === "boolean") &&
    (sqlTableName === undefined || typeof sqlTableName === "string") &&
    (sqlBatchSize === undefined ||
      (typeof sqlBatchSize === "number" && Number.isInteger(sqlBatchSize) && sqlBatchSize >= 1))
  );
}

function isImportOptions(value: unknown): value is ImportOptions {
  if (!isRecord(value)) {
    return false;
  }
  const delimiter = value["delimiter"];
  const hasHeader = value["hasHeader"];
  const batchSize = value["batchSize"];
  return (
    (delimiter === undefined || typeof delimiter === "string") &&
    (hasHeader === undefined || typeof hasHeader === "boolean") &&
    (batchSize === undefined ||
      (typeof batchSize === "number" && Number.isInteger(batchSize) && batchSize >= 1))
  );
}

function isImportMappingList(value: unknown): value is ImportColumnMapping[] {
  if (!Array.isArray(value)) {
    return false;
  }
  return value.every(
    (item) =>
      isRecord(item) &&
      typeof item["sourceColumn"] === "string" &&
      typeof item["targetColumn"] === "string",
  );
}

/** Validates an untrusted message coming from the ops webview. */
export function parseOpsWebviewToHost(raw: unknown): OpsWebviewToHost | undefined {
  if (!isRecord(raw) || typeof raw["type"] !== "string") {
    return undefined;
  }
  switch (raw["type"]) {
    case "ready":
      return { type: "ready" };
    case "runExport": {
      const format = raw["format"];
      const options = raw["options"];
      if (
        typeof format !== "string" ||
        !EXPORT_FORMATS.has(format as ExportFormat) ||
        !isExportOptions(options)
      ) {
        return undefined;
      }
      return {
        type: "runExport",
        format: format as ExportFormat,
        options,
      };
    }
    case "pickImportFile": {
      const format = raw["format"];
      const delimiter = raw["delimiter"];
      const hasHeader = raw["hasHeader"];
      if (typeof format !== "string" || !IMPORT_FORMATS.has(format as ImportFormat)) {
        return undefined;
      }
      return {
        type: "pickImportFile",
        format: format as ImportFormat,
        ...(typeof delimiter === "string" ? { delimiter } : {}),
        ...(typeof hasHeader === "boolean" ? { hasHeader } : {}),
      };
    }
    case "previewImport": {
      const sourcePath = raw["sourcePath"];
      const format = raw["format"];
      const delimiter = raw["delimiter"];
      const hasHeader = raw["hasHeader"];
      if (
        typeof sourcePath !== "string" ||
        typeof format !== "string" ||
        !IMPORT_FORMATS.has(format as ImportFormat)
      ) {
        return undefined;
      }
      return {
        type: "previewImport",
        sourcePath,
        format: format as ImportFormat,
        ...(typeof delimiter === "string" ? { delimiter } : {}),
        ...(typeof hasHeader === "boolean" ? { hasHeader } : {}),
      };
    }
    case "startImport": {
      const sourcePath = raw["sourcePath"];
      const format = raw["format"];
      const mapping = raw["mapping"];
      const options = raw["options"];
      if (
        typeof sourcePath !== "string" ||
        typeof format !== "string" ||
        !IMPORT_FORMATS.has(format as ImportFormat) ||
        !isImportMappingList(mapping) ||
        !isImportOptions(options)
      ) {
        return undefined;
      }
      return {
        type: "startImport",
        sourcePath,
        format: format as ImportFormat,
        mapping,
        options,
      };
    }
    case "pickBackupTarget":
      return { type: "pickBackupTarget" };
    case "pickRestoreSource":
      return { type: "pickRestoreSource" };
    case "startBackup":
      return typeof raw["targetPath"] === "string"
        ? { type: "startBackup", targetPath: raw["targetPath"] }
        : undefined;
    case "startRestore":
      return typeof raw["sourcePath"] === "string"
        ? { type: "startRestore", sourcePath: raw["sourcePath"] }
        : undefined;
    case "cancelJob":
      return typeof raw["jobId"] === "string" && raw["jobId"].length > 0
        ? { type: "cancelJob", jobId: raw["jobId"] }
        : undefined;
    case "refreshHistory":
      return { type: "refreshHistory" };
    case "clearHistory":
      return { type: "clearHistory" };
    case "openSql": {
      const sql = raw["sql"];
      const run = raw["run"];
      const profileId = raw["profileId"];
      if (typeof sql !== "string" || typeof run !== "boolean") {
        return undefined;
      }
      return {
        type: "openSql",
        sql,
        run,
        ...(typeof profileId === "string" && profileId.length > 0 ? { profileId } : {}),
      };
    }
    case "saveQuery": {
      const name = raw["name"];
      const sql = raw["sql"];
      const id = raw["id"];
      const profileId = raw["profileId"];
      const pinned = raw["pinned"];
      if (typeof name !== "string" || typeof sql !== "string") {
        return undefined;
      }
      return {
        type: "saveQuery",
        name,
        sql,
        ...(typeof id === "string" && id.length > 0 ? { id } : {}),
        ...(typeof profileId === "string" && profileId.length > 0 ? { profileId } : {}),
        ...(typeof pinned === "boolean" ? { pinned } : {}),
      };
    }
    case "togglePinQuery":
      return typeof raw["id"] === "string" && raw["id"].length > 0
        ? { type: "togglePinQuery", id: raw["id"] }
        : undefined;
    case "deleteSavedQuery":
      return typeof raw["id"] === "string" && raw["id"].length > 0
        ? { type: "deleteSavedQuery", id: raw["id"] }
        : undefined;
    default:
      return undefined;
  }
}
