import { randomUUID } from "node:crypto";
import * as vscode from "vscode";
import { toCoreError } from "../core/core-error";
import type { TlsMode, TlsSettings } from "../protocol/generated";
import {
  type ConnectionStore,
  type Environment,
  type Profile,
  profileDescription,
} from "./connection-store";
import type { ConnectionsView, Entry } from "./connections-view";
import type { Sessions } from "./sessions";

const TLS_MODES: TlsMode[] = ["verify-full", "verify-ca", "require", "prefer", "disable"];

export function defaultTls(host: string): TlsMode {
  const normalized = host.trim().toLowerCase();
  if (
    normalized.startsWith("/") ||
    ["localhost", "127.0.0.1", "::1", "[::1]"].includes(normalized)
  ) {
    return "prefer";
  }
  return "verify-full";
}

async function certificateSettings(
  mode: TlsMode,
  previous?: TlsSettings,
): Promise<TlsSettings | undefined> {
  if (mode === "disable") {
    return { mode };
  }
  const files = await vscode.window.showQuickPick(["System defaults", "Custom certificate files"], {
    placeHolder: "TLS certificates",
  });
  if (files === undefined) {
    return;
  }
  if (files === "System defaults") {
    return { mode };
  }
  const caFile = await vscode.window.showInputBox({
    prompt: "CA certificate path on the machine running Quarry (optional)",
    value: previous?.caFile ?? "",
  });
  if (caFile === undefined) {
    return;
  }
  const clientCertFile = await vscode.window.showInputBox({
    prompt: "Client certificate path on the machine running Quarry (optional)",
    value: previous?.clientCertFile ?? "",
  });
  if (clientCertFile === undefined) {
    return;
  }
  const clientKeyFile = clientCertFile.trim()
    ? await vscode.window.showInputBox({
        prompt: "Client private key path on the machine running Quarry",
        value: previous?.clientKeyFile ?? "",
        validateInput: (value) => (value.trim() ? undefined : "Enter a client private key path."),
      })
    : "";
  if (clientKeyFile === undefined) {
    return;
  }
  return {
    mode,
    ...(caFile.trim() ? { caFile: caFile.trim() } : {}),
    ...(clientCertFile.trim()
      ? {
          clientCertFile: clientCertFile.trim(),
          clientKeyFile: clientKeyFile.trim(),
        }
      : {}),
  };
}

async function configure(
  existing?: Profile,
): Promise<{ profile: Profile; password?: string } | undefined> {
  const driver =
    existing?.driver ??
    (
      await vscode.window.showQuickPick(
        [
          { label: "PostgreSQL", driver: "postgres" as const },
          { label: "MySQL / MariaDB", driver: "mysql" as const },
          { label: "SQLite", driver: "sqlite" as const },
        ],
        { placeHolder: "Database engine" },
      )
    )?.driver;
  if (!driver) {
    return;
  }

  const label = await vscode.window.showInputBox({
    prompt: "Connection name",
    value: existing?.label ?? "",
    validateInput: (value) => (value.trim() ? undefined : "Enter a name."),
  });
  if (label === undefined) {
    return;
  }
  const environments: Environment[] = ["dev", "staging", "production"];
  const current = existing?.environment ?? "dev";
  const environment = (
    await vscode.window.showQuickPick(
      [current, ...environments.filter((environment) => environment !== current)].map(
        (environment) => ({ label: environment, environment }),
      ),
      { placeHolder: "Connection environment" },
    )
  )?.environment;
  if (environment === undefined) {
    return;
  }
  const access = await vscode.window.showQuickPick(
    existing?.readOnly ? ["Read only", "Read and write"] : ["Read and write", "Read only"],
    { placeHolder: "Database access mode" },
  );
  if (access === undefined) {
    return;
  }
  const readOnly = access === "Read only";
  const trimmedLabel = label.trim();
  if (driver === "sqlite") {
    const path = await vscode.window.showInputBox({
      prompt: "Database path on the machine running Quarry",
      value: existing?.driver === "sqlite" ? existing.path : "",
      validateInput: (value) => (value.trim() ? undefined : "Enter a database path."),
    });
    if (path === undefined) {
      return undefined;
    }
    const trimmedPath = path.trim();
    const id = existing?.id ?? `sqlite:${trimmedPath}`;
    return {
      profile: { id, driver, label: trimmedLabel, path: trimmedPath, environment, readOnly },
    };
  }
  const id = existing?.id ?? randomUUID();

  const previous = existing?.driver !== "sqlite" ? existing?.config : undefined;
  const host = await vscode.window.showInputBox({
    prompt: "Database host",
    value: previous?.host ?? "localhost",
    validateInput: (value) => (value.trim() ? undefined : "Enter a host."),
  });
  if (host === undefined) {
    return;
  }
  const port = await vscode.window.showInputBox({
    prompt: "Database port",
    value: String(previous?.port ?? (driver === "postgres" ? 5432 : 3306)),
    validateInput: (value) =>
      /^\d+$/.test(value) && Number(value) >= 1 && Number(value) <= 65535
        ? undefined
        : "Enter a port between 1 and 65535.",
  });
  if (port === undefined) {
    return;
  }
  const user = await vscode.window.showInputBox({
    prompt: "Database user",
    value: previous?.user ?? "",
    validateInput: (value) => (value.trim() ? undefined : "Enter a user."),
  });
  if (user === undefined) {
    return;
  }
  const database = await vscode.window.showInputBox({
    prompt: "Database name (optional)",
    value: previous?.database ?? "",
  });
  if (database === undefined) {
    return;
  }
  const preferred = previous?.tls?.mode ?? defaultTls(host.trim());
  const tls = await vscode.window.showQuickPick(
    [preferred, ...TLS_MODES.filter((mode) => mode !== preferred)].map((mode) => ({
      label: mode,
      mode,
    })),
    { placeHolder: "TLS policy" },
  );
  const mode = tls?.mode;
  if (mode === undefined) {
    return;
  }
  const certificates = await certificateSettings(mode, previous?.tls);
  if (!certificates) {
    return;
  }
  const password = await vscode.window.showInputBox({
    prompt: existing ? "Password (leave blank to keep the saved password)" : "Password (optional)",
    password: true,
    ignoreFocusOut: true,
  });
  if (password === undefined) {
    return;
  }
  const trimmedUser = user.trim();
  const trimmedDatabase = database.trim();
  const profile: Profile = {
    id,
    driver,
    label: trimmedLabel,
    environment,
    readOnly,
    config: {
      host: host.trim(),
      port: Number(port),
      user: trimmedUser,
      ...(trimmedDatabase ? { database: trimmedDatabase } : {}),
      tls: certificates,
    },
  };
  return password ? { profile, password } : { profile };
}

