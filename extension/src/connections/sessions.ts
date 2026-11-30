import { basename } from "node:path";
import type * as vscode from "vscode";
import type { CoreClient } from "../core/core-client";
import { CoreError } from "../core/core-error";
import type { ConnectParams, ConnectResult, DisconnectParams } from "../protocol/generated";
import { Methods } from "../protocol/generated";

/** A saved SQLite connection. Holds no secrets. */
export interface SqliteProfile {
  id: string;
  driver: "sqlite";
  path: string;
  label: string;
}

const PROFILES_KEY = "dbclient.profiles";
const BINDINGS_KEY = "dbclient.bindings";

/**
 * Profiles, editor bindings (`document.uri -> profileId`, persisted in
 * `workspaceState`), and the live session for each profile.
 */
export class Sessions {
  private readonly live = new Map<string, string>();
  private readonly connecting = new Map<string, Promise<string>>();

  constructor(
    private readonly state: vscode.Memento,
    private readonly core: CoreClient,
  ) {}

  hasSessions(): boolean {
    return this.live.size > 0;
  }

  profiles(): SqliteProfile[] {
    return Object.values(this.state.get<Record<string, SqliteProfile>>(PROFILES_KEY, {}));
  }

  profile(id: string): SqliteProfile | undefined {
    return this.state.get<Record<string, SqliteProfile>>(PROFILES_KEY, {})[id];
  }

  async saveSqliteProfile(path: string): Promise<SqliteProfile> {
    const profile: SqliteProfile = {
      id: `sqlite:${path}`,
      driver: "sqlite",
      path,
      label: basename(path),
    };
    const all = this.state.get<Record<string, SqliteProfile>>(PROFILES_KEY, {});
    await this.state.update(PROFILES_KEY, { ...all, [profile.id]: profile });
    return profile;
  }

  boundProfile(uri: vscode.Uri): SqliteProfile | undefined {
    const id = this.state.get<Record<string, string>>(BINDINGS_KEY, {})[uri.toString()];
    return id === undefined ? undefined : this.profile(id);
  }

  async bind(uri: vscode.Uri, profileId: string): Promise<void> {
    const all = this.state.get<Record<string, string>>(BINDINGS_KEY, {});
    await this.state.update(BINDINGS_KEY, { ...all, [uri.toString()]: profileId });
  }

  /** Returns the live session for a profile, connecting when needed. */
  async session(
    profile: SqliteProfile,
    options: { createIfMissing?: boolean } = {},
  ): Promise<string> {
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
  invalidateAll(): SqliteProfile[] {
    const lost = [...this.live.keys()]
      .map((id) => this.profile(id))
      .filter((p): p is SqliteProfile => p !== undefined);
    this.live.clear();
    this.connecting.clear();
    return lost;
  }

  private async connect(profile: SqliteProfile, createIfMissing: boolean): Promise<string> {
    const params: ConnectParams = {
      profileId: profile.id,
      config: { driver: "sqlite", path: profile.path, createIfMissing },
    };
    const result = await this.core.request<ConnectResult>(Methods.connect, params);
    return result.sessionId;
  }
}
