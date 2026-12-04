import * as vscode from "vscode";
import { registerConnectionCommands } from "./connections/connection-commands";
import { ConnectionEditorManager } from "./connections/connection-editor";
import { ConnectionStore, type Profile } from "./connections/connection-store";
import { ConnectionsView } from "./connections/connections-view";
import { Sessions } from "./connections/sessions";
import { CoreClient } from "./core/core-client";
import { toCoreError } from "./core/core-error";
import { collectDiagnostics } from "./core/diagnostics";
import { QueryStartGate } from "./core/query-start-gate";
import { OpsWorkspaceManager } from "./ops/ops-workspace";
import { MAX_PAGE_LIMIT, Methods } from "./protocol/generated";
import { queryStatus, statementLenses } from "./query/editor-actions";
import { HistoryStore } from "./query/history-store";
import { type OpenSqliteArgs, QueryRunner } from "./query/query-runner";
import { sqlLanguage } from "./query/sql-language";
import { RESULTS_VIEW_ID, ResultsPanel } from "./results/results-panel";
import { type ConfirmWarning, confirmWarning } from "./shared/confirm-warning";
import { TableDataViewManager } from "./tables/table-data-view";
import { TableDesignerManager } from "./tables/table-designer";

/** Hooks exposed only when VS Code runs the extension under test. */
export interface TestApi {
  corePid(): number | undefined;
  saveProfile(profile: Profile, password?: string, sshSecret?: string): Promise<void>;
  bindEditor(uri: vscode.Uri, profileId: string): Promise<void>;
  setConfirmationHandler(handler: ConfirmWarning): void;
  openTableView(profile: Profile, path: string[], isView: boolean): Promise<void>;
  /** Result IDs held by open Table Data View tabs. */
  tableViewResultIds(): string[];
  /** Whether the core still serves pages for `resultId`. */
  isResultLive(resultId: string): Promise<boolean>;
}

const LOG_LEVELS = new Set(["error", "warn", "info", "debug", "trace"]);

let activeCore: CoreClient | undefined;

function config(): vscode.WorkspaceConfiguration {
  return vscode.workspace.getConfiguration("dbclient");
}

/** Reads a positive integer setting, clamped to `[min, max]`. */
function intSetting(key: string, fallback: number, min: number, max: number): number {
  const value = config().get<number>(key, fallback);
  return Number.isInteger(value) ? Math.min(Math.max(value, min), max) : fallback;
}

function pageSize(): number {
  return intSetting("results.pageSize", 200, 25, MAX_PAGE_LIMIT);
}

