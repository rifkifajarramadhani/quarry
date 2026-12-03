// Typed messages, URI parser, and secret-free state helpers for the Connection Editor.
// Shared between the extension host and the connection webview; keep free of `vscode` and DOM imports.

import type { SshAuthentication, TlsMode } from "../protocol/generated";

export type ConnectionDriver = "postgres" | "mysql" | "sqlite";
export type ConnectionEnvironment = "dev" | "staging" | "production";
export type ConnectionFileField =
  | "sqlitePath"
  | "caFile"
  | "clientCertFile"
  | "clientKeyFile"
  | "sshPrivateKeyPath";

/** Non-secret form state only. Passwords and passphrases never belong in this type. */
export interface ConnectionFormDraft {
  profileId?: string;
  driver: ConnectionDriver;
  label: string;
  group: string;
  environment: ConnectionEnvironment;
  readOnly: boolean;
  sqlitePath: string;
  createIfMissing: boolean;
  host: string;
  port: number;
  user: string;
  database: string;
  tlsMode: TlsMode;
  caFile: string;
  clientCertFile: string;
  clientKeyFile: string;
  sshEnabled: boolean;
  sshHost: string;
  sshPort: number;
  sshUser: string;
  sshAuth: SshAuthentication;
  sshPrivateKeyPath: string;
}

export interface ConnectionEditorInit {
  mode: "create" | "edit";
  draft: ConnectionFormDraft;
  hasSavedPassword: boolean;
  hasSavedSshSecret: boolean;
  existingGroups: string[];
}

export type ConnectionHostToWebview =
  | { type: "init"; payload: ConnectionEditorInit }
  | { type: "filePicked"; field: ConnectionFileField; path: string }
  | {
      type: "testResult";
      requestId: number;
      ok: true;
      serverVersion: string;
      latencyMs: number;
      tlsActive: boolean;
    }
  | { type: "testResult"; requestId: number; ok: false; code: string; message: string }
  | {
      type: "saved";
      profileId: string;
      hasSavedPassword: boolean;
      hasSavedSshSecret: boolean;
    }
  | { type: "saveError"; message: string };

export type ConnectionWebviewToHost =
  | { type: "ready" }
  | { type: "pickFile"; field: ConnectionFileField }
  | {
      type: "testConnection";
      requestId: number;
      draft: ConnectionFormDraft;
      password?: string;
      sshSecret?: string;
      clearPassword?: boolean;
      clearSshSecret?: boolean;
    }
  | {
      type: "saveConnection";
      draft: ConnectionFormDraft;
      password?: string;
      sshSecret?: string;
      clearPassword?: boolean;
      clearSshSecret?: boolean;
    }
  | { type: "cancel" };

export interface PersistedConnectionEditorState {
  profileId?: string;
  activeTab: "general" | "tls" | "ssh" | "safety";
  draft: ConnectionFormDraft;
}

const VALID_DRIVERS = new Set<string>(["postgres", "mysql", "sqlite"]);
const VALID_ENVS = new Set<string>(["dev", "staging", "production"]);
const VALID_TLS = new Set<string>(["disable", "prefer", "require", "verify-ca", "verify-full"]);
const VALID_SSH_AUTH = new Set<string>(["agent", "privateKey", "password"]);
const VALID_FILE_FIELDS = new Set<string>([
  "sqlitePath",
  "caFile",
  "clientCertFile",
  "clientKeyFile",
  "sshPrivateKeyPath",
]);

export function defaultTlsForHost(host: string): TlsMode {
  const normalized = host.trim().toLowerCase();
  if (
    normalized.startsWith("/") ||
    ["localhost", "127.0.0.1", "::1", "[::1]"].includes(normalized)
  ) {
    return "prefer";
  }
  return "verify-full";
}

export function defaultPortForDriver(driver: ConnectionDriver): number {
  return driver === "mysql" ? 3306 : 5432;
}

