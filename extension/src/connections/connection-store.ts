import type { Memento, SecretStorage } from "vscode";
import type { NetworkConnectConfig, SshSettings } from "../protocol/generated";

export type Environment = "dev" | "staging" | "production";

interface ProfileOptions {
  environment?: Environment;
  readOnly?: boolean;
  group?: string;
}

export interface SaveSecretOptions {
  clearPassword?: boolean;
  clearSshSecret?: boolean;
}

export interface SqliteProfile extends ProfileOptions {
  id: string;
  driver: "sqlite";
  path: string;
  label: string;
}

export interface NetworkProfile extends ProfileOptions {
  id: string;
  driver: "postgres" | "mysql";
  config: NetworkConnectConfig;
  ssh?: SshSettings;
  label: string;
}

export type Profile = SqliteProfile | NetworkProfile;
export const environmentColors: Record<Environment, string> = {
  dev: "charts.green",
  staging: "charts.yellow",
  production: "charts.red",
};

const PROFILES_KEY = "dbclient.profiles";

export function profileDescription(profile: Profile): string {
  return profile.driver === "sqlite"
    ? profile.path
    : `${profile.config.host}:${profile.config.port}`;
}

export class ConnectionStore {
  private writing = Promise.resolve();
  private cached: Record<string, Profile> | undefined;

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
    this.cached = undefined;
  }

  all(): Record<string, Profile> {
    if (!this.cached) {
      this.cached = {
        ...this.workspaceState.get<Record<string, SqliteProfile>>(PROFILES_KEY, {}),
        ...this.globalState.get<Record<string, Profile>>(PROFILES_KEY, {}),
      };
    }
    return this.cached;
  }

  save(
    profile: Profile,
    password?: string,
    sshSecret?: string,
    options?: SaveSecretOptions,
  ): Promise<void> {
    return this.write(async () => {
      if (options?.clearPassword) {
        await this.secrets.delete(this.secretKey(profile.id));
      } else if (password !== undefined) {
        await this.secrets.store(this.secretKey(profile.id), password);
      }
      const previous = this.all()[profile.id];
      const oldSsh = previous?.driver !== "sqlite" ? previous?.ssh : undefined;
      const ssh = profile.driver !== "sqlite" ? profile.ssh : undefined;
      if (options?.clearSshSecret) {
        await this.secrets.delete(this.sshSecretKey(profile.id));
      } else if (sshSecret !== undefined) {
        await this.secrets.store(this.sshSecretKey(profile.id), sshSecret);
      } else if (
        oldSsh &&
        (!ssh ||
          ssh.authentication !== oldSsh.authentication ||
          ssh.host !== oldSsh.host ||
          ssh.port !== oldSsh.port ||
          ssh.user !== oldSsh.user ||
          ssh.privateKeyPath !== oldSsh.privateKeyPath)
      ) {
        await this.secrets.delete(this.sshSecretKey(profile.id));
      }
      const next = { ...this.all(), [profile.id]: profile };
      await this.globalState.update(PROFILES_KEY, next);
      this.cached = next;
    });
  }

  remove(id: string): Promise<void> {
    return this.write(async () => {
      // Remove the credential from SecretStorage before dropping the profile
      // so a keychain error cannot leave an orphaned secret behind.
      await this.secrets.delete(this.secretKey(id));
      await this.secrets.delete(this.sshSecretKey(id));
      const next = { ...this.all() };
      delete next[id];
      await this.globalState.update(PROFILES_KEY, next);
      this.cached = next;
    });
  }

  password(id: string): Thenable<string | undefined> {
    return this.secrets.get(this.secretKey(id));
  }

  sshSecret(id: string): Thenable<string | undefined> {
    return this.secrets.get(this.sshSecretKey(id));
  }

  async hasPassword(id: string): Promise<boolean> {
    const value = await this.secrets.get(this.secretKey(id));
    return value !== undefined && value.length > 0;
  }

  async hasSshSecret(id: string): Promise<boolean> {
    const value = await this.secrets.get(this.sshSecretKey(id));
    return value !== undefined && value.length > 0;
  }

  private sshSecretKey(id: string): string {
    return `${this.secretKey(id)}.ssh`;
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
