import { randomUUID } from "node:crypto";
import type { SshSettings, TestConnectionParams, TlsMode } from "../protocol/generated";
import {
  type ConnectionEditorInit,
  type ConnectionFormDraft,
  createEmptyDraft,
  defaultPortForDriver,
  defaultTlsForHost,
  sanitizeConnectionDraft,
} from "../shared/connection-messages";
import type { Environment, NetworkProfile, Profile, SqliteProfile } from "./connection-store";

export function profileToDraft(profile: Profile): ConnectionFormDraft {
  if (profile.driver === "sqlite") {
    return sanitizeConnectionDraft({
      ...createEmptyDraft("sqlite"),
      profileId: profile.id,
      driver: "sqlite",
      label: profile.label,
      group: profile.group ?? "",
      environment: profile.environment ?? "dev",
      readOnly: profile.readOnly ?? false,
      sqlitePath: profile.path,
    });
  }
  const tls = profile.config.tls;
  const ssh = profile.ssh;
  return sanitizeConnectionDraft({
    ...createEmptyDraft(profile.driver),
    profileId: profile.id,
    driver: profile.driver,
    label: profile.label,
    group: profile.group ?? "",
    environment: profile.environment ?? "dev",
    readOnly: profile.readOnly ?? false,
    host: profile.config.host,
    port: profile.config.port,
    user: profile.config.user,
    database: profile.config.database ?? "",
    tlsMode: tls?.mode ?? defaultTlsForHost(profile.config.host),
    caFile: tls?.caFile ?? "",
    clientCertFile: tls?.clientCertFile ?? "",
    clientKeyFile: tls?.clientKeyFile ?? "",
    sshEnabled: Boolean(ssh),
    sshHost: ssh?.host ?? "",
    sshPort: ssh?.port ?? 22,
    sshUser: ssh?.user ?? "",
    sshAuth: ssh?.authentication ?? "agent",
    sshPrivateKeyPath: ssh?.privateKeyPath ?? "",
  });
}

export function draftToProfile(draft: ConnectionFormDraft, existingId?: string): Profile {
  const label = draft.label.trim();
  const group = draft.group.trim();
  const baseOptions = {
    environment: draft.environment,
    readOnly: draft.readOnly,
    ...(group ? { group } : {}),
  };
  if (draft.driver === "sqlite") {
    const path = draft.sqlitePath.trim();
    const id = existingId ?? draft.profileId ?? `sqlite:${path}`;
    return {
      id,
      driver: "sqlite",
      label,
      path,
      ...baseOptions,
    };
  }
  const id = existingId ?? draft.profileId ?? randomUUID();
  const host = draft.host.trim();
  const user = draft.user.trim();
  const database = draft.database.trim();
  const caFile = draft.caFile.trim();
  const clientCertFile = draft.clientCertFile.trim();
  const clientKeyFile = draft.clientKeyFile.trim();
  const tls =
    draft.tlsMode === "disable"
      ? { mode: "disable" as const }
      : {
          mode: draft.tlsMode,
          ...(caFile ? { caFile } : {}),
          ...(clientCertFile && clientKeyFile ? { clientCertFile, clientKeyFile } : {}),
        };
  const ssh: SshSettings | undefined = draft.sshEnabled
    ? {
        host: draft.sshHost.trim(),
        port: draft.sshPort,
        user: draft.sshUser.trim(),
        authentication: draft.sshAuth,
        ...(draft.sshAuth === "privateKey" && draft.sshPrivateKeyPath.trim()
          ? { privateKeyPath: draft.sshPrivateKeyPath.trim() }
          : {}),
      }
    : undefined;
  return {
    id,
    driver: draft.driver,
    label,
    ...baseOptions,
    ...(ssh ? { ssh } : {}),
    config: {
      host,
      port: draft.port,
      user,
      ...(database ? { database } : {}),
      tls,
    },
  };
}

export function draftToTestParams(
  draft: ConnectionFormDraft,
  password?: string,
  sshSecret?: string,
): TestConnectionParams {
  if (draft.driver === "sqlite") {
    return {
      config: {
        driver: "sqlite",
        path: draft.sqlitePath.trim(),
        createIfMissing: draft.createIfMissing,
        readOnly: draft.readOnly,
      },
    };
  }
  const caFile = draft.caFile.trim();
  const clientCertFile = draft.clientCertFile.trim();
  const clientKeyFile = draft.clientKeyFile.trim();
  const database = draft.database.trim();
  const tls =
    draft.tlsMode === "disable"
      ? { mode: "disable" as const }
      : {
          mode: draft.tlsMode,
          ...(caFile ? { caFile } : {}),
          ...(clientCertFile && clientKeyFile ? { clientCertFile, clientKeyFile } : {}),
        };
  const ssh: SshSettings | undefined = draft.sshEnabled
    ? {
        host: draft.sshHost.trim(),
        port: draft.sshPort,
        user: draft.sshUser.trim(),
        authentication: draft.sshAuth,
        ...(draft.sshAuth === "privateKey" && draft.sshPrivateKeyPath.trim()
          ? { privateKeyPath: draft.sshPrivateKeyPath.trim() }
          : {}),
      }
    : undefined;
  return {
    config: {
      driver: draft.driver,
      host: draft.host.trim(),
      port: draft.port,
      user: draft.user.trim(),
      ...(database ? { database } : {}),
      tls,
      readOnly: draft.readOnly,
    },
    ...(password ? { secret: password } : {}),
    ...(ssh ? { ssh } : {}),
    ...(ssh && sshSecret ? { sshSecret } : {}),
  };
}

