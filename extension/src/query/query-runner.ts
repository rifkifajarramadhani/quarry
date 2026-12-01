import * as vscode from "vscode";
import {
  type Profile,
  profileDescription,
  type SqliteProfile,
} from "../connections/connection-store";
import type { Sessions } from "../connections/sessions";
import type { CoreClient } from "../core/core-client";
import { toCoreError } from "../core/core-error";
import { type ExecuteResult, Methods } from "../protocol/generated";
import type { ResultsPanel } from "../results/results-panel";
import { buildExecuteParams, statementPreview } from "./execute-params";
import type { HistoryEntry, HistoryStore } from "./history-store";

export const RUN_LENS_COMMAND = "dbclient.runCodeLens";

export interface OpenSqliteArgs {
  path: string;
  createIfMissing?: boolean;
}

const SQLITE_FILTERS = {
  "SQLite databases": ["db", "sqlite", "sqlite3", "db3"],
  "All files": ["*"],
};

/** Commands that connect editors to SQLite files and run statements. */
export class QueryRunner implements vscode.Disposable {
  private readonly recording = new Map<string, Omit<HistoryEntry, "elapsedMs" | "rowCount">>();
  private readonly subscriptions: vscode.Disposable;
  constructor(
    private readonly core: CoreClient,
    private readonly sessions: Sessions,
    private readonly results: ResultsPanel,
    private readonly output: vscode.LogOutputChannel,
    private readonly history: HistoryStore,
  ) {
    this.subscriptions = vscode.Disposable.from(
      core.onQueryEvent((event) => {
        const { queryId } = event;
        if (event.kind !== "finished" && event.kind !== "failed") {
          return;
        }
        const entry = this.recording.get(queryId);
        this.recording.delete(queryId);
        if (entry) {
          void history
            .append({
              ...entry,
              elapsedMs: event.elapsedMs,
              rowCount: event.kind === "finished" ? event.rowCount : 0,
            })
            .catch(() => output.warn("Could not write query history."));
        }
      }),
      core.onDidLoseState(() => this.recording.clear()),
    );
  }

  dispose(): void {
    this.subscriptions.dispose();
  }

  async openHistory(): Promise<void> {
    try {
      const entry = await this.history.choose();
      if (!entry) {
        return;
      }
      const document = await vscode.workspace.openTextDocument({
        language: "sql",
        content: entry.sql,
      });
      if (this.sessions.profile(entry.profileId)) {
        await this.sessions.bind(document.uri, entry.profileId);
      }
      await vscode.window.showTextDocument(document);
    } catch {
      void vscode.window.showErrorMessage("Could not open query history.");
    }
  }

  /**
   * `DB Client: Open SQLite Database…`. Accepts `{ path, createIfMissing }`
   * when called programmatically; otherwise shows a file picker.
   */
  async openSqlite(
    args?: OpenSqliteArgs,
    document = vscode.window.activeTextEditor?.document,
  ): Promise<SqliteProfile | undefined> {
    let path = args?.path;
    if (path === undefined) {
      const picked = await vscode.window.showOpenDialog({
        canSelectMany: false,
        openLabel: "Open Database",
        filters: SQLITE_FILTERS,
      });
      path = picked?.[0]?.fsPath;
    }
    if (path === undefined) {
      return undefined;
    }
    const profile = await this.sessions.saveSqliteProfile(path);
    try {
      await this.sessions.session(profile, { createIfMissing: args?.createIfMissing === true });
    } catch (err) {
      void vscode.window.showErrorMessage(
        `Could not open ${profile.label}: ${toCoreError(err).message}`,
      );
      return undefined;
    }
    if (document?.languageId === "sql") {
      await this.sessions.bind(document.uri, profile.id);
    }
    void vscode.window.setStatusBarMessage(`Connected to ${profile.label}`, 4000);
    return profile;
  }