export async function activate(context: vscode.ExtensionContext): Promise<TestApi | undefined> {
  const output = vscode.window.createOutputChannel("DB Client: Core", { log: true });

  let sessions: Sessions | undefined;
  const core = new CoreClient(
    context.extensionPath,
    context.globalStorageUri.fsPath,
    output,
    () => {
      const level = config().get<string>("core.logLevel", "info");
      return {
        path: config().get<string>("core.path", ""),
        logLevel: LOG_LEVELS.has(level) ? level : "info",
        maxRows: intSetting("results.maxRows", 1_000_000, 1, Number.MAX_SAFE_INTEGER),
        maxMemoryMb: intSetting("results.maxMemoryMB", 256, 16, 65_536),
      };
    },
    () => sessions?.hasSessions() ?? false,
  );
  activeCore = core;
  const connections = new ConnectionStore(
    context.globalState,
    context.workspaceState,
    context.secrets,
  );
  await connections.migrateLegacyProfiles();
  let confirm = confirmWarning;
  const ask: ConfirmWarning = (message, action, detail) => confirm(message, action, detail);
  sessions = new Sessions(context.workspaceState, core, connections, ask);
  const connectionsView = new ConnectionsView(sessions, core);
  const connectionEditor = new ConnectionEditorManager(
    context.extensionUri,
    connections,
    sessions,
    connectionsView,
  );
  const tree = vscode.window.createTreeView("dbclient.connections", {
    treeDataProvider: connectionsView,
  });
  let opsWorkspace: OpsWorkspaceManager | undefined;
  const openExportGui = (ctx: {
    resultId: string;
    rowCount: number;
    columns: string[];
    defaultTableName: string;
  }) => opsWorkspace?.openExport(ctx) ?? Promise.resolve();
  const startGate = new QueryStartGate((listener) => core.onQueryEvent(listener));
  context.subscriptions.push(
    startGate,
    core.onDidLoseState(() => startGate.reset()),
  );
  const results = new ResultsPanel(context.extensionUri, core, pageSize, startGate, openExportGui);
  const tableViews = new TableDataViewManager(
    context.extensionUri,
    core,
    startGate,
    sessions,
    pageSize,
    ask,
    openExportGui,
  );
  const tableDesigner = new TableDesignerManager(
    context.extensionUri,
    core,
    startGate,
    sessions,
    connectionsView,
    ask,
  );
  const history = new HistoryStore(context.globalStorageUri.fsPath);
  const runner = new QueryRunner(core, sessions, results, output, history, ask);
  opsWorkspace = new OpsWorkspaceManager(
    context.extensionUri,
    core,
    connections,
    sessions,
    history,
    runner,
    ask,
  );
  const liveSessions = sessions;
  const liveTableViews = tableViews;
  const liveTableDesigner = tableDesigner;
  const liveOpsWorkspace = opsWorkspace;

  context.subscriptions.push(
    output,
    results,
    liveTableViews,
    liveTableDesigner,
    liveOpsWorkspace,
    runner,
    liveSessions,
    connectionEditor,
    queryStatus(liveSessions, results, runner),
    statementLenses(core, liveSessions),
    sqlLanguage(core, liveSessions),
    connectionsView,
    connectionsView.onDidChangeFilter((filter) => {
      tree.description = filter ? `Filtered: ${filter}` : "";
    }),
    tree,
    tree.onDidCollapseElement(({ element }) => connectionsView.cancel(element)),
    tree.onDidChangeVisibility(({ visible }) => {
      if (visible) {
        connectionsView.retryCancelled();
      } else {
        connectionsView.cancel();
      }
    }),
    ...registerConnectionCommands(connections, sessions, connectionsView, runner, connectionEditor),
    vscode.window.registerWebviewViewProvider(RESULTS_VIEW_ID, results, {
      webviewOptions: { retainContextWhenHidden: false },
    }),
    core.onDidLoseSession((sessionId) => {
      const profile = liveSessions.tunnelClosed(sessionId);
      if (profile) {
        connectionsView.refresh();
        void runner.offerReconnect([profile], true);
      }
    }),
    core.onDidLoseState(() => {
      connectionsView.refresh();
      void runner.offerReconnect(liveSessions.invalidateAll());
    }),
    vscode.commands.registerCommand("dbclient.openSqlite", async (args?: OpenSqliteArgs) => {
      const profile = await runner.openSqlite(isOpenArgs(args) ? args : undefined);
      connectionsView.refresh();
      return profile;
    }),
    vscode.commands.registerCommand("dbclient.openTableView", async (arg?: unknown) => {
      const entry = parseTreeNodeArg(arg);
      if (!entry || (entry.node?.kind !== "table" && entry.node?.kind !== "view")) {
        return;
      }
      await liveTableViews.open(entry.profile, entry.path, entry.node.kind === "view");
    }),
    vscode.commands.registerCommand("dbclient.viewDdl", async (arg?: unknown) => {
      const entry = parseTreeNodeArg(arg);
      if (entry) {
        await liveTableDesigner.openViewDdl(entry.profile, entry.path);
      }
    }),
    vscode.commands.registerCommand("dbclient.createTable", async (arg?: unknown) => {
      const entry = parseTreeNodeArg(arg);
      if (!entry) return;
      const schema = entry.node?.kind === "schema" ? entry.node.name : undefined;
      await liveTableDesigner.openCreateTable(entry.profile, schema);
    }),
    vscode.commands.registerCommand("dbclient.designTable", async (arg?: unknown) => {
      const entry = parseTreeNodeArg(arg);
      if (entry && entry.node?.kind === "table") {
        await liveTableDesigner.openAlterTable(entry.profile, entry.path);
      }
    }),
    vscode.commands.registerCommand("dbclient.createDatabase", async (arg?: unknown) => {
      const entry = parseTreeNodeArg(arg);
      if (entry) {
        await liveTableDesigner.openObjectOp(entry.profile, "createDatabase", entry.path);
      }
    }),
    vscode.commands.registerCommand("dbclient.createSchema", async (arg?: unknown) => {
      const entry = parseTreeNodeArg(arg);
      if (entry) {
        await liveTableDesigner.openObjectOp(entry.profile, "createSchema", entry.path);
      }
    }),
    vscode.commands.registerCommand("dbclient.renameTable", async (arg?: unknown) => {
      const entry = parseTreeNodeArg(arg);
      if (entry) {
        await liveTableDesigner.openObjectOp(entry.profile, "renameTable", entry.path);
      }
    }),
    vscode.commands.registerCommand("dbclient.truncateTable", async (arg?: unknown) => {
      const entry = parseTreeNodeArg(arg);
      if (entry) {
        await liveTableDesigner.openObjectOp(entry.profile, "truncateTable", entry.path);
      }
    }),
    vscode.commands.registerCommand("dbclient.dropTable", async (arg?: unknown) => {
      const entry = parseTreeNodeArg(arg);
      if (entry) {
        await liveTableDesigner.openObjectOp(entry.profile, "dropTable", entry.path);
      }
    }),
    vscode.commands.registerCommand("dbclient.dropView", async (arg?: unknown) => {
      const entry = parseTreeNodeArg(arg);
      if (entry) {
        await liveTableDesigner.openObjectOp(entry.profile, "dropView", entry.path);
      }
    }),
    vscode.commands.registerCommand("dbclient.copyQualifiedName", async (arg?: unknown) => {
      const entry = parseTreeNodeArg(arg);
      if (entry) {
        await liveTableDesigner.copySqlAction(entry.profile, entry.path, "qualifiedName");
      }
    }),
    vscode.commands.registerCommand("dbclient.copyAsSelect", async (arg?: unknown) => {
      const entry = parseTreeNodeArg(arg);
      if (entry) {
        await liveTableDesigner.copySqlAction(entry.profile, entry.path, "select");
      }
    }),
    vscode.commands.registerCommand("dbclient.copyAsInsert", async (arg?: unknown) => {
      const entry = parseTreeNodeArg(arg);
      if (entry) {
        await liveTableDesigner.copySqlAction(entry.profile, entry.path, "insert");
      }
    }),
    vscode.commands.registerCommand("dbclient.copyAsUpdate", async (arg?: unknown) => {
      const entry = parseTreeNodeArg(arg);
      if (entry) {
        await liveTableDesigner.copySqlAction(entry.profile, entry.path, "update");
      }
    }),
    vscode.commands.registerCommand("dbclient.importData", async (arg?: unknown) => {
      const entry = parseTreeNodeArg(arg);
      if (entry && entry.node?.kind === "table") {
        await liveOpsWorkspace.openImport(entry.profile, entry.path);
      }
    }),
    vscode.commands.registerCommand("dbclient.backupDatabase", async (arg?: unknown) => {
      const profile = await pickProfileFromArg(arg, liveSessions, "Choose a connection to back up");
      if (profile) {
        await liveOpsWorkspace.openBackup(profile);
      }
    }),
    vscode.commands.registerCommand("dbclient.restoreDatabase", async (arg?: unknown) => {
      const profile = await pickProfileFromArg(arg, liveSessions, "Choose a connection to restore");
      if (profile) {
        await liveOpsWorkspace.openBackup(profile);
      }
    }),
    vscode.commands.registerCommand("dbclient.selectConnection", () => runner.selectConnection()),
    vscode.commands.registerCommand("dbclient.runStatement", () => runner.runStatement()),
    vscode.commands.registerCommand("dbclient.runFile", () => runner.runFile()),
    vscode.commands.registerCommand("dbclient.openHistory", () =>
      liveOpsWorkspace.openHistory("history"),
    ),
    vscode.commands.registerCommand("dbclient.openSavedQueries", () =>
      liveOpsWorkspace.openHistory("saved"),
    ),
    vscode.commands.registerCommand("dbclient.clearHistory", () => runner.clearHistory()),
    vscode.commands.registerCommand("dbclient.exportResult", () => results.exportResult()),
    vscode.commands.registerCommand("dbclient.cancelQuery", () => runner.cancelQuery()),
    vscode.commands.registerCommand("dbclient.collectDiagnostics", () =>
      collectDiagnostics(context, core, pageSize),
    ),
    vscode.commands.registerCommand("dbclient.restartCore", async () => {
      try {
        if (await liveSessions.restartCore()) {
          void vscode.window.setStatusBarMessage("Quarry core restarted", 3000);
        }
      } catch (err) {
        void vscode.window.showErrorMessage(
          `Restarting the core failed: ${err instanceof Error ? err.message : String(err)}`,
        );
      }
    }),
  );

  if (context.extensionMode === vscode.ExtensionMode.Test) {
    return {
      corePid: () => core.pid,
      bindEditor: (uri, profileId) => liveSessions.bind(uri, profileId),
      setConfirmationHandler: (handler) => {
        confirm = handler;
      },
      openTableView: (profile, path, isView) => liveTableViews.open(profile, path, isView),
      tableViewResultIds: () => liveTableViews.liveResultIds(),
      isResultLive: async (resultId) => {
        try {
          await core.request(Methods.fetchRows, { resultId, offset: 0, limit: 1 });
          return true;
        } catch (error) {
          if (toCoreError(error).code === "NOT_FOUND") {
            return false;
          }
          throw error;
        }
      },
      saveProfile: async (profile, password, sshSecret) => {
        await connections.save(profile, password, sshSecret);
        liveSessions.notifyProfilesChanged();
        connectionsView.refresh();
      },
    };
  }
  return undefined;
}