export function duplicateProfile(source: Profile): Profile {
  const label = `${source.label} (Copy)`;
  if (source.driver === "sqlite") {
    return {
      ...source,
      id: `sqlite:${randomUUID()}`,
      label,
    };
  }
  return {
    ...source,
    id: randomUUID(),
    label,
    config: {
      ...source.config,
      ...(source.config.tls ? { tls: { ...source.config.tls } } : {}),
    },
    ...(source.ssh ? { ssh: { ...source.ssh } } : {}),
  };
}

interface ExportedProfilesEnvelope {
  schemaVersion: 1;
  profiles: Profile[];
}

/**
 * Exports profiles as JSON, strictly whitelisting non-secret fields so
 * passwords, passphrases, or tokens are never included.
 */
export function exportProfilesJson(profiles: Profile[]): string {
  const clean: Profile[] = profiles.map(stripToNonSecretProfile);
  const envelope: ExportedProfilesEnvelope = {
    schemaVersion: 1,
    profiles: clean,
  };
  return `${JSON.stringify(envelope, null, 2)}\n`;
}

function stripToNonSecretProfile(profile: Profile): Profile {
  const base = {
    id: profile.id,
    label: profile.label,
    ...(profile.environment ? { environment: profile.environment } : {}),
    ...(profile.readOnly !== undefined ? { readOnly: profile.readOnly } : {}),
    ...(profile.group ? { group: profile.group } : {}),
  };
  if (profile.driver === "sqlite") {
    return { ...base, driver: "sqlite", path: profile.path };
  }
  const tls = profile.config.tls;
  const ssh = profile.ssh;
  return {
    ...base,
    driver: profile.driver,
    config: {
      host: profile.config.host,
      port: profile.config.port,
      user: profile.config.user,
      ...(profile.config.database ? { database: profile.config.database } : {}),
      ...(tls
        ? {
            tls: {
              mode: tls.mode,
              ...(tls.caFile ? { caFile: tls.caFile } : {}),
              ...(tls.clientCertFile ? { clientCertFile: tls.clientCertFile } : {}),
              ...(tls.clientKeyFile ? { clientKeyFile: tls.clientKeyFile } : {}),
            },
          }
        : {}),
    },
    ...(ssh
      ? {
          ssh: {
            host: ssh.host,
            port: ssh.port,
            user: ssh.user,
            authentication: ssh.authentication,
            ...(ssh.privateKeyPath ? { privateKeyPath: ssh.privateKeyPath } : {}),
          },
        }
      : {}),
  };
}

const VALID_ENV = new Set<Environment>(["dev", "staging", "production"]);
const VALID_TLS = new Set<TlsMode>(["disable", "prefer", "require", "verify-ca", "verify-full"]);
const VALID_SSH_AUTH = new Set(["agent", "privateKey", "password"]);

/** Parses a non-secret profile JSON bundle, assigning fresh IDs when missing and stripping any credentials. */
export function parseImportedProfilesJson(raw: string): Profile[] {
  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch {
    throw new Error("The selected file is not valid JSON.");
  }
  const list = Array.isArray(parsed)
    ? parsed
    : typeof parsed === "object" &&
        parsed !== null &&
        Array.isArray((parsed as { profiles?: unknown }).profiles)
      ? ((parsed as { profiles: unknown[] }).profiles ?? [])
      : null;
  if (!list) {
    throw new Error("Expected a Quarry profiles JSON file containing a `profiles` array.");
  }
  const imported: Profile[] = [];
  for (const item of list) {
    const profile = parseOneImportedProfile(item);
    if (profile) {
      imported.push(profile);
    }
  }
  if (imported.length === 0) {
    throw new Error("No valid Quarry connection profiles were found in the file.");
  }
  return imported;
}