export function createEmptyDraft(driver: ConnectionDriver = "postgres"): ConnectionFormDraft {
  return {
    driver,
    label: "",
    group: "",
    environment: "dev",
    readOnly: false,
    sqlitePath: "",
    createIfMissing: false,
    host: "localhost",
    port: defaultPortForDriver(driver),
    user: "",
    database: "",
    tlsMode: "prefer",
    caFile: "",
    clientCertFile: "",
    clientKeyFile: "",
    sshEnabled: false,
    sshHost: "",
    sshPort: 22,
    sshUser: "",
    sshAuth: "agent",
    sshPrivateKeyPath: "",
  };
}

/** Strips any unexpected keys so secrets can never enter persisted webview state. */
export function sanitizeConnectionDraft(draft: ConnectionFormDraft): ConnectionFormDraft {
  return {
    ...(draft.profileId ? { profileId: draft.profileId } : {}),
    driver: draft.driver,
    label: draft.label,
    group: draft.group,
    environment: draft.environment,
    readOnly: Boolean(draft.readOnly),
    sqlitePath: draft.sqlitePath,
    createIfMissing: Boolean(draft.createIfMissing),
    host: draft.host,
    port: draft.port,
    user: draft.user,
    database: draft.database,
    tlsMode: draft.tlsMode,
    caFile: draft.caFile,
    clientCertFile: draft.clientCertFile,
    clientKeyFile: draft.clientKeyFile,
    sshEnabled: Boolean(draft.sshEnabled),
    sshHost: draft.sshHost,
    sshPort: draft.sshPort,
    sshUser: draft.sshUser,
    sshAuth: draft.sshAuth,
    sshPrivateKeyPath: draft.sshPrivateKeyPath,
  };
}

export function sanitizePersistedConnectionState(
  state: PersistedConnectionEditorState,
): PersistedConnectionEditorState {
  return {
    ...(state.profileId ? { profileId: state.profileId } : {}),
    activeTab: state.activeTab,
    draft: sanitizeConnectionDraft(state.draft),
  };
}

export type UriParseResult =
  | { ok: true; patch: Partial<ConnectionFormDraft>; password?: string }
  | { ok: false; error: string };

/**
 * Parses `postgres://`, `postgresql://`, `mysql://`, and `sqlite://` URIs.
 * Embedded passwords are returned separately so callers hold them only in
 * ephemeral form state and never log or persist them.
 */
