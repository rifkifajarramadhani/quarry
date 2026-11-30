import * as vscode from "vscode";
import { Sessions } from "./connections/sessions";
import { CoreClient } from "./core/core-client";
import { MAX_PAGE_LIMIT } from "./protocol/generated";
import { type OpenSqliteArgs, QueryRunner } from "./query/query-runner";
import { RESULTS_VIEW_ID, type RenderedPage, ResultsPanel } from "./results/results-panel";
import type { QueryViewState } from "./shared/webview-messages";

/** Hooks exposed only when VS Code runs the extension under test. */
export interface TestApi {
  corePid(): number | undefined;
  results(): { state: QueryViewState | null; rendered: RenderedPage | undefined };
}

const LOG_LEVELS = new Set(["error", "warn", "info", "debug", "trace"]);

let activeCore: CoreClient | undefined;

function config(): vscode.WorkspaceConfiguration {
  return vscode.workspace.getConfiguration("dbclient");
}

function pageSize(): number {
  const value = config().get<number>("results.pageSize", 200);
  return Number.isInteger(value) ? Math.min(Math.max(value, 1), MAX_PAGE_LIMIT) : 200;
}

export function activate(context: vscode.ExtensionContext): TestApi | undefined {
  const output = vscode.window.createOutputChannel("DB Client: Core", { log: true });

  let sessions: Sessions | undefined;
  const core = new CoreClient(
    context.extensionPath,
    output,
    () => {
      const level = config().get<string>("core.logLevel", "info");
      return {
        path: config().get<string>("core.path", ""),
        logLevel: LOG_LEVELS.has(level) ? level : "info",
      };
    },
    () => vscode.workspace.workspaceFolders?.[0]?.uri.fsPath,
    () => sessions?.hasSessions() ?? false,
  );
  activeCore = core;
  sessions = new Sessions(context.workspaceState, core);
  const results = new ResultsPanel(context.extensionUri, core, pageSize);
  const runner = new QueryRunner(core, sessions, results, output);
  const liveSessions = sessions;

  context.subscriptions.push(
    output,
    results,
    vscode.window.registerWebviewViewProvider(RESULTS_VIEW_ID, results),
    core.onDidLoseState(() => {
      void runner.offerReconnect(liveSessions.invalidateAll());
    }),
    vscode.commands.registerCommand("dbclient.openSqlite", (args?: OpenSqliteArgs) =>
      runner.openSqlite(isOpenArgs(args) ? args : undefined),
    ),
    vscode.commands.registerCommand("dbclient.runStatement", () => runner.runStatement()),
    vscode.commands.registerCommand("dbclient.cancelQuery", () => runner.cancelQuery()),
    vscode.commands.registerCommand("dbclient.restartCore", async () => {
      try {
        await core.restart();
        void vscode.window.setStatusBarMessage("Quarry core restarted", 3000);
      } catch (err) {
        void vscode.window.showErrorMessage(
          `Restarting the core failed: ${err instanceof Error ? err.message : String(err)}`,
        );
      }
    }),
  );

  if (context.extensionMode === vscode.ExtensionMode.Test) {
    return { corePid: () => core.pid, results: () => results.snapshot };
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
