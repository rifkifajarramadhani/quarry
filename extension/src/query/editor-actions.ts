import * as vscode from "vscode";
import type { Sessions } from "../connections/sessions";
import type { CoreClient } from "../core/core-client";
import { Methods, type SplitParams, type TextRange } from "../protocol/generated";
import type { ResultsPanel } from "../results/results-panel";
import { type QueryRunner, RUN_LENS_COMMAND } from "./query-runner";

export function statementLenses(core: CoreClient, sessions: Sessions): vscode.Disposable {
  return vscode.languages.registerCodeLensProvider(
    { language: "sql" },
    {
      onDidChangeCodeLenses: sessions.onDidBind,
      async provideCodeLenses(document, token) {
        const version = document.version;
        const driver = sessions.boundProfile(document.uri)?.driver ?? "sqlite";
        const params: SplitParams = { driver, sql: document.getText() };
        try {
          const spans = await core.request<TextRange[]>(Methods.split, params, token);
          if (token.isCancellationRequested || version !== document.version) {
            return [];
          }
          return spans.map(({ start }) => {
            const position = document.positionAt(start);
            return new vscode.CodeLens(new vscode.Range(position, position), {
              command: RUN_LENS_COMMAND,
              title: "$(play) Run",
              arguments: [document.uri.toString(), version, start],
            });
          });
        } catch {
          return [];
        }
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
  let running: string | undefined;
  let startedAt = 0;
  let timer: ReturnType<typeof setInterval> | undefined;
  const refresh = () => {
    const editor = vscode.window.activeTextEditor;
    const profile = editor && sessions.boundProfile(editor.document.uri);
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
    if (running) {
      const elapsed = Math.max(0, Math.floor((Date.now() - startedAt) / 1000));
      item.text = `$(sync~spin) Quarry · ${elapsed}s`;
      item.tooltip = "Cancel the running query";
      item.command = "dbclient.cancelQuery";
      item.show();
    } else if (profile) {
      item.text = `$(database) ${profile.label}`;
      item.tooltip = "Active Quarry connection";
      item.command = undefined;
      item.show();
    } else {
      item.hide();
    }
  };
  refresh();
  return vscode.Disposable.from(
    item,
    vscode.window.onDidChangeActiveTextEditor(refresh),
    sessions.onDidBind(refresh),
    results.onDidChangeQuery(refresh),
    vscode.commands.registerCommand(
      RUN_LENS_COMMAND,
      (uri: unknown, version: unknown, offset: unknown) => {
        const document = vscode.window.activeTextEditor?.document;
        if (
          document &&
          document.uri.toString() === uri &&
          document.version === version &&
          typeof offset === "number" &&
          Number.isSafeInteger(offset) &&
          offset >= 0
        ) {
          return runner.runStatement(offset);
        }
        return undefined;
      },
    ),
    { dispose: () => clearInterval(timer) },
  );
}
