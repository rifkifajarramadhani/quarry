import * as vscode from "vscode";
import { toCoreError } from "../core/core-error";
import { resolveCoreHostPath } from "../core/host-path";
import { attachSurfaceWebview } from "../results/webview-panel";
import {
  type ConnectionEditorInit,
  type ConnectionFileField,
  type ConnectionHostToWebview,
  type ConnectionWebviewToHost,
  createEmptyDraft,
  parseConnectionWebviewToHost,
  validateConnectionDraft,
} from "../shared/connection-messages";
import type { ConnectionStore, Profile } from "./connection-store";
import type { ConnectionsView } from "./connections-view";
import { draftToProfile, draftToTestParams, profileToDraft } from "./profile-transfer";
import type { Sessions } from "./sessions";

const FILE_PICKER_OPTIONS: Record<
  ConnectionFileField,
  { openLabel: string; filters?: Record<string, string[]> }
> = {
  sqlitePath: {
    openLabel: "Select SQLite Database",
    filters: { "SQLite databases": ["db", "sqlite", "sqlite3", "db3"], "All files": ["*"] },
  },
  caFile: {
    openLabel: "Select CA Certificate",
    filters: { Certificates: ["pem", "crt", "cer"], "All files": ["*"] },
  },
  clientCertFile: {
    openLabel: "Select Client Certificate",
    filters: { Certificates: ["pem", "crt", "cer"], "All files": ["*"] },
  },
  clientKeyFile: {
    openLabel: "Select Client Private Key",
    filters: { "Private keys": ["pem", "key"], "All files": ["*"] },
  },
  sshPrivateKeyPath: {
    openLabel: "Select SSH Private Key",
    filters: { "All files": ["*"] },
  },
};

export interface ConnectionEditorOptions {
  /** Existing profile to edit. Omit to create a new connection. */
  profile?: Profile;
  /** Optional prefilled non-secret draft for new/cloned connections. */
  initialDraft?: Profile;
  /** Called once a connection is saved. */
  onSaved?: (profile: Profile) => void;
}

/**
 * Hosts the GUI Connection Editor webview panels.
 *
 * Security invariant: saved passwords and SSH secrets never leave `SecretStorage`
 * into the webview. The host sends only boolean presence indicators.
 */
export class ConnectionEditorManager implements vscode.Disposable {
  private readonly panels = new Map<string, vscode.WebviewPanel>();

  constructor(
    private readonly extensionUri: vscode.Uri,
    private readonly store: ConnectionStore,
    private readonly sessions: Sessions,
    private readonly view: ConnectionsView,
  ) {}

