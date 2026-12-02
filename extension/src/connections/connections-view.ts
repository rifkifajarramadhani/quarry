import * as vscode from "vscode";
import type { CoreClient } from "../core/core-client";
import { toCoreError } from "../core/core-error";
import {
  type IntrospectParams,
  Methods,
  type SchemaNode,
  type SchemaNodeKind,
} from "../protocol/generated";
import { environmentColors, type Profile, profileDescription } from "./connection-store";
import type { Sessions } from "./sessions";

export interface Entry {
  profile: Profile;
  path: string[];
  node?: SchemaNode;
}

const NODE_ICONS: Record<SchemaNodeKind, string> = {
  database: "database",
  schema: "symbol-namespace",
  table: "table",
  view: "eye",
  column: "symbol-field",
  index: "key",
  foreignKey: "references",
  trigger: "zap",
};

export class ConnectionsView implements vscode.TreeDataProvider<Entry>, vscode.Disposable {
  private readonly loading = new Map<vscode.CancellationTokenSource, Entry>();
  private readonly cancelled = new Set<Entry>();
  private readonly changed = new vscode.EventEmitter<Entry | undefined>();
  readonly onDidChangeTreeData = this.changed.event;

  constructor(
    private readonly sessions: Sessions,
    private readonly core: CoreClient,
  ) {}

  refresh(entry?: Entry): void {
    this.cancel(entry);
    if (!entry) {
      this.cancelled.clear();
    }
    this.changed.fire(entry);
  }

  /** Re-triggers loads that were cancelled when the view was hidden. */
  retryCancelled(): void {
    if (this.cancelled.size === 0) {
      return;
    }
    const entries = [...this.cancelled];
    this.cancelled.clear();
    for (const entry of entries) {
      this.changed.fire(entry);
    }
  }

  cancel(entry?: Entry): void {
    for (const [source, request] of this.loading) {
      if (
        !entry ||
        (entry.profile.id === request.profile.id &&
          entry.path.every((part, index) => request.path[index] === part))
      ) {
        this.cancelled.add(request);
        source.cancel();
      }
    }
  }

  dispose(): void {
    this.cancel();
    this.cancelled.clear();
    this.changed.dispose();
  }

  getTreeItem(entry: Entry): vscode.TreeItem {
    const { profile, node } = entry;
    const item = new vscode.TreeItem(
      node?.name ?? profile.label,
      node?.hasChildren === false
        ? vscode.TreeItemCollapsibleState.None
        : vscode.TreeItemCollapsibleState.Collapsed,
    );
    item.id = JSON.stringify([profile.id, node?.kind, ...entry.path]);
    if (node) {
      item.contextValue = node.kind;
      item.description = node.detail ?? "";
      item.iconPath = new vscode.ThemeIcon(NODE_ICONS[node.kind]);
      return item;
    }
    item.contextValue = "profile";
    const environment = profile.environment ?? "dev";
    item.description = `${environment} · ${profile.readOnly ? "read only · " : ""}${profileDescription(profile)}`;
    const tls =
      profile.driver === "sqlite" ? undefined : (profile.config.tls?.mode ?? "verify-full");
    if (tls === undefined) {
      item.iconPath = new vscode.ThemeIcon(
        "database",
        new vscode.ThemeColor(environmentColors[environment]),
      );
    } else if (tls === "verify-full") {
      item.iconPath = new vscode.ThemeIcon(
        "shield",
        new vscode.ThemeColor(environmentColors[environment]),
      );
    } else if (tls === "verify-ca") {
      item.iconPath = new vscode.ThemeIcon(
        "lock",
        new vscode.ThemeColor(environmentColors[environment]),
      );
    } else if (tls === "disable") {
      item.iconPath = new vscode.ThemeIcon(
        "warning",
        new vscode.ThemeColor(environmentColors[environment]),
      );
    } else {
      item.iconPath = new vscode.ThemeIcon(
        "unlock",
        new vscode.ThemeColor(environmentColors[environment]),
      );
    }
    if (tls !== undefined) {
      item.tooltip = `TLS policy: ${tls}`;
    }
    return item;
  }

  async getChildren(entry?: Entry): Promise<Entry[]> {
    if (!entry) {
      return this.sessions.profiles().map((profile) => ({ profile, path: [] }));
    }
    this.cancelled.delete(entry);
    const source = new vscode.CancellationTokenSource();
    this.loading.set(source, entry);
    try {
      const sessionId = await this.sessions.session(entry.profile);
      if (source.token.isCancellationRequested) {
        return [];
      }
      const params: IntrospectParams = { sessionId, path: entry.path };
      const nodes = await this.core.request<SchemaNode[]>(Methods.introspect, params, source.token);
      return nodes.map((node) => ({
        profile: entry.profile,
        path: [...entry.path, node.name],
        node,
      }));
    } catch (error) {
      if (!source.token.isCancellationRequested) {
        void vscode.window.showErrorMessage(
          `Could not load schema for ${entry.profile.label}: ${toCoreError(error).message}`,
        );
      }
      return [];
    } finally {
      this.loading.delete(source);
      source.dispose();
    }
  }
}
