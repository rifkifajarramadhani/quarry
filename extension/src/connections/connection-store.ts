import type { Memento, SecretStorage } from "vscode";
import type { NetworkConnectConfig } from "../protocol/generated";

export interface SqliteProfile {
  id: string;
  driver: "sqlite";
  path: string;
  label: string;
}

export interface NetworkProfile {
  id: string;
  driver: "postgres" | "mysql";
  config: NetworkConnectConfig;
  label: string;
}

export type Profile = SqliteProfile | NetworkProfile;
const PROFILES_KEY = "dbclient.profiles";

export function profileDescription(profile: Profile): string {
  return profile.driver === "sqlite"
    ? profile.path
    : `${profile.config.host}:${profile.config.port}`;
}

export class ConnectionStore {
  private writing = Promise.resolve();

  constructor(
    private readonly globalState: Memento,
    private readonly workspaceState: Memento,
    private readonly secrets: SecretStorage,
  ) {}

  async migrateLegacyProfiles(): Promise<void> {
    const legacy = this.workspaceState.get<Record<string, SqliteProfile>>(PROFILES_KEY);
    if (legacy === undefined) {
      return;
    }
    await this.globalState.update(PROFILES_KEY, this.all());
    await this.workspaceState.update(PROFILES_KEY, undefined);
  }

  all(): Record<string, Profile> {
    return {
      ...this.workspaceState.get<Record<string, SqliteProfile>>(PROFILES_KEY, {}),
      ...this.globalState.get<Record<string, Profile>>(PROFILES_KEY, {}),
    };
  }

  save(profile: Profile, password?: string): Promise<void> {
    return this.write(async () => {
      if (password !== undefined) {
        await this.secrets.store(this.secretKey(profile.id), password);
      }
      await this.globalState.update(PROFILES_KEY, { ...this.all(), [profile.id]: profile });
    });
  }

  remove(id: string): Promise<void> {
    return this.write(async () => {
      const all = { ...this.all() };
      delete all[id];
      await this.globalState.update(PROFILES_KEY, all);
      await this.secrets.delete(this.secretKey(id));
    });
  }

  password(id: string): Thenable<string | undefined> {
    return this.secrets.get(this.secretKey(id));
  }

  private write(update: () => Promise<void>): Promise<void> {
    const operation = this.writing.then(update);
    this.writing = operation.catch(() => {});
    return operation;
  }

  private secretKey(id: string): string {
    return `dbclient.secret.${id}`;
  }
}
