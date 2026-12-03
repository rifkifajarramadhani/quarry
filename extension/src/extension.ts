import * as vscode from "vscode";
import { registerConnectionCommands } from "./connections/connection-commands";
import { ConnectionEditorManager } from "./connections/connection-editor";
import { ConnectionStore, type Profile } from "./connections/connection-store";
import { ConnectionsView } from "./connections/connections-view";
import { Sessions } from "./connections/sessions";
import { CoreClient } from "./core/core-client";
import { collectDiagnostics } from "./core/diagnostics";
import { MAX_PAGE_LIMIT } from "./protocol/generated";
import { queryStatus, statementLenses } from "./query/editor-actions";
import { HistoryStore } from "./query/history-store";
import { type OpenSqliteArgs, QueryRunner } from "./query/query-runner";
import { sqlLanguage } from "./query/sql-language";
import { RESULTS_VIEW_ID, ResultsPanel } from "./results/results-panel";
import { type ConfirmWarning, confirmWarning } from "./shared/confirm-warning";
import { TableDataViewManager } from "./tables/table-data-view";

/** Hooks exposed only when VS Code runs the extension under test. */
export interface TestApi {
  corePid(): number | undefined;
  saveProfile(profile: Profile, password?: string, sshSecret?: string): Promise<void>;
  bindEditor(uri: vscode.Uri, profileId: string): Promise<void>;
  setConfirmationHandler(handler: ConfirmWarning): void;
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
  let tableViews: TableDataViewManager | undefined;
  const results = new ResultsPanel(context.extensionUri, core, pageSize, (queryId) =>
    Boolean(tableViews?.ownsQuery(queryId)),
  );
  tableViews = new TableDataViewManager(context.extensionUri, core, sessions, pageSize, ask);
  const history = new HistoryStore(context.globalStorageUri.fsPath);
  const runner = new QueryRunner(core, sessions, results, output, history, ask);
  const liveSessions = sessions;
  const liveTableViews = tableViews;

  context.subscriptions.push(
    output,
    results,
    liveTableViews,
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
      if (
        typeof arg !== "object" ||
        arg === null ||
        !("profile" in arg) ||
        !("node" in arg) ||
        !("path" in arg) ||
        !Array.isArray((arg as { path: unknown }).path)
      ) {
        return;
      }
      const entry = arg as {
        profile: Profile;
        path: string[];
        node?: { kind?: string };
      };
      if (entry.node?.kind !== "table" && entry.node?.kind !== "view") {
        return;
      }
      await liveTableViews.open(entry.profile, entry.path, entry.node.kind === "view");
    }),
    vscode.commands.registerCommand("dbclient.selectConnection", () => runner.selectConnection()),
    vscode.commands.registerCommand("dbclient.runStatement", () => runner.runStatement()),
    vscode.commands.registerCommand("dbclient.runFile", () => runner.runFile()),
    vscode.commands.registerCommand("dbclient.openHistory", () => runner.openHistory()),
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
