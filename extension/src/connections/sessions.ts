import { basename } from "node:path";
import * as vscode from "vscode";
import type { CoreClient } from "../core/core-client";
import { CoreError, toCoreError } from "../core/core-error";
import type {
  ConnectParams,
  ConnectResult,
  DisconnectParams,
  TestConnectionParams,
  TestConnectionResult,
  TransactionAction,
  TransactionParams,
} from "../protocol/generated";
import { Methods } from "../protocol/generated";

import { type ConfirmWarning, confirmWarning } from "../shared/confirm-warning";
import type { ConnectionStore, Profile, SqliteProfile } from "./connection-store";

const BINDINGS_KEY = "dbclient.bindings";

/**
 * Profiles, editor bindings (`document.uri -> profileId`, persisted in
 * `workspaceState`), and the live session for each profile.
 */
export class Sessions implements vscode.Disposable {
  private readonly bound = new vscode.EventEmitter<void>();
  readonly onDidBind = this.bound.event;
  private readonly live = new Map<string, string>();
  private readonly lost = new Set<string>();
  private restarting = false;
  private readonly openTransactions = new Set<string>();
  private readonly changingTransactions = new Set<string>();
  private readonly closing = new Set<string>();
  private readonly connecting = new Map<string, Promise<string>>();

  constructor(
    private readonly state: vscode.Memento,
    private readonly core: CoreClient,
    private readonly store: ConnectionStore,
    private readonly confirm: ConfirmWarning = confirmWarning,
  ) {}

  dispose(): void {
    this.bound.dispose();
  }

  hasSessions(): boolean {
    return this.live.size > 0;
  }

  liveSessionId(profileId: string): string | undefined {
    return this.live.get(profileId);
  }

  profiles(): Profile[] {
    return Object.values(this.store.all());
  }

  profile(id: string): Profile | undefined {
    return this.store.all()[id];
  }

  async saveSqliteProfile(path: string): Promise<SqliteProfile> {
    const profile: SqliteProfile = {
      id: `sqlite:${path}`,
      driver: "sqlite",
      path,
      label: basename(path),
    };
    await this.store.save(profile);
    return profile;
  }

  boundProfile(uri: vscode.Uri): Profile | undefined {
    const id = this.state.get<Record<string, string>>(BINDINGS_KEY, {})[uri.toString()];
    return id === undefined ? undefined : this.profile(id);
  }

  async bind(uri: vscode.Uri, profileId: string): Promise<void> {
    const all = this.state.get<Record<string, string>>(BINDINGS_KEY, {});
    await this.state.update(BINDINGS_KEY, { ...all, [uri.toString()]: profileId });
    this.bound.fire();
  }

  /** Removes saved editor bindings pointing at a deleted profile and notifies listeners. */
  async pruneBindings(profileId: string): Promise<void> {
    const all = this.state.get<Record<string, string>>(BINDINGS_KEY, {});
    let changed = false;
    const next: Record<string, string> = {};
    for (const [uri, id] of Object.entries(all)) {
      if (id === profileId) {
        changed = true;
      } else {
        next[uri] = id;
      }
    }
    if (changed) {
      await this.state.update(BINDINGS_KEY, next);
    }
    this.bound.fire();
  }

  /** Notifies status bar and CodeLens listeners when profile metadata changed. */
  notifyProfilesChanged(): void {
    this.bound.fire();
  }

  /** Returns the live session for a profile, connecting when needed. */
  async session(profile: Profile, options: { createIfMissing?: boolean } = {}): Promise<string> {
    if (this.closing.has(profile.id) || this.restarting) {
      throw new CoreError("The connection is closing.", "SESSION_LOST");
    }
    const existing = this.live.get(profile.id);
    if (existing !== undefined) {
      return existing;
    }
    let pending = this.connecting.get(profile.id);
    if (pending === undefined) {
      const tracked = this.connect(profile, options.createIfMissing === true)
        .then((id) => {
          if (this.connecting.get(profile.id) !== tracked) {
            const params: DisconnectParams = { sessionId: id };
            void this.core.request(Methods.disconnect, params).catch(() => {});
            throw new CoreError("The core restarted while connecting.", "SESSION_LOST");
          }
          if (this.lost.delete(id)) {
            throw new CoreError("The SSH tunnel closed while connecting.", "SESSION_LOST");
          }
          this.live.set(profile.id, id);
          this.bound.fire();
          return id;
        })
        .finally(() => {
          if (this.connecting.get(profile.id) === tracked) {
            this.connecting.delete(profile.id);
          }
        });
      this.connecting.set(profile.id, tracked);
      pending = tracked;
    }
    return pending;
  }