  async open(options: ConnectionEditorOptions = {}): Promise<void> {
    const key = options.profile ? `edit:${options.profile.id}` : "create:new";
    const existing = this.panels.get(key);
    if (existing) {
      existing.reveal();
      return;
    }

    const title = options.profile ? `Edit Connection: ${options.profile.label}` : "New Connection";
    const panel = vscode.window.createWebviewPanel(
      "dbclient.connectionEditor",
      title,
      vscode.ViewColumn.Active,
      {
        enableScripts: true,
        retainContextWhenHidden: false,
      },
    );
    attachSurfaceWebview(panel.webview, this.extensionUri, "connection", title);
    this.panels.set(key, panel);

    let currentProfile = options.profile;
    const post = (message: ConnectionHostToWebview) => {
      void panel.webview.postMessage(message);
    };

    const sendInit = async () => {
      const target = currentProfile ?? options.initialDraft;
      const hasSavedPassword = currentProfile
        ? await this.store.hasPassword(currentProfile.id)
        : false;
      const hasSavedSshSecret = currentProfile
        ? await this.store.hasSshSecret(currentProfile.id)
        : false;
      const existingGroups = [
        ...new Set(
          this.sessions
            .profiles()
            .map((p) => p.group?.trim())
            .filter((g): g is string => Boolean(g)),
        ),
      ].sort((a, b) => a.localeCompare(b));

      const payload: ConnectionEditorInit = {
        mode: currentProfile ? "edit" : "create",
        draft: target ? profileToDraft(target) : createEmptyDraft("postgres"),
        hasSavedPassword,
        hasSavedSshSecret,
        existingGroups,
      };
      post({ type: "init", payload });
    };

    const handleMessage = async (message: ConnectionWebviewToHost) => {
      switch (message.type) {
        case "ready":
          await sendInit();
          return;
        case "cancel":
          panel.dispose();
          return;
        case "pickFile": {
          const opts = FILE_PICKER_OPTIONS[message.field];
          const picked = await vscode.window.showOpenDialog({
            canSelectMany: false,
            openLabel: opts.openLabel,
            ...(opts.filters ? { filters: opts.filters } : {}),
          });
          const uri = picked?.[0];
          if (!uri) {
            return;
          }
          const resolved = resolveCoreHostPath(uri, vscode.env.remoteName, "openSqlite");
          if (!resolved.ok) {
            void vscode.window.showErrorMessage(resolved.message);
            return;
          }
          post({ type: "filePicked", field: message.field, path: resolved.path });
          return;
        }
        case "testConnection": {
          const errors = validateConnectionDraft(message.draft);
          const firstError = Object.values(errors)[0];
          if (firstError) {
            post({
              type: "testResult",
              requestId: message.requestId,
              ok: false,
              code: "INVALID_PARAMS",
              message: firstError,
            });
            return;
          }
          try {
            const params = draftToTestParams(message.draft, message.password, message.sshSecret);
            const result = await this.sessions.testConnectionParams(params, {
              ...(currentProfile ? { profileId: currentProfile.id } : {}),
              useSavedPassword: Boolean(currentProfile) && !message.clearPassword,
              useSavedSshSecret: Boolean(currentProfile) && !message.clearSshSecret,
            });
            post({
              type: "testResult",
              requestId: message.requestId,
              ok: true,
              serverVersion: result.serverVersion,
              latencyMs: result.latencyMs,
              tlsActive: result.tlsActive,
            });
          } catch (error) {
            const coreErr = toCoreError(error);
            post({
              type: "testResult",
              requestId: message.requestId,
              ok: false,
              code: coreErr.code,
              message: coreErr.message,
            });
          }
          return;
        }
        case "saveConnection": {
          const errors = validateConnectionDraft(message.draft);
          const firstError = Object.values(errors)[0];
          if (firstError) {
            post({ type: "saveError", message: firstError });
            return;
          }
          try {
            const profile = draftToProfile(message.draft, currentProfile?.id);
            if (!(await this.sessions.closeProfile(profile.id))) {
              post({
                type: "saveError",
                message: "Close or finish the open transaction before saving changes.",
              });
              return;
            }
            const password =
              message.password !== undefined && message.password.length > 0
                ? message.password
                : undefined;
            const sshSecret =
              message.sshSecret !== undefined && message.sshSecret.length > 0
                ? message.sshSecret
                : undefined;
            await this.store.save(profile, password, sshSecret, {
              ...(message.clearPassword ? { clearPassword: true } : {}),
              ...(message.clearSshSecret ? { clearSshSecret: true } : {}),
            });
            currentProfile = profile;
            panel.title = `Edit Connection: ${profile.label}`;
            this.sessions.notifyProfilesChanged();
            this.view.refresh();
            options.onSaved?.(profile);
            const hasSavedPassword = await this.store.hasPassword(profile.id);
            const hasSavedSshSecret = await this.store.hasSshSecret(profile.id);
            post({
              type: "saved",
              profileId: profile.id,
              hasSavedPassword,
              hasSavedSshSecret,
            });
            void vscode.window.setStatusBarMessage(`Saved connection “${profile.label}”`, 3000);
          } catch (error) {
            post({ type: "saveError", message: toCoreError(error).message });
          }
          return;
        }
      }
    };

    const listener = panel.webview.onDidReceiveMessage((raw: unknown) => {
      const parsed = parseConnectionWebviewToHost(raw);
      if (parsed) {
        void handleMessage(parsed);
      }
    });

    panel.onDidDispose(() => {
      listener.dispose();
      if (this.panels.get(key) === panel) {
        this.panels.delete(key);
      }
    });
  }

  dispose(): void {
    for (const panel of this.panels.values()) {
      panel.dispose();
    }
    this.panels.clear();
  }
}