/** Stops the core cleanly; VS Code waits for the returned promise. */
export async function deactivate(): Promise<void> {
  const core = activeCore;
  activeCore = undefined;
  await core?.dispose();
}

function isOpenArgs(value: unknown): value is OpenSqliteArgs {
  return (
    typeof value === "object" &&
    value !== null &&
    typeof (value as { path?: unknown }).path === "string"
  );
}

function parseTreeNodeArg(
  arg: unknown,
): { profile: Profile; path: string[]; node?: { kind?: string; name?: string } } | undefined {
  if (
    typeof arg !== "object" ||
    arg === null ||
    !("profile" in arg) ||
    !("path" in arg) ||
    !Array.isArray((arg as { path: unknown }).path)
  ) {
    return undefined;
  }
  return arg as { profile: Profile; path: string[]; node?: { kind?: string; name?: string } };
}

async function pickProfileFromArg(
  arg: unknown,
  sessions: Sessions,
  placeHolder: string,
): Promise<Profile | undefined> {
  if (typeof arg === "object" && arg !== null && "profile" in arg) {
    return (arg as { profile: Profile }).profile;
  }
  const profiles = sessions.profiles();
  if (profiles.length === 0) {
    void vscode.window.showInformationMessage("Add a database connection first.");
    return undefined;
  }
  const picked = await vscode.window.showQuickPick(
    profiles.map((p) => ({
      label: p.label,
      description: p.driver.toUpperCase(),
      profile: p,
    })),
    { placeHolder },
  );
  return picked?.profile;
}
