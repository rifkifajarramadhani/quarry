import * as vscode from "vscode";
import { environmentColors } from "../connections/connection-store";
import type { Sessions } from "../connections/sessions";
import type { CoreClient } from "../core/core-client";
import { toCoreError } from "../core/core-error";
import { Methods, type SplitParams, type TextRange } from "../protocol/generated";
import type { ResultsPanel } from "../results/results-panel";
import { type QueryRunner, RUN_LENS_COMMAND } from "./query-runner";

const MAX_CODELENS_BYTES = 1024 * 1024;
const MAX_LENS_CACHE = 32;

export function statementLenses(core: CoreClient, sessions: Sessions): vscode.Disposable {
  const cache = new Map<string, TextRange[]>();
  return vscode.languages.registerCodeLensProvider(
    { language: "sql" },
    {
      onDidChangeCodeLenses: sessions.onDidBind,
      async provideCodeLenses(document, token) {
        const bound = sessions.boundProfile(document.uri);
        // Preserve lazy sidecar startup: do not spawn `dbcored` merely because
        // an unbound `.sql` file is opened in the editor.
        if (!bound && !core.isRunning) {
          return [];
        }
        const text = document.getText();
        if (text.length === 0 || text.length > MAX_CODELENS_BYTES) {
          return [];
        }
        const version = document.version;
        const driver = bound?.driver ?? "sqlite";
        const key = `${document.uri.toString()}:${version}:${driver}`;
        let spans = cache.get(key);
        if (!spans) {
          const params: SplitParams = { driver, sql: text };
          try {
            spans = await core.request<TextRange[]>(Methods.split, params, token);
          } catch {
            return [];
          }
          if (token.isCancellationRequested || version !== document.version) {
            return [];
          }
          if (cache.size >= MAX_LENS_CACHE) {
            const oldest = cache.keys().next().value;
            if (oldest !== undefined) {
              cache.delete(oldest);
            }
          }
          cache.set(key, spans);
        }
        return spans.map(({ start }) => {
          const position = document.positionAt(start);
          return new vscode.CodeLens(new vscode.Range(position, position), {
            command: RUN_LENS_COMMAND,
            title: "$(play) Run",
            arguments: [document.uri.toString(), version, start],
          });
        });
      },
    },
  );
}

export function queryStatus(
  sessions: Sessions,
  results: ResultsPanel,
  runner: QueryRunner,
): vscode.Disposable {
  const item = vscode.window.createStatusBarItem(
    "dbclient.queryStatus",
    vscode.StatusBarAlignment.Left,
    10,
  );
  item.name = "Quarry connection and query";
  const begin = vscode.window.createStatusBarItem(
    "dbclient.beginTransaction",
    vscode.StatusBarAlignment.Left,
    9,
  );
  const commit = vscode.window.createStatusBarItem(
    "dbclient.commitTransaction",
    vscode.StatusBarAlignment.Left,
    8,
  );
  const rollback = vscode.window.createStatusBarItem(
    "dbclient.rollbackTransaction",
    vscode.StatusBarAlignment.Left,
    7,
  );
  begin.text = "$(play) Begin";
  begin.tooltip = "Begin a manual transaction";
  begin.command = "dbclient.beginTransaction";
  commit.text = "$(warning) Commit";
  commit.tooltip = "Commit the open transaction";
  const transactionWarning = vscode.window.createStatusBarItem(
    "dbclient.transactionWarning",
    vscode.StatusBarAlignment.Left,
    9,
  );
  transactionWarning.backgroundColor = new vscode.ThemeColor("statusBarItem.warningBackground");
  transactionWarning.tooltip = "Switch to the connection's SQL editor to commit or roll back.";
  commit.command = "dbclient.commitTransaction";
  rollback.text = "$(discard) Rollback";
  rollback.tooltip = "Roll back the open transaction";
  rollback.command = "dbclient.rollbackTransaction";
  let running: string | undefined;
  let startedAt = 0;
  let timer: ReturnType<typeof setInterval> | undefined;
  const refresh = () => {
    const editor = vscode.window.activeTextEditor;
    const id = results.runningQueryId;
    if (id !== running) {
      clearInterval(timer);
      timer = undefined;
      running = id;
      startedAt = Date.now();
      if (running) {
        timer = setInterval(refresh, 1000);
      }
    }
    const profile = editor && sessions.boundProfile(editor.document.uri);
    const environment = profile?.environment ?? "dev";
    item.color = profile ? new vscode.ThemeColor(environmentColors[environment]) : undefined;
    const open = profile && sessions.hasOpenTransaction(profile.id);
    const total = sessions.openTransactionCount;
    if (total) {
      transactionWarning.text = `$(warning) ${total === 1 ? "Transaction open" : `${total} transactions open`}`;
      transactionWarning.show();
    } else {
      transactionWarning.hide();
    }
    if (open) {
      begin.hide();
      commit.show();
      rollback.show();
    } else {
      commit.hide();
      rollback.hide();
      if (profile) {
        begin.show();
      } else {
        begin.hide();
      }
    }
    if (running) {
      const elapsed = Math.max(0, Math.floor((Date.now() - startedAt) / 1000));
      item.text = `$(sync~spin) ${profile?.label ?? "Quarry"} · ${elapsed}s`;
      item.tooltip = "Cancel the running query";
      item.command = "dbclient.cancelQuery";
      item.show();
    } else if (profile) {
      item.text = `$(database) ${profile.label} · ${environment}${profile.readOnly ? " · read only" : ""}`;
      item.tooltip = "Active Quarry connection (click to switch)";
      item.command = "dbclient.selectConnection";
      item.show();
    } else if (editor?.document.languageId === "sql") {
      item.text = "$(plug) Select Connection";
      item.tooltip = "Choose a Quarry connection for this SQL editor";
      item.command = "dbclient.selectConnection";
      item.show();
    } else {
      item.hide();
    }
  };
  refresh();
  return vscode.Disposable.from(
    item,
    begin,
    transactionWarning,
    commit,
    rollback,
    ...(["begin", "commit", "rollback"] as const).map((action) =>
      vscode.commands.registerCommand(`dbclient.${action}Transaction`, async () => {
        const document = vscode.window.activeTextEditor?.document;
        const profile = document && sessions.boundProfile(document.uri);
        if (profile) {
          try {
            await sessions.changeTransaction(profile, action);
          } catch (error) {
            void vscode.window.showErrorMessage(toCoreError(error).message);
          }
        }
      }),
    ),
    vscode.window.onDidChangeActiveTextEditor(refresh),
    sessions.onDidBind(refresh),
    results.onDidChangeQuery(refresh),
    vscode.commands.registerCommand(
      RUN_LENS_COMMAND,
      (uri: unknown, version: unknown, offset: unknown) => {
        if (
          typeof uri !== "string" ||
          typeof offset !== "number" ||
          !Number.isSafeInteger(offset) ||
          offset < 0
        ) {
          return undefined;
        }
        const editor =
          vscode.window.activeTextEditor?.document.uri.toString() === uri
            ? vscode.window.activeTextEditor
            : vscode.window.visibleTextEditors.find(
                (candidate) => candidate.document.uri.toString() === uri,
              );
        if (editor && editor.document.version === version) {
          return runner.runStatement(offset, editor);
        }
        return undefined;
      },
    ),
    { dispose: () => clearInterval(timer) },
  );
}