  /** Drops a session the core reported as lost. */
  forget(sessionId: string): Profile | undefined {
    for (const [profileId, id] of this.live) {
      if (id === sessionId) {
        this.live.delete(profileId);
        this.openTransactions.delete(sessionId);
        this.bound.fire();
        return this.profile(profileId);
      }
    }
    return undefined;
  }

  tunnelClosed(sessionId: string): Profile | undefined {
    const profile = this.forget(sessionId);
    if (!profile && this.connecting.size > 0) {
      // A tunnel can disappear before the connect response arrives.
      this.lost.add(sessionId);
      if (this.lost.size > 64) {
        const oldest = this.lost.values().next().value;
        if (oldest !== undefined) {
          this.lost.delete(oldest);
        }
      }
    }
    return profile;
  }

  /** Called when the core stops: every session is gone. */
  invalidateAll(): Profile[] {
    const lost = [...this.live.keys()]
      .map((id) => this.profile(id))
      .filter((p): p is Profile => p !== undefined);
    this.live.clear();
    this.lost.clear();
    this.openTransactions.clear();
    this.bound.fire();
    this.connecting.clear();
    return lost;
  }

  hasOpenTransaction(profileId: string): boolean {
    const id = this.live.get(profileId);
    return id !== undefined && this.openTransactions.has(id);
  }

  get openTransactionCount(): number {
    return this.openTransactions.size;
  }

  async restartCore(): Promise<boolean> {
    if (this.changingTransactions.size > 0 || this.closing.size > 0) {
      void vscode.window.showWarningMessage("Wait for the connection operation to finish.");
      return false;
    }
    if (this.openTransactions.size === 0) {
      // CoreClient serializes retries and handles a core that is still starting.
      await this.core.restart();
      return true;
    }
    if (this.restarting) {
      return false;
    }
    this.restarting = true;
    try {
      if (
        !(await this.confirm(
          "Restart Quarry and roll back all open transactions?",
          "Restart and Roll Back",
        ))
      ) {
        return false;
      }
      await this.core.restart();
      return true;
    } finally {
      this.restarting = false;
    }
  }

  async changeTransaction(profile: Profile, action: TransactionAction): Promise<void> {
    if (
      this.restarting ||
      this.changingTransactions.has(profile.id) ||
      this.closing.has(profile.id)
    ) {
      throw new CoreError("Wait for the connection operation to finish.", "INVALID_PARAMS");
    }
    this.changingTransactions.add(profile.id);
    try {
      const id = action === "begin" ? await this.session(profile) : this.live.get(profile.id);
      if (id === undefined) {
        return;
      }
      const params: TransactionParams = { sessionId: id, action };
      try {
        await this.core.request(Methods.transaction, params);
      } catch (error) {
        if (toCoreError(error).code === "SESSION_LOST") {
          this.forget(id);
        }
        throw error;
      }
      if (this.live.get(profile.id) === id) {
        if (action === "begin") {
          this.openTransactions.add(id);
        } else {
          this.openTransactions.delete(id);
        }
        this.bound.fire();
      }
    } finally {
      this.changingTransactions.delete(profile.id);
    }
  }

  async closeProfile(profileId: string): Promise<boolean> {
    if (this.changingTransactions.has(profileId) || this.closing.has(profileId)) {
      void vscode.window.showWarningMessage("Wait for the connection operation to finish.");
      return false;
    }
    this.closing.add(profileId);
    try {
      const id = this.live.get(profileId);
      if (
        id !== undefined &&
        this.openTransactions.has(id) &&
        !(await this.confirm(
          "Disconnect and roll back the open transaction?",
          "Disconnect and Roll Back",
        ))
      ) {
        return false;
      }
      this.connecting.delete(profileId);
      if (id !== undefined) {
        this.forget(id);
        const params: DisconnectParams = { sessionId: id };
        if (this.core.isRunning) {
          await this.core.request(Methods.disconnect, params);
        }
      }
      return true;
    } finally {
      this.closing.delete(profileId);
    }
  }

  async testProfile(profile: Profile): Promise<TestConnectionResult> {
    const params: TestConnectionParams = {
      config:
        profile.driver === "sqlite"
          ? {
              driver: "sqlite",
              path: profile.path,
              createIfMissing: false,
              readOnly: profile.readOnly ?? false,
            }
          : { driver: profile.driver, ...profile.config, readOnly: profile.readOnly ?? false },
    };
    if (profile.driver !== "sqlite") {
      const password = await this.store.password(profile.id);
      if (password !== undefined) {
        params.secret = password;
      }
      if (profile.ssh) {
        params.ssh = profile.ssh;
        if (profile.ssh.authentication !== "agent") {
          const sshSecret = await this.store.sshSecret(profile.id);
          if (sshSecret !== undefined) {
            params.sshSecret = sshSecret;
          }
        }
      }
    }
    return this.testConnectionParams(params);
  }

