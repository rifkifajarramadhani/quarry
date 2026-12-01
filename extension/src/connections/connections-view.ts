import * as vscode from "vscode";
import type { CoreClient } from "../core/core-client";
import { toCoreError } from "../core/core-error";
import { type IntrospectParams, Methods, type SchemaNode } from "../protocol/generated";
import { type Profile, profileDescription } from "./connection-store";
import type { Sessions } from "./sessions";

interface Entry {
  profile: Profile;
  path: string[];
  node?: SchemaNode;
}

export class ConnectionsView implements vscode.TreeDataProvider<Entry>, vscode.Disposable {
  private readonly changed = new vscode.EventEmitter<Entry | undefined>();
  readonly onDidChangeTreeData = this.changed.event;

  constructor(
    private readonly sessions: Sessions,
    private readonly core: CoreClient,
  ) {}

  refresh(): void {
    this.changed.fire(undefined);
  }

  dispose(): void {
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
      item.description = node.detail ?? "";
      return item;
    }
    item.description = profileDescription(profile);
    const tls =
      profile.driver === "sqlite" ? undefined : (profile.config.tls?.mode ?? "verify-full");
    item.iconPath = new vscode.ThemeIcon(
      tls === undefined ? "database" : tls === "verify-full" ? "shield" : "warning",
    );
    if (tls !== undefined) {
      item.tooltip = `TLS policy: ${tls}`;
    }
    return item;
  }

  async getChildren(entry?: Entry): Promise<Entry[]> {
    if (!entry) {
      return this.sessions.profiles().map((profile) => ({ profile, path: [] }));
    }
    try {
      const sessionId = await this.sessions.session(entry.profile);
      const params: IntrospectParams = { sessionId, path: entry.path };
      const nodes = await this.core.request<SchemaNode[]>(Methods.introspect, params);
      return nodes.map((node) => ({
        profile: entry.profile,
        path: [...entry.path, node.name],
        node,
      }));
    } catch (error) {
      void vscode.window.showErrorMessage(
        `Could not load schema for ${entry.profile.label}: ${toCoreError(error).message}`,
      );
      return [];
    }
  }
}
