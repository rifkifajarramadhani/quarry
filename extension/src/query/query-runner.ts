import * as vscode from "vscode";
import {
  type Profile,
  profileDescription,
  type SqliteProfile,
} from "../connections/connection-store";
import type { Sessions } from "../connections/sessions";
import type { CoreClient } from "../core/core-client";
import { CoreError, toCoreError } from "../core/core-error";
import { resolveCoreHostPath } from "../core/host-path";
import { type ExecuteParams, type ExecuteResult, Methods } from "../protocol/generated";
import type { ResultsPanel } from "../results/results-panel";
import { type ConfirmWarning, confirmWarning } from "../shared/confirm-warning";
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

/** Commands that connect editors to databases and run statements. */
export class QueryRunner implements vscode.Disposable {
  private readonly recording = new Map<
    string,
    Omit<HistoryEntry, "elapsedMs" | "rowCount" | "status">
  >();
  private readonly earlyOutcomes = new Map<
    string,
    { elapsedMs: number; rowCount: number; status: "success" | "error" }
  >();
  private readonly timers = new Set<ReturnType<typeof setTimeout>>();
  private readonly subscriptions: vscode.Disposable;
  constructor(
    private readonly core: CoreClient,
    private readonly sessions: Sessions,
    private readonly results: ResultsPanel,
    private readonly output: vscode.LogOutputChannel,
    private readonly history: HistoryStore,
    private readonly confirm: ConfirmWarning = confirmWarning,
  ) {
    this.subscriptions = vscode.Disposable.from(
      core.onQueryEvent((event) => {
        const { queryId } = event;
        if (event.kind !== "finished" && event.kind !== "failed") {
          return;
        }
        const outcome: { elapsedMs: number; rowCount: number; status: "success" | "error" } = {
          elapsedMs: event.elapsedMs,
          rowCount: event.kind === "finished" ? event.rowCount : 0,
          status: event.kind === "finished" ? "success" : "error",
        };
        const entry = this.recording.get(queryId);
        this.recording.delete(queryId);
        if (entry) {
          this.recordHistory(entry, outcome);
        } else {
          if (this.earlyOutcomes.size >= 32) {
            const oldest = this.earlyOutcomes.keys().next().value;
            if (oldest !== undefined) {
              this.earlyOutcomes.delete(oldest);
            }
          }
          this.earlyOutcomes.set(queryId, outcome);
        }
      }),
      core.onDidLoseState(() => {
        this.recording.clear();
        this.earlyOutcomes.clear();
      }),
    );
  }

  dispose(): void {
    for (const timer of this.timers) {
      clearTimeout(timer);
    }
    this.timers.clear();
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

  async openQuery(profile: Profile, previewSql?: string): Promise<void> {
    const document = await vscode.workspace.openTextDocument({
      language: "sql",
      content: previewSql ?? "",
    });
    await this.sessions.bind(document.uri, profile.id);
    const editor = await vscode.window.showTextDocument(document, { preview: false });
    if (previewSql !== undefined) {
      await this.executeEditor(
        editor,
        { text: previewSql, selectionStart: 0, selectionEnd: previewSql.length, cursor: 0 },
        profile.id,
      );
    }
  }

  async clearHistory(): Promise<void> {
    const choice = await vscode.window.showWarningMessage(
      "Clear all saved Quarry query history?",
      { modal: true },
      "Clear History",
    );
    if (choice !== "Clear History") {
      return;
    }
    await this.history.clear();
    void vscode.window.setStatusBarMessage("Quarry query history cleared", 3000);
  }

  /** Lets the user bind or switch the active SQL editor's connection. */
  async selectConnection(
    document = vscode.window.activeTextEditor?.document,
  ): Promise<Profile | undefined> {
    if (!document) {
      void vscode.window.showInformationMessage("Open a SQL editor to select a connection.");
      return undefined;
    }
    const profile = await this.pickProfileFor(document);
    if (profile) {
      try {
        await this.sessions.session(profile);
      } catch (error) {
        void vscode.window.showErrorMessage(toCoreError(error).message);
      }
    }
    return profile;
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
      const uri = picked?.[0];
      if (!uri) {
        return undefined;
      }
      const resolved = resolveCoreHostPath(uri, vscode.env.remoteName, "openSqlite");
      if (!resolved.ok) {
        void vscode.window.showErrorMessage(resolved.message);
        return undefined;
      }
      path = resolved.path;
    }
    const existing = this.sessions.profile(`sqlite:${path}`);
    const candidate: SqliteProfile =
      existing?.driver === "sqlite"
        ? existing
        : {
            id: `sqlite:${path}`,
            driver: "sqlite",
            path,
            label: path.split(/[/\\]/).pop() || path,
          };
    try {
      await this.sessions.session(candidate, { createIfMissing: args?.createIfMissing === true });
    } catch (err) {
      void vscode.window.showErrorMessage(
        `Could not open ${candidate.label}: ${toCoreError(err).message}`,
      );
      return undefined;
    }
    const profile =
      existing?.driver === "sqlite" ? existing : await this.sessions.saveSqliteProfile(path);
    if (document?.languageId === "sql") {
      await this.sessions.bind(document.uri, profile.id);
    }
    void vscode.window.setStatusBarMessage(`Connected to ${profile.label}`, 4000);
    return profile;
  }

