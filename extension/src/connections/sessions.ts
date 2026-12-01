import { basename } from "node:path";
import * as vscode from "vscode";
import type { CoreClient } from "../core/core-client";
import { CoreError } from "../core/core-error";
import type { ConnectParams, ConnectResult, DisconnectParams } from "../protocol/generated";
import { Methods } from "../protocol/generated";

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
  private readonly connecting = new Map<string, Promise<string>>();

  constructor(
    private readonly state: vscode.Memento,
    private readonly core: CoreClient,
    private readonly store: ConnectionStore,
  ) {}

  dispose(): void {
    this.bound.dispose();
  }

  hasSessions(): boolean {
    return this.live.size > 0;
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
          this.live.set(profile.id, id);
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
  forget(sessionId: string): void {
    for (const [profileId, id] of this.live) {
      if (id === sessionId) {
        this.live.delete(profileId);
      }
    }
  }

  /** Called when the core stops: every session is gone. */
  invalidateAll(): Profile[] {
    const lost = [...this.live.keys()]
      .map((id) => this.profile(id))
      .filter((p): p is Profile => p !== undefined);
    this.live.clear();
    this.connecting.clear();
    return lost;
  }

  async closeProfile(profileId: string): Promise<void> {
    this.connecting.delete(profileId);
    const id = this.live.get(profileId);
    if (id !== undefined) {
      this.live.delete(profileId);
      const params: DisconnectParams = { sessionId: id };
      try {
        await this.core.request(Methods.disconnect, params);
      } catch {
        // Core may already be stopped or unreachable; still allow profile edits/deletes.
      }
    }
  }

  async testProfile(profile: Profile): Promise<void> {
    const sessionId = await this.connect(profile, false);
    const params: DisconnectParams = { sessionId };
    await this.core.request(Methods.disconnect, params);
  }

  private async connect(profile: Profile, createIfMissing: boolean): Promise<string> {
    const params: ConnectParams = {
      profileId: profile.id,
      config:
        profile.driver === "sqlite"
          ? { driver: "sqlite", path: profile.path, createIfMissing }
          : { driver: profile.driver, ...profile.config },
    };
    if (profile.driver !== "sqlite") {
      const password = await this.store.password(profile.id);
      if (password !== undefined) {
        params.secret = password;
      }
    }
    const result = await this.core.request<ConnectResult>(Methods.connect, params);
    return result.sessionId;
  }
}
