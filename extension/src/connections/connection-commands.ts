import * as vscode from "vscode";
import { toCoreError } from "../core/core-error";
import type { TlsMode } from "../protocol/generated";
import { buildPreviewSql } from "../query/execute-params";
import type { QueryRunner } from "../query/query-runner";
import { defaultTlsForHost } from "../shared/connection-messages";
import type { ConnectionEditorManager } from "./connection-editor";
import { type ConnectionStore, type Profile, profileDescription } from "./connection-store";
import type { ConnectionsView } from "./connections-view";
import {
  duplicateProfile,
  exportProfilesJson,
  parseImportedProfilesJson,
} from "./profile-transfer";
import type { Sessions } from "./sessions";

export function defaultTls(host: string): TlsMode {
  return defaultTlsForHost(host);
}

function profileIdFromArg(arg: unknown): string | undefined {
  if (typeof arg === "object" && arg !== null && "profile" in arg) {
    const { profile } = arg;
    if (typeof profile === "object" && profile !== null && "id" in profile) {
      return typeof profile.id === "string" ? profile.id : undefined;
    }
  }
  return undefined;
}

export function registerConnectionCommands(
  store: ConnectionStore,
  sessions: Sessions,
  view: ConnectionsView,
  runner: QueryRunner,
  editor: ConnectionEditorManager,
): vscode.Disposable[] {
  const pick = async (arg?: unknown) => {
    const profileId = profileIdFromArg(arg);
    if (profileId !== undefined) {
      return sessions.profile(profileId);
    }
    return (
      await vscode.window.showQuickPick(
        sessions.profiles().map((profile) => ({
          label: profile.label,
          description: profile.group
            ? `${profile.group} · ${profileDescription(profile)}`
            : profileDescription(profile),
          profile,
        })),
        { placeHolder: "Choose a connection" },
      )
    )?.profile;
  };
  const command = (id: string, action: (arg?: unknown) => Promise<void>) =>
    vscode.commands.registerCommand(id, async (arg?: unknown) => {
      try {
        await action(arg);
      } catch (error) {
        void vscode.window.showErrorMessage(toCoreError(error).message);
      }
    });

  return [
    command("dbclient.addConnection", async () => {
      await editor.open();
    }),
    command("dbclient.newQuery", async (arg) => {
      let profile: Profile | undefined;
      if (sessions.profiles().length === 0) {
        const action = "Add Connection…";
        if (
          (await vscode.window.showInformationMessage(
            "Add a connection to start a query.",
            action,
          )) === action
        ) {
          await editor.open({
            onSaved: (saved) => {
              void runner.openQuery(saved);
            },
          });
          return;
        }
      } else {
        profile = await pick(arg);
      }
      if (profile) {
        await runner.openQuery(profile);
      }
    }),
    command("dbclient.browseRows", async (arg) => {
      if (
        typeof arg !== "object" ||
        arg === null ||
        !("node" in arg) ||
        typeof arg.node !== "object" ||
        arg.node === null ||
        !("kind" in arg.node) ||
        (arg.node.kind !== "table" && arg.node.kind !== "view") ||
        !("path" in arg) ||
        !Array.isArray(arg.path)
      ) {
        return;
      }
      const profileId = profileIdFromArg(arg);
      const profile = profileId === undefined ? undefined : sessions.profile(profileId);
      if (profile) {
        const sql = buildPreviewSql(profile.driver, arg.path);
        if (sql) {
          await runner.openQuery(profile, sql);
        }
      }
    }),
    command("dbclient.editConnection", async (arg) => {
      const profile = await pick(arg);
      if (profile) {
        await editor.open({ profile });
      }
    }),
    command("dbclient.duplicateConnection", async (arg) => {
      const profile = await pick(arg);
      if (profile) {
        await editor.open({ initialDraft: duplicateProfile(profile) });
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
        const info = await sessions.testProfile(profile);
        const tlsLabel = info.tlsActive ? "TLS encrypted" : "Unencrypted";
        void vscode.window.showInformationMessage(
          `Connected to ${profile.label} (${info.serverVersion}, ${info.latencyMs} ms, ${tlsLabel}).`,
        );
      }
    }),
    command("dbclient.disconnectConnection", async (arg) => {
      const profile = await pick(arg);
      if (profile && (await sessions.closeProfile(profile.id))) {
        view.refresh();
        void vscode.window.setStatusBarMessage(`Disconnected ${profile.label}`, 3000);
      }
    }),
    command("dbclient.filterConnections", async () => {
      const value = await vscode.window.showInputBox({
        prompt: "Filter connections and loaded schema objects (leave empty to clear)",
        value: view.filter,
        placeHolder: "e.g. prod, analytics, users",
      });
      if (value !== undefined) {
        view.setFilter(value);
      }
    }),
    vscode.commands.registerCommand("dbclient.clearConnectionsFilter", () => view.setFilter("")),
    command("dbclient.exportConnections", async () => {
      const profiles = sessions.profiles();
      if (profiles.length === 0) {
        void vscode.window.showInformationMessage("No saved connections to export.");
        return;
      }
      const target = await vscode.window.showSaveDialog({
        saveLabel: "Export Profiles",
        filters: { JSON: ["json"] },
      });
      if (!target) {
        return;
      }
      await vscode.workspace.fs.writeFile(
        target,
        new TextEncoder().encode(exportProfilesJson(profiles)),
      );
      void vscode.window.showInformationMessage(
        `Exported ${profiles.length} non-secret ${profiles.length === 1 ? "profile" : "profiles"} (passwords and SSH secrets excluded).`,
      );
    }),
    command("dbclient.importConnections", async () => {
      const picked = await vscode.window.showOpenDialog({
        canSelectMany: false,
        openLabel: "Import Profiles",
        filters: { JSON: ["json"] },
      });
      const uri = picked?.[0];
      if (!uri) {
        return;
      }
      const raw = new TextDecoder("utf-8").decode(await vscode.workspace.fs.readFile(uri));
      const imported = parseImportedProfilesJson(raw);
      for (const profile of imported) {
        await store.save(profile);
      }
      sessions.notifyProfilesChanged();
      view.refresh();
      void vscode.window.showInformationMessage(
        `Imported ${imported.length} ${imported.length === 1 ? "profile" : "profiles"}. Enter passwords when connecting.`,
      );
    }),
    vscode.commands.registerCommand("dbclient.refreshConnections", () => view.refresh()),
  ];
}