function parseOneImportedProfile(raw: unknown): Profile | undefined {
  if (typeof raw !== "object" || raw === null || Array.isArray(raw)) {
    return undefined;
  }
  const obj = raw as Record<string, unknown>;
  const driver = obj["driver"];
  const label = typeof obj["label"] === "string" ? obj["label"].trim() : "";
  if (!label) {
    return undefined;
  }
  const envRaw = obj["environment"];
  const environment: Environment | undefined =
    typeof envRaw === "string" && VALID_ENV.has(envRaw as Environment)
      ? (envRaw as Environment)
      : undefined;
  const readOnly = typeof obj["readOnly"] === "boolean" ? obj["readOnly"] : undefined;
  const group =
    typeof obj["group"] === "string" && obj["group"].trim() ? obj["group"].trim() : undefined;
  const base = {
    ...(environment ? { environment } : {}),
    ...(readOnly !== undefined ? { readOnly } : {}),
    ...(group ? { group } : {}),
  };

  if (driver === "sqlite") {
    const path = typeof obj["path"] === "string" ? obj["path"].trim() : "";
    if (!path) {
      return undefined;
    }
    const id =
      typeof obj["id"] === "string" && obj["id"].trim() ? obj["id"].trim() : `sqlite:${path}`;
    const profile: SqliteProfile = { id, driver: "sqlite", label, path, ...base };
    return profile;
  }
  if (driver !== "postgres" && driver !== "mysql") {
    return undefined;
  }
  const cfg = obj["config"];
  if (typeof cfg !== "object" || cfg === null || Array.isArray(cfg)) {
    return undefined;
  }
  const c = cfg as Record<string, unknown>;
  const host = typeof c["host"] === "string" ? c["host"].trim() : "";
  const user = typeof c["user"] === "string" ? c["user"].trim() : "";
  const port =
    typeof c["port"] === "number" &&
    Number.isInteger(c["port"]) &&
    c["port"] >= 1 &&
    c["port"] <= 65535
      ? c["port"]
      : defaultPortForDriver(driver);
  if (!host || !user) {
    return undefined;
  }
  const database =
    typeof c["database"] === "string" && c["database"].trim() ? c["database"].trim() : undefined;
  const tlsRaw = c["tls"];
  let tls: NetworkProfile["config"]["tls"];
  if (typeof tlsRaw === "object" && tlsRaw !== null && !Array.isArray(tlsRaw)) {
    const t = tlsRaw as Record<string, unknown>;
    const mode =
      typeof t["mode"] === "string" && VALID_TLS.has(t["mode"] as TlsMode)
        ? (t["mode"] as TlsMode)
        : defaultTlsForHost(host);
    tls = {
      mode,
      ...(typeof t["caFile"] === "string" && t["caFile"].trim()
        ? { caFile: t["caFile"].trim() }
        : {}),
      ...(typeof t["clientCertFile"] === "string" && t["clientCertFile"].trim()
        ? { clientCertFile: t["clientCertFile"].trim() }
        : {}),
      ...(typeof t["clientKeyFile"] === "string" && t["clientKeyFile"].trim()
        ? { clientKeyFile: t["clientKeyFile"].trim() }
        : {}),
    };
  }
  const sshRaw = obj["ssh"];
  let ssh: SshSettings | undefined;
  if (typeof sshRaw === "object" && sshRaw !== null && !Array.isArray(sshRaw)) {
    const s = sshRaw as Record<string, unknown>;
    const sshHost = typeof s["host"] === "string" ? s["host"].trim() : "";
    const sshUser = typeof s["user"] === "string" ? s["user"].trim() : "";
    const sshPort =
      typeof s["port"] === "number" &&
      Number.isInteger(s["port"]) &&
      s["port"] >= 1 &&
      s["port"] <= 65535
        ? s["port"]
        : 22;
    const auth =
      typeof s["authentication"] === "string" && VALID_SSH_AUTH.has(s["authentication"])
        ? (s["authentication"] as SshSettings["authentication"])
        : "agent";
    if (sshHost && sshUser) {
      ssh = {
        host: sshHost,
        port: sshPort,
        user: sshUser,
        authentication: auth,
        ...(typeof s["privateKeyPath"] === "string" && s["privateKeyPath"].trim()
          ? { privateKeyPath: s["privateKeyPath"].trim() }
          : {}),
      };
    }
  }
  const id = typeof obj["id"] === "string" && obj["id"].trim() ? obj["id"].trim() : randomUUID();
  const profile: NetworkProfile = {
    id,
    driver,
    label,
    ...base,
    ...(ssh ? { ssh } : {}),
    config: {
      host,
      port,
      user,
      ...(database ? { database } : {}),
      ...(tls ? { tls } : {}),
    },
  };
  return profile;
}

/** Reports which secrets exist without ever reading their values. */
export interface SecretPresence {
  hasPassword(id: string): Promise<boolean>;
  hasSshSecret(id: string): Promise<boolean>;
}

/**
 * Builds the Connection Editor's `init` payload. Saved secrets stay in
 * `SecretStorage`: the webview learns only whether each one exists.
 */
export async function buildConnectionEditorInit(
  profile: Profile | undefined,
  initialDraft: Profile | undefined,
  secrets: SecretPresence,
  knownProfiles: readonly Profile[],
): Promise<ConnectionEditorInit> {
  const target = profile ?? initialDraft;
  const existingGroups = [
    ...new Set(knownProfiles.map((p) => p.group?.trim()).filter((g): g is string => Boolean(g))),
  ].sort((a, b) => a.localeCompare(b));
  return {
    mode: profile ? "edit" : "create",
    draft: target ? profileToDraft(target) : createEmptyDraft("postgres"),
    hasSavedPassword: profile ? await secrets.hasPassword(profile.id) : false,
    hasSavedSshSecret: profile ? await secrets.hasSshSecret(profile.id) : false,
    existingGroups,
  };
}