function profileFromArg(arg: unknown): Profile | undefined {
  if (typeof arg === "object" && arg !== null && "profile" in arg) {
    return (arg as Entry).profile;
  }
  return undefined;
}

export function registerConnectionCommands(
  store: ConnectionStore,
  sessions: Sessions,
  view: ConnectionsView,
): vscode.Disposable[] {
  const pick = async (arg?: unknown) =>
    profileFromArg(arg) ??
    (
      await vscode.window.showQuickPick(
        sessions.profiles().map((profile) => ({
          label: profile.label,
          description: profileDescription(profile),
          profile,
        })),
        { placeHolder: "Choose a connection" },
      )
    )?.profile;
  const command = (id: string, action: (arg?: unknown) => Promise<void>) =>
    vscode.commands.registerCommand(id, async (arg?: unknown) => {
      try {
        await action(arg);
      } catch (error) {
        void vscode.window.showErrorMessage(toCoreError(error).message);
      }
    });
  const save = async (existing?: Profile) => {
    const result = await configure(existing);
    if (result) {
      if (!(await sessions.closeProfile(result.profile.id))) {
        return;
      }
      await store.save(result.profile, result.password);
      sessions.notifyProfilesChanged();
      view.refresh();
    }
  };
  return [
    command("dbclient.addConnection", () => save()),
    command("dbclient.editConnection", async (arg) => {
      const profile = await pick(arg);
      if (profile) {
        await save(profile);
      }
    }),
    command("dbclient.deleteConnection", async (arg) => {
      const profile = await pick(arg);
      if (
        !profile ||
        (await vscode.window.showWarningMessage(
          `Delete the saved connection “${profile.label}”?`,
          { modal: true },
          "Delete",
        )) !== "Delete"
      ) {
        return;
      }
      if (!(await sessions.closeProfile(profile.id))) {
        return;
      }
      await store.remove(profile.id);
      await sessions.pruneBindings(profile.id);
      view.refresh();
    }),
    command("dbclient.testConnection", async (arg) => {
      const profile = await pick(arg);
      if (profile) {
        await sessions.testProfile(profile);
        void vscode.window.showInformationMessage(`Connected to ${profile.label}.`);
      }
    }),
    command("dbclient.disconnectConnection", async (arg) => {
      const profile = await pick(arg);
      if (profile && (await sessions.closeProfile(profile.id))) {
        view.refresh();
        void vscode.window.setStatusBarMessage(`Disconnected ${profile.label}`, 3000);
      }
    }),
    vscode.commands.registerCommand("dbclient.refreshConnections", () => view.refresh()),
  ];
}
