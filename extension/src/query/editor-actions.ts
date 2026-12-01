import * as vscode from "vscode";
import type { Sessions } from "../connections/sessions";
import type { CoreClient } from "../core/core-client";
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
    if (running) {
      const elapsed = Math.max(0, Math.floor((Date.now() - startedAt) / 1000));
      item.text = `$(sync~spin) ${profile?.label ?? "Quarry"} · ${elapsed}s`;
      item.tooltip = "Cancel the running query";
      item.command = "dbclient.cancelQuery";
      item.show();
    } else if (profile) {
      item.text = `$(database) ${profile.label}`;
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
