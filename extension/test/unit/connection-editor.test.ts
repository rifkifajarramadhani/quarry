import { describe, expect, it } from "vitest";
import type { NetworkProfile, Profile } from "../../src/connections/connection-store";
import {
  draftToProfile,
  duplicateProfile,
  exportProfilesJson,
  parseImportedProfilesJson,
  profileToDraft,
} from "../../src/connections/profile-transfer";
import {
  createEmptyDraft,
  parseConnectionHostToWebview,
  parseConnectionUri,
  parseConnectionWebviewToHost,
  sanitizePersistedConnectionState,
  validateConnectionDraft,
} from "../../src/shared/connection-messages";

describe("connection URI parsing", () => {
  it("parses postgres:// and postgresql:// URIs and isolates embedded passwords", () => {
    const res = parseConnectionUri(
      "postgresql://alice:s3cr3t%21@db.example.com:5433/analytics?sslmode=verify-full",
    );
    expect(res.ok).toBe(true);
    if (!res.ok) return;
    expect(res.patch).toMatchObject({
      driver: "postgres",
      host: "db.example.com",
      port: 5433,
      user: "alice",
      database: "analytics",
      tlsMode: "verify-full",
    });
    expect(res.password).toBe("s3cr3t!");
    expect(JSON.stringify(res.patch)).not.toContain("s3cr3t!");
  });

  it("parses mysql:// and sqlite:// URIs", () => {
    const mysql = parseConnectionUri("mysql://root@127.0.0.1/app?ssl-mode=disable");
    expect(mysql.ok).toBe(true);
    if (mysql.ok) {
      expect(mysql.patch).toMatchObject({
        driver: "mysql",
        host: "127.0.0.1",
        port: 3306,
        user: "root",
        database: "app",
        tlsMode: "disable",
      });
    }

    const sqlite = parseConnectionUri("sqlite:///var/data/app%20main.db");
    expect(sqlite.ok).toBe(true);
    if (sqlite.ok) {
      expect(sqlite.patch).toMatchObject({
        driver: "sqlite",
        sqlitePath: "/var/data/app main.db",
        label: "app main.db",
      });
    }
  });

  it("rejects unsupported URI schemes", () => {
    const bad = parseConnectionUri("redis://localhost:6379");
    expect(bad.ok).toBe(false);
  });
});

describe("zero-secret invariants and profile transfer", () => {
  const sampleNetwork: NetworkProfile = {
    id: "pg-1",
    driver: "postgres",
    label: "Prod Analytics",
    group: "Production",
    environment: "production",
    readOnly: true,
    config: {
      host: "pg.internal",
      port: 5432,
      user: "readonly",
      database: "warehouse",
      tls: { mode: "verify-full", caFile: "/etc/ssl/ca.pem" },
    },
    ssh: {
      host: "bastion.internal",
      port: 22,
      user: "ops",
      authentication: "privateKey",
      privateKeyPath: "/home/ops/.ssh/id_ed25519",
    },
  };

  it("strips any injected secret keys before persisting webview state", () => {
    const dirty = {
      ...createEmptyDraft("postgres"),
      label: "Local",
      password: "super-secret-password",
      sshSecret: "super-secret-passphrase",
    };
    const persisted = sanitizePersistedConnectionState({
      activeTab: "general",
      draft: dirty as unknown as ReturnType<typeof createEmptyDraft>,
    });
    const json = JSON.stringify(persisted);
    expect(json).not.toContain("super-secret-password");
    expect(json).not.toContain("super-secret-passphrase");
  });

  it("exports and re-imports profiles without ever including credentials", () => {
    const polluted = {
      ...sampleNetwork,
      password: "leaked-db-password",
      sshSecret: "leaked-ssh-secret",
    } as Profile;
    const exported = exportProfilesJson([polluted]);
    expect(exported).not.toContain("leaked-db-password");
    expect(exported).not.toContain("leaked-ssh-secret");

    const imported = parseImportedProfilesJson(exported);
    expect(imported).toHaveLength(1);
    expect(imported[0]).toEqual(sampleNetwork);
  });

  it("round-trips profiles through drafts and duplicates with fresh IDs", () => {
    const draft = profileToDraft(sampleNetwork);
    expect(validateConnectionDraft(draft)).toEqual({});
    const rebuilt = draftToProfile(draft, sampleNetwork.id);
    expect(rebuilt).toEqual(sampleNetwork);

    const copy = duplicateProfile(sampleNetwork);
    expect(copy.id).not.toBe(sampleNetwork.id);
    expect(copy.label).toBe("Prod Analytics (Copy)");
    expect(copy.group).toBe("Production");
  });
});

describe("connection webview message validation", () => {
  it("validates pickFile, testConnection, and rejects malformed messages", () => {
    expect(parseConnectionWebviewToHost({ type: "pickFile", field: "caFile" })).toEqual({
      type: "pickFile",
      field: "caFile",
    });
    expect(parseConnectionWebviewToHost({ type: "pickFile", field: "evilField" })).toBeUndefined();
    expect(
      parseConnectionWebviewToHost({
        type: "saveConnection",
        draft: createEmptyDraft("sqlite"),
      }),
    ).toBeDefined();
    expect(
      parseConnectionHostToWebview({
        type: "testResult",
        requestId: 1,
        ok: true,
        serverVersion: "PostgreSQL 17.2",
        latencyMs: 12,
        tlsActive: true,
      }),
    ).toBeDefined();
  });
});