export function parseConnectionUri(raw: string): UriParseResult {
  const input = raw.trim();
  if (!input) {
    return { ok: false, error: "Paste a connection URI first." };
  }
  if (/^sqlite:\/\//i.test(input)) {
    const rest = input.slice("sqlite://".length);
    const [pathPart] = rest.split("?");
    const decoded = decodeUriComponentSafe(pathPart ?? "");
    if (!decoded) {
      return { ok: false, error: "SQLite URI must include a database file path." };
    }
    const baseName = decoded.split(/[/\\]/).filter(Boolean).pop() ?? decoded;
    return {
      ok: true,
      patch: {
        driver: "sqlite",
        sqlitePath: decoded,
        label: baseName,
      },
    };
  }

  let url: URL;
  try {
    url = new URL(input);
  } catch {
    return { ok: false, error: "Could not parse the connection URI." };
  }
  const scheme = url.protocol.replace(/:$/, "").toLowerCase();
  let driver: ConnectionDriver;
  if (scheme === "postgres" || scheme === "postgresql") {
    driver = "postgres";
  } else if (scheme === "mysql" || scheme === "mariadb") {
    driver = "mysql";
  } else {
    return {
      ok: false,
      error: `Unsupported URI scheme "${scheme}". Use postgres://, postgresql://, mysql://, or sqlite://.`,
    };
  }

  const host = url.hostname ? decodeUriComponentSafe(url.hostname) : "localhost";
  const parsedPort = url.port ? Number(url.port) : defaultPortForDriver(driver);
  if (!Number.isInteger(parsedPort) || parsedPort < 1 || parsedPort > 65535) {
    return { ok: false, error: "URI port must be between 1 and 65535." };
  }
  const user = url.username ? decodeUriComponentSafe(url.username) : "";
  const password = url.password ? decodeUriComponentSafe(url.password) : undefined;
  const database = url.pathname.replace(/^\/+/, "");
  const decodedDb = database ? decodeUriComponentSafe(database) : "";
  const sslParam = (
    url.searchParams.get("sslmode") ??
    url.searchParams.get("ssl-mode") ??
    url.searchParams.get("tls") ??
    ""
  )
    .trim()
    .toLowerCase();

  let tlsMode: TlsMode = defaultTlsForHost(host);
  if (sslParam === "disable" || sslParam === "disabled" || sslParam === "false") {
    tlsMode = "disable";
  } else if (sslParam === "prefer" || sslParam === "preferred") {
    tlsMode = "prefer";
  } else if (sslParam === "require" || sslParam === "required" || sslParam === "true") {
    tlsMode = "require";
  } else if (sslParam === "verify-ca" || sslParam === "verify_ca") {
    tlsMode = "verify-ca";
  } else if (
    sslParam === "verify-full" ||
    sslParam === "verify_full" ||
    sslParam === "verify-identity" ||
    sslParam === "verify_identity"
  ) {
    tlsMode = "verify-full";
  }

  const label = decodedDb ? `${decodedDb} (${host})` : `${host}:${parsedPort}`;
  return {
    ok: true,
    patch: {
      driver,
      host,
      port: parsedPort,
      user,
      database: decodedDb,
      tlsMode,
      label,
    },
    ...(password !== undefined ? { password } : {}),
  };
}

function decodeUriComponentSafe(value: string): string {
  try {
    return decodeURIComponent(value);
  } catch {
    return value;
  }
}