  /** `DB Client: Run Statement / Selection` (Ctrl+Enter). */
  async runStatement(cursorOffset?: number): Promise<void> {
    const editor = vscode.window.activeTextEditor;
    if (!editor) {
      void vscode.window.showInformationMessage("Open a SQL editor to run a statement.");
      return;
    }
    const document = editor.document;
    const version = document.version;
    const selection = editor.selection;
    const text = document.getText();
    const editorState = {
      text,
      selectionStart: cursorOffset ?? document.offsetAt(selection.start),
      selectionEnd: cursorOffset ?? document.offsetAt(selection.end),
      cursor: cursorOffset ?? document.offsetAt(selection.active),
    };
    const profile = await this.profileFor(document);
    if (!profile) {
      return;
    }

    let sessionId: string;
    try {
      sessionId = await this.sessions.session(profile);
    } catch (err) {
      const error = toCoreError(err);
      this.results.showFailure(profile.label, {
        code: error.code,
        message: `Could not connect to ${profile.label}: ${error.message}`,
        position: null,
      });
      await this.results.reveal();
      return;
    }

    const params = buildExecuteParams(sessionId, editorState);
    const timestamp = new Date().toISOString();
    try {
      const accepted = await this.core.request<ExecuteResult>(Methods.execute, params);
      const executedSql =
        params.cursorOffset === undefined
          ? params.sql
          : params.sql.slice(accepted.statementRange.start, accepted.statementRange.end);
      const statement = statementPreview(executedSql);
      this.recording.set(accepted.queryId, {
        timestamp,
        profileId: profile.id,
        profileLabel: profile.label,
        sql: executedSql,
      });
      this.results.beginQuery(accepted.queryId, statement);
      if (document.version === version) {
        this.highlight(editor, params.cursorOffset === undefined, accepted);
      }
    } catch (err) {
      const error = toCoreError(err);
      if (error.code === "SESSION_LOST") {
        // Never retry automatically: the user decides whether to run again.
        this.sessions.forget(sessionId);
        error.message = `${error.message}. Run the statement again to reconnect.`;
      }
      this.results.showFailure(statementPreview(params.sql), {
        code: error.code,
        message: error.message,
        position: error.position,
      });
    }
    await this.results.reveal();
  }

  async cancelQuery(): Promise<void> {
    const queryId = this.results.runningQueryId;
    if (queryId === undefined) {
      void vscode.window.showInformationMessage("No query is running.");
      return;
    }
    await this.results.cancel(queryId);
  }

  /** Offers to reconnect profiles whose sessions died with the core. */
  async offerReconnect(lost: Profile[]): Promise<void> {
    if (lost.length === 0) {
      return;
    }
    const names = lost.map((p) => p.label).join(", ");
    const choice = await vscode.window.showWarningMessage(
      `The Quarry core restarted and closed ${lost.length === 1 ? "a session" : `${lost.length} sessions`} (${names}). Nothing was re-run.`,
      "Reconnect",
    );
    if (choice !== "Reconnect") {
      return;
    }
    for (const profile of lost) {
      try {
        await this.sessions.session(profile);
      } catch (err) {
        this.output.error(`Reconnecting ${profile.label} failed: ${toCoreError(err).message}`);
        void vscode.window.showErrorMessage(`Could not reconnect ${profile.label}.`);
      }
    }
  }

  private async profileFor(document: vscode.TextDocument): Promise<Profile | undefined> {
    const bound = this.sessions.boundProfile(document.uri);
    if (bound) {
      return bound;
    }
    const openItem = { label: "$(database) Open SQLite Database…", profile: undefined };
    const items = [
      ...this.sessions
        .profiles()
        .map((p) => ({ label: p.label, description: profileDescription(p), profile: p })),
      openItem,
    ];
    const picked = await vscode.window.showQuickPick(items, {
      placeHolder: "Choose a database for this editor",
    });
    if (!picked) {
      return undefined;
    }
    if (!picked.profile) {
      return this.openSqlite(undefined, document);
    }
    await this.sessions.bind(document.uri, picked.profile.id);
    return picked.profile;
  }

  /** Briefly selects the statement that ran when the cursor chose it. */
  private highlight(editor: vscode.TextEditor, verbatim: boolean, accepted: ExecuteResult): void {
    if (verbatim || editor.document.isClosed) {
      return;
    }
    const range = new vscode.Range(
      editor.document.positionAt(accepted.statementRange.start),
      editor.document.positionAt(accepted.statementRange.end),
    );
    const decoration = vscode.window.createTextEditorDecorationType({
      backgroundColor: new vscode.ThemeColor("editor.rangeHighlightBackground"),
    });
    editor.setDecorations(decoration, [range]);
    setTimeout(() => decoration.dispose(), 600);
  }
}