  /** `DB Client: Run File` — runs every statement in the active editor. */
  async runFile(editor = vscode.window.activeTextEditor): Promise<void> {
    if (!editor) {
      void vscode.window.showInformationMessage("Open a SQL editor to run a file.");
      return;
    }
    const text = editor.document.getText();
    await this.executeEditor(editor, {
      text,
      selectionStart: 0,
      selectionEnd: text.length,
      cursor: 0,
    });
  }

  /** `DB Client: Run Statement / Selection` (Ctrl+Enter). */
  async runStatement(
    cursorOffset?: number,
    editor = vscode.window.activeTextEditor,
  ): Promise<void> {
    if (!editor) {
      void vscode.window.showInformationMessage("Open a SQL editor to run a statement.");
      return;
    }
    const document = editor.document;
    const selection = editor.selection;
    const text = document.getText();
    await this.executeEditor(editor, {
      text,
      selectionStart: cursorOffset ?? document.offsetAt(selection.start),
      selectionEnd: cursorOffset ?? document.offsetAt(selection.end),
      cursor: cursorOffset ?? document.offsetAt(selection.active),
    });
  }

  private async executeEditor(
    editor: vscode.TextEditor,
    editorState: { text: string; selectionStart: number; selectionEnd: number; cursor: number },
    expectedProfileId?: string,
  ): Promise<void> {
    const document = editor.document;
    const version = document.version;
    const profile =
      expectedProfileId === undefined
        ? await this.profileFor(document)
        : this.sessions.boundProfile(document.uri);
    if (!profile) {
      return;
    }
    if (expectedProfileId !== undefined && profile.id !== expectedProfileId) {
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
        sqlstate: error.sqlstate,
      });
      await this.results.reveal();
      return;
    }

    const params = buildExecuteParams(sessionId, editorState);
    const timestamp = new Date().toISOString();
    const onAccepted = (accepted: ExecuteResult) => {
      if (this.sessions.liveSessionId(profile.id) !== sessionId) {
        throw new CoreError(
          "The connection closed. Run the statement again to reconnect.",
          "SESSION_LOST",
        );
      }
      const executedSql =
        params.cursorOffset === undefined
          ? params.sql
          : params.sql.slice(accepted.statementRange.start, accepted.statementRange.end);
      const statement = statementPreview(executedSql);
      const historyEntry = {
        timestamp,
        profileId: profile.id,
        profileLabel: profile.label,
        sql: executedSql,
      };
      const early = this.earlyOutcomes.get(accepted.queryId);
      if (early) {
        this.earlyOutcomes.delete(accepted.queryId);
        this.recordHistory(historyEntry, early);
      } else {
        this.recording.set(accepted.queryId, historyEntry);
      }
      this.results.beginQuery(accepted.queryId, statement, sessionId);
      if (document.version === version) {
        this.highlight(editor, params.cursorOffset === undefined, accepted);
      }
    };
    try {
      if (!(await this.executeWithConfirmation(profile, document.uri, params, onAccepted))) {
        return;
      }
    } catch (err) {
      const error = toCoreError(err);
      if (error.code === "SESSION_LOST") {
        // Never retry automatically: the user decides whether to run again.
        this.sessions.forget(sessionId);
        error.message = `${error.message}. Run the statement again to reconnect.`;
      }
      const previewSource =
        params.cursorOffset === undefined
          ? params.sql
          : params.sql.slice(Math.max(0, params.cursorOffset - 40), params.cursorOffset + 120);
      this.results.showFailure(statementPreview(previewSource), {
        code: error.code,
        message: error.message,
        position: error.position,
        sqlstate: error.sqlstate,
      });
    }
    await this.results.reveal();
  }

  private async executeWithConfirmation(
    profile: Profile,
    uri: vscode.Uri,
    params: ExecuteParams,
    onAccepted: (result: ExecuteResult) => void,
  ): Promise<boolean> {
    const policy = vscode.workspace
      .getConfiguration("dbclient", uri)
      .get<string>("confirmDestructive", "productionOnly");
    const request: ExecuteParams = {
      ...params,
      confirmDestructive:
        policy === "always" || (policy !== "never" && profile.environment === "production"),
    };
    if (request.confirmDestructive) {
      await this.core.requireFeature("querySafety");
    }
    try {
      await this.executeAttempt(request, onAccepted);
    } catch (error) {
      if (toCoreError(error).code !== "CONFIRMATION_REQUIRED") {
        throw error;
      }
      const approved = await this.confirm(
        `Run potentially destructive SQL on ${profile.label} (${profile.environment ?? "dev"})?`,
        "Run SQL",
        "Quarry will run the SQL captured when you invoked the command.",
      );
      if (!approved) {
        return false;
      }
      await this.executeAttempt({ ...request, destructiveConfirmed: true }, onAccepted);
    }
    return true;
  }

  private async executeAttempt(
    request: ExecuteParams,
    onAccepted: (result: ExecuteResult) => void,
  ): Promise<void> {
    this.results.beginExecute();
    try {
      onAccepted(await this.core.request<ExecuteResult>(Methods.execute, request));
    } finally {
      this.results.endExecute();
    }
  }

  private recordHistory(
    entry: Omit<HistoryEntry, "elapsedMs" | "rowCount" | "status">,
    outcome: { elapsedMs: number; rowCount: number; status: "success" | "error" },
  ): void {
    void this.history
      .append({ ...entry, ...outcome })
      .catch(() => this.output.warn("Could not write query history."));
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
  async offerReconnect(lost: Profile[], tunnelClosed = false): Promise<void> {
    if (lost.length === 0) {
      return;
    }
    const names = lost.map((p) => p.label).join(", ");
    const choice = await vscode.window.showWarningMessage(
      tunnelClosed
        ? `The SSH tunnel for ${names} closed.`
        : `The Quarry core restarted and closed ${lost.length === 1 ? "a session" : `${lost.length} sessions`} (${names}). Nothing was re-run.`,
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
    return this.pickProfileFor(document);
  }

  private async pickProfileFor(document: vscode.TextDocument): Promise<Profile | undefined> {
    type PickItem = vscode.QuickPickItem & {
      action: "profile" | "sqlite" | "add";
      profile?: Profile;
    };
    const items: PickItem[] = [
      ...this.sessions.profiles().map((p) => ({
        label: p.label,
        description: profileDescription(p),
        action: "profile" as const,
        profile: p,
      })),
      { label: "$(add) Add Connection…", action: "add" },
      { label: "$(database) Open SQLite Database…", action: "sqlite" },
    ];
    const picked = await vscode.window.showQuickPick(items, {
      placeHolder: "Choose a database for this editor",
    });
    if (!picked) {
      return undefined;
    }
    if (picked.action === "sqlite") {
      return this.openSqlite(undefined, document);
    }
    if (picked.action === "add") {
      const before = new Set(this.sessions.profiles().map((p) => p.id));
      await vscode.commands.executeCommand("dbclient.addConnection");
      const added = this.sessions.profiles().find((p) => !before.has(p.id));
      if (added) {
        await this.sessions.bind(document.uri, added.id);
      }
      return added;
    }
    if (!picked.profile) {
      return undefined;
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
    const timer = setTimeout(() => {
      this.timers.delete(timer);
      decoration.dispose();
    }, 600);
    this.timers.add(timer);
  }
}