export function validateConnectionDraft(draft: ConnectionFormDraft): Record<string, string> {
  const errors: Record<string, string> = {};
  if (!draft.label.trim()) {
    errors["label"] = "Enter a connection name.";
  }
  if (draft.driver === "sqlite") {
    if (!draft.sqlitePath.trim()) {
      errors["sqlitePath"] = "Choose or enter a SQLite database path.";
    }
    return errors;
  }
  if (!draft.host.trim()) {
    errors["host"] = "Enter a database host.";
  }
  if (!Number.isInteger(draft.port) || draft.port < 1 || draft.port > 65535) {
    errors["port"] = "Port must be between 1 and 65535.";
  }
  if (!draft.user.trim()) {
    errors["user"] = "Enter a database user.";
  }
  if (
    draft.tlsMode !== "disable" &&
    Boolean(draft.clientCertFile.trim()) !== Boolean(draft.clientKeyFile.trim())
  ) {
    errors["clientKeyFile"] = "Client TLS requires both a certificate file and a private key file.";
  }
  if (draft.sshEnabled) {
    if (!draft.sshHost.trim() || /\s/.test(draft.sshHost.trim())) {
      errors["sshHost"] = "Enter an SSH bastion host.";
    }
    if (!Number.isInteger(draft.sshPort) || draft.sshPort < 1 || draft.sshPort > 65535) {
      errors["sshPort"] = "SSH port must be between 1 and 65535.";
    }
    if (!draft.sshUser.trim()) {
      errors["sshUser"] = "Enter an SSH user.";
    }
    if (draft.sshAuth === "privateKey" && !draft.sshPrivateKeyPath.trim()) {
      errors["sshPrivateKeyPath"] = "Enter or browse for a private key file.";
    }
  }
  return errors;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function isStr(value: unknown): value is string {
  return typeof value === "string";
}

function isOptStr(value: unknown): value is string | undefined {
  return value === undefined || typeof value === "string";
}

function isOptBool(value: unknown): value is boolean | undefined {
  return value === undefined || typeof value === "boolean";
}

function parseDraft(raw: unknown): ConnectionFormDraft | undefined {
  if (!isRecord(raw)) {
    return undefined;
  }
  const driver = raw["driver"];
  const environment = raw["environment"];
  const tlsMode = raw["tlsMode"];
  const sshAuth = raw["sshAuth"];
  if (
    !isStr(driver) ||
    !VALID_DRIVERS.has(driver) ||
    !isStr(environment) ||
    !VALID_ENVS.has(environment) ||
    !isStr(tlsMode) ||
    !VALID_TLS.has(tlsMode) ||
    !isStr(sshAuth) ||
    !VALID_SSH_AUTH.has(sshAuth)
  ) {
    return undefined;
  }
  if (
    !isOptStr(raw["profileId"]) ||
    !isStr(raw["label"]) ||
    !isStr(raw["group"]) ||
    typeof raw["readOnly"] !== "boolean" ||
    !isStr(raw["sqlitePath"]) ||
    typeof raw["createIfMissing"] !== "boolean" ||
    !isStr(raw["host"]) ||
    typeof raw["port"] !== "number" ||
    !Number.isFinite(raw["port"]) ||
    !isStr(raw["user"]) ||
    !isStr(raw["database"]) ||
    !isStr(raw["caFile"]) ||
    !isStr(raw["clientCertFile"]) ||
    !isStr(raw["clientKeyFile"]) ||
    typeof raw["sshEnabled"] !== "boolean" ||
    !isStr(raw["sshHost"]) ||
    typeof raw["sshPort"] !== "number" ||
    !Number.isFinite(raw["sshPort"]) ||
    !isStr(raw["sshUser"]) ||
    !isStr(raw["sshPrivateKeyPath"])
  ) {
    return undefined;
  }
  return sanitizeConnectionDraft({
    ...(raw["profileId"] ? { profileId: raw["profileId"] } : {}),
    driver: driver as ConnectionDriver,
    label: raw["label"],
    group: raw["group"],
    environment: environment as ConnectionEnvironment,
    readOnly: raw["readOnly"],
    sqlitePath: raw["sqlitePath"],
    createIfMissing: raw["createIfMissing"],
    host: raw["host"],
    port: raw["port"],
    user: raw["user"],
    database: raw["database"],
    tlsMode: tlsMode as TlsMode,
    caFile: raw["caFile"],
    clientCertFile: raw["clientCertFile"],
    clientKeyFile: raw["clientKeyFile"],
    sshEnabled: raw["sshEnabled"],
    sshHost: raw["sshHost"],
    sshPort: raw["sshPort"],
    sshUser: raw["sshUser"],
    sshAuth: sshAuth as SshAuthentication,
    sshPrivateKeyPath: raw["sshPrivateKeyPath"],
  });
}

export function parseConnectionWebviewToHost(raw: unknown): ConnectionWebviewToHost | undefined {
  if (!isRecord(raw) || !isStr(raw["type"])) {
    return undefined;
  }
  switch (raw["type"]) {
    case "ready":
      return { type: "ready" };
    case "cancel":
      return { type: "cancel" };
    case "pickFile":
      return isStr(raw["field"]) && VALID_FILE_FIELDS.has(raw["field"])
        ? { type: "pickFile", field: raw["field"] as ConnectionFileField }
        : undefined;
    case "testConnection": {
      const requestId = raw["requestId"];
      const draft = parseDraft(raw["draft"]);
      if (
        typeof requestId !== "number" ||
        !Number.isSafeInteger(requestId) ||
        requestId < 0 ||
        !draft ||
        !isOptStr(raw["password"]) ||
        !isOptStr(raw["sshSecret"]) ||
        !isOptBool(raw["clearPassword"]) ||
        !isOptBool(raw["clearSshSecret"])
      ) {
        return undefined;
      }
      return {
        type: "testConnection",
        requestId,
        draft,
        ...(raw["password"] !== undefined ? { password: raw["password"] } : {}),
        ...(raw["sshSecret"] !== undefined ? { sshSecret: raw["sshSecret"] } : {}),
        ...(raw["clearPassword"] !== undefined ? { clearPassword: raw["clearPassword"] } : {}),
        ...(raw["clearSshSecret"] !== undefined ? { clearSshSecret: raw["clearSshSecret"] } : {}),
      };
    }
    case "saveConnection": {
      const draft = parseDraft(raw["draft"]);
      if (
        !draft ||
        !isOptStr(raw["password"]) ||
        !isOptStr(raw["sshSecret"]) ||
        !isOptBool(raw["clearPassword"]) ||
        !isOptBool(raw["clearSshSecret"])
      ) {
        return undefined;
      }
      return {
        type: "saveConnection",
        draft,
        ...(raw["password"] !== undefined ? { password: raw["password"] } : {}),
        ...(raw["sshSecret"] !== undefined ? { sshSecret: raw["sshSecret"] } : {}),
        ...(raw["clearPassword"] !== undefined ? { clearPassword: raw["clearPassword"] } : {}),
        ...(raw["clearSshSecret"] !== undefined ? { clearSshSecret: raw["clearSshSecret"] } : {}),
      };
    }
    default:
      return undefined;
  }
}

export function parseConnectionHostToWebview(raw: unknown): ConnectionHostToWebview | undefined {
  if (!isRecord(raw) || !isStr(raw["type"])) {
    return undefined;
  }
  switch (raw["type"]) {
    case "init": {
      const payload = raw["payload"];
      if (!isRecord(payload)) {
        return undefined;
      }
      const draft = parseDraft(payload["draft"]);
      if (
        (payload["mode"] !== "create" && payload["mode"] !== "edit") ||
        !draft ||
        typeof payload["hasSavedPassword"] !== "boolean" ||
        typeof payload["hasSavedSshSecret"] !== "boolean" ||
        !Array.isArray(payload["existingGroups"])
      ) {
        return undefined;
      }
      return {
        type: "init",
        payload: {
          mode: payload["mode"],
          draft,
          hasSavedPassword: payload["hasSavedPassword"],
          hasSavedSshSecret: payload["hasSavedSshSecret"],
          existingGroups: payload["existingGroups"].filter(isStr),
        },
      };
    }
    case "filePicked":
      return isStr(raw["field"]) && VALID_FILE_FIELDS.has(raw["field"]) && isStr(raw["path"])
        ? { type: "filePicked", field: raw["field"] as ConnectionFileField, path: raw["path"] }
        : undefined;
    case "testResult":
      if (typeof raw["requestId"] !== "number") {
        return undefined;
      }
      if (
        raw["ok"] === true &&
        isStr(raw["serverVersion"]) &&
        typeof raw["latencyMs"] === "number" &&
        typeof raw["tlsActive"] === "boolean"
      ) {
        return {
          type: "testResult",
          requestId: raw["requestId"],
          ok: true,
          serverVersion: raw["serverVersion"],
          latencyMs: raw["latencyMs"],
          tlsActive: raw["tlsActive"],
        };
      }
      if (raw["ok"] === false && isStr(raw["code"]) && isStr(raw["message"])) {
        return {
          type: "testResult",
          requestId: raw["requestId"],
          ok: false,
          code: raw["code"],
          message: raw["message"],
        };
      }
      return undefined;
    case "saved":
      return isStr(raw["profileId"]) &&
        typeof raw["hasSavedPassword"] === "boolean" &&
        typeof raw["hasSavedSshSecret"] === "boolean"
        ? {
            type: "saved",
            profileId: raw["profileId"],
            hasSavedPassword: raw["hasSavedPassword"],
            hasSavedSshSecret: raw["hasSavedSshSecret"],
          }
        : undefined;
    case "saveError":
      return isStr(raw["message"]) ? { type: "saveError", message: raw["message"] } : undefined;
    default:
      return undefined;
  }
}
