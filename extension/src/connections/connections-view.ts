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

export interface GroupEntry {
  readonly isGroup: true;
  readonly groupName: string;
}

export interface NodeEntry {
  readonly isGroup?: false;
  profile: Profile;
  path: string[];
  node?: SchemaNode;
}

export type Entry = GroupEntry | NodeEntry;

export function isGroupEntry(entry: Entry): entry is GroupEntry {
  return entry.isGroup === true;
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

function cacheKey(profileId: string, path: string[]): string {
  return JSON.stringify([profileId, ...path]);
}

export class ConnectionsView implements vscode.TreeDataProvider<Entry>, vscode.Disposable {
  private readonly loading = new Map<vscode.CancellationTokenSource, NodeEntry>();
  private readonly cancelled = new Set<NodeEntry>();
  private readonly loadedChildren = new Map<string, SchemaNode[]>();
  private readonly changed = new vscode.EventEmitter<Entry | undefined>();
  readonly onDidChangeTreeData = this.changed.event;
  private filterText = "";
  private readonly filterChanged = new vscode.EventEmitter<string>();
  readonly onDidChangeFilter = this.filterChanged.event;

  constructor(
    private readonly sessions: Sessions,
    private readonly core: CoreClient,
  ) {}

  get filter(): string {
    return this.filterText;
  }

  setFilter(value: string): void {
    const next = value.trim();
    if (next === this.filterText) {
      return;
    }
    this.filterText = next;
    this.filterChanged.fire(next);
    this.changed.fire(undefined);
  }

  refresh(entry?: Entry): void {
    this.cancel(entry);
    if (!entry) {
      this.cancelled.clear();
      this.loadedChildren.clear();
    } else if (!isGroupEntry(entry)) {
      this.clearCachedSubtree(entry.profile.id, entry.path);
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
        isGroupEntry(entry) ||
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
    this.loadedChildren.clear();
    this.changed.dispose();
    this.filterChanged.dispose();
  }

  getTreeItem(entry: Entry): vscode.TreeItem {
    if (isGroupEntry(entry)) {
      const item = new vscode.TreeItem(
        entry.groupName,
        this.filterText
          ? vscode.TreeItemCollapsibleState.Expanded
          : vscode.TreeItemCollapsibleState.Collapsed,
      );
      item.id = `group:${entry.groupName}`;
      item.contextValue = "group";
      item.iconPath = new vscode.ThemeIcon("folder");
      const count = this.profilesInGroup(entry.groupName).length;
      item.description = `${count} ${count === 1 ? "connection" : "connections"}`;
      return item;
    }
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
      if (node.kind === "table" || node.kind === "view") {
        item.command = {
          command: "dbclient.openTableView",
          title: "Open Table Data View",
          arguments: [entry],
        };
      }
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
      const profiles = this.sessions
        .profiles()
        .filter((profile) => this.profileMatchesFilter(profile))
        .sort((a, b) => a.label.localeCompare(b.label));
      const groups = new Set<string>();
      const ungrouped: NodeEntry[] = [];
      for (const profile of profiles) {
        const groupName = profile.group?.trim();
        if (groupName) {
          groups.add(groupName);
        } else {
          ungrouped.push({ profile, path: [] });
        }
      }
      const groupEntries: GroupEntry[] = [...groups]
        .sort((a, b) => a.localeCompare(b))
        .map((groupName) => ({ isGroup: true, groupName }));
      return [...groupEntries, ...ungrouped];
    }

    if (isGroupEntry(entry)) {
      return this.profilesInGroup(entry.groupName).map((profile) => ({ profile, path: [] }));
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
      this.loadedChildren.set(cacheKey(entry.profile.id, entry.path), nodes);
      const needle = this.filterText.toLowerCase();
      const filtered =
        !needle || this.profileHeaderMatches(entry.profile, needle)
          ? nodes
          : nodes.filter((node) =>
              this.nodeOrLoadedDescendantMatches(entry.profile.id, entry.path, node, needle),
            );
      return filtered.map((node) => ({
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

  private profilesInGroup(groupName: string): Profile[] {
    return this.sessions
      .profiles()
      .filter(
        (profile) => profile.group?.trim() === groupName && this.profileMatchesFilter(profile),
      )
      .sort((a, b) => a.label.localeCompare(b.label));
  }

  private profileMatchesFilter(profile: Profile): boolean {
    const needle = this.filterText.toLowerCase();
    if (!needle) {
      return true;
    }
    if (this.profileHeaderMatches(profile, needle)) {
      return true;
    }
    return this.hasLoadedNodeMatch(profile.id, needle);
  }

  private profileHeaderMatches(profile: Profile, needle: string): boolean {
    const haystack = [
      profile.label,
      profile.group ?? "",
      profile.driver,
      profile.environment ?? "dev",
      profileDescription(profile),
    ]
      .join(" ")
      .toLowerCase();
    return haystack.includes(needle);
  }

  private hasLoadedNodeMatch(profileId: string, needle: string): boolean {
    const prefix = `["${profileId}"`;
    for (const [key, nodes] of this.loadedChildren) {
      if (!key.startsWith(prefix)) {
        continue;
      }
      if (
        nodes.some(
          (node) =>
            node.name.toLowerCase().includes(needle) ||
            (node.detail?.toLowerCase().includes(needle) ?? false),
        )
      ) {
        return true;
      }
    }
    return false;
  }

  private nodeOrLoadedDescendantMatches(
    profileId: string,
    parentPath: string[],
    node: SchemaNode,
    needle: string,
  ): boolean {
    if (
      node.name.toLowerCase().includes(needle) ||
      (node.detail?.toLowerCase().includes(needle) ?? false)
    ) {
      return true;
    }
    const nextPath = [...parentPath, node.name];
    const children = this.loadedChildren.get(cacheKey(profileId, nextPath));
    if (!children) {
      // Keep unloaded container nodes visible when filtering so users can expand them.
      return node.hasChildren;
    }
    return children.some((child) =>
      this.nodeOrLoadedDescendantMatches(profileId, nextPath, child, needle),
    );
  }

  private clearCachedSubtree(profileId: string, path: string[]): void {
    const targetPrefix = JSON.stringify([profileId, ...path]).slice(0, -1);
    for (const key of [...this.loadedChildren.keys()]) {
      if (key.startsWith(targetPrefix)) {
        this.loadedChildren.delete(key);
      }
    }
  }
}