  async testConnectionParams(
    params: TestConnectionParams,
    savedSecrets?: { profileId?: string; useSavedPassword?: boolean; useSavedSshSecret?: boolean },
  ): Promise<TestConnectionResult> {
    const request: TestConnectionParams = { ...params };
    if (
      request.secret === undefined &&
      savedSecrets?.profileId &&
      savedSecrets.useSavedPassword &&
      request.config.driver !== "sqlite"
    ) {
      const saved = await this.store.password(savedSecrets.profileId);
      if (saved !== undefined) {
        request.secret = saved;
      }
    }
    if (
      request.ssh &&
      request.ssh.authentication !== "agent" &&
      request.sshSecret === undefined &&
      savedSecrets?.profileId &&
      savedSecrets.useSavedSshSecret
    ) {
      const saved = await this.store.sshSecret(savedSecrets.profileId);
      if (saved !== undefined) {
        request.sshSecret = saved;
      }
    }
    if (request.config.readOnly) {
      await this.core.requireFeature("querySafety");
    }
    if (request.ssh) {
      const ssh = request.ssh;
      await this.core.requireFeature("sshTunnels");
      return vscode.window.withProgress(
        {
          location: vscode.ProgressLocation.Notification,
          title: "Testing connection through SSH",
          cancellable: true,
        },
        async (_progress, token) => {
          try {
            return await this.core.request<TestConnectionResult>(
              Methods.testConnection,
              request,
              token,
            );
          } catch (error) {
            const reason = toCoreError(error);
            if (
              reason.code !== "SSH_HOST_UNTRUSTED" ||
              !reason.sshFingerprint ||
              token.isCancellationRequested
            ) {
              throw error;
            }
            const approved = await this.confirm(
              `Trust the SSH host key for ${ssh.host}:${ssh.port}?`,
              "Trust SSH Host Key",
              `Compare this fingerprint with a trusted copy before accepting.\n${reason.sshFingerprint}`,
            );
            if (!approved || token.isCancellationRequested) {
              throw new CoreError("SSH connection canceled.", "CANCELLED");
            }
            return this.core.request<TestConnectionResult>(
              Methods.testConnection,
              {
                ...request,
                approvedSshFingerprint: reason.sshFingerprint,
              },
              token,
            );
          }
        },
      );
    }
    return this.core.request<TestConnectionResult>(Methods.testConnection, request);
  }

  private async connect(profile: Profile, createIfMissing: boolean): Promise<string> {
    const params: ConnectParams = {
      profileId: profile.id,
      config:
        profile.driver === "sqlite"
          ? {
              driver: "sqlite",
              path: profile.path,
              createIfMissing,
              readOnly: profile.readOnly ?? false,
            }
          : { driver: profile.driver, ...profile.config, readOnly: profile.readOnly ?? false },
    };
    if (profile.driver !== "sqlite") {
      const password = await this.store.password(profile.id);
      if (password !== undefined) {
        params.secret = password;
      }
    }
    if (profile.readOnly) {
      await this.core.requireFeature("querySafety");
    }
    if (profile.driver !== "sqlite" && profile.ssh) {
      const ssh = profile.ssh;
      await this.core.requireFeature("sshTunnels");
      params.ssh = ssh;
      if (ssh.authentication !== "agent") {
        const sshSecret = await this.store.sshSecret(profile.id);
        if (sshSecret !== undefined) {
          params.sshSecret = sshSecret;
        }
      }
      return vscode.window.withProgress(
        {
          location: vscode.ProgressLocation.Notification,
          title: "Connecting through SSH",
          cancellable: true,
        },
        async (_progress, token) => {
          try {
            return (await this.core.request<ConnectResult>(Methods.connect, params, token))
              .sessionId;
          } catch (error) {
            const reason = toCoreError(error);
            if (
              reason.code !== "SSH_HOST_UNTRUSTED" ||
              !reason.sshFingerprint ||
              token.isCancellationRequested
            ) {
              throw error;
            }
            const approved = await this.confirm(
              `Trust the SSH host key for ${ssh.host}:${ssh.port}?`,
              "Trust SSH Host Key",
              `Compare this fingerprint with a trusted copy before accepting.\n${reason.sshFingerprint}`,
            );
            if (!approved || token.isCancellationRequested) {
              throw new CoreError("SSH connection canceled.", "CANCELLED");
            }
            return (
              await this.core.request<ConnectResult>(
                Methods.connect,
                {
                  ...params,
                  approvedSshFingerprint: reason.sshFingerprint,
                },
                token,
              )
            ).sessionId;
          }
        },
      );
    }
    const result = await this.core.request<ConnectResult>(Methods.connect, params);
    return result.sessionId;
  }
}
