import * as vscode from "vscode";
import type { CoreClient } from "../core/core-client";
import { toCoreError } from "../core/core-error";
import {
  type CancelParams,
  type DisposeResultParams,
  type ExportFormat,
  type ExportParams,
  type ExportResult,
  type FetchCellResult,
  type FetchRowsParams,
  type FetchRowsResult,
  MAX_PAGE_LIMIT,
  Methods,
  type QueryEventParams,
} from "../protocol/generated";
import {
  type HostToWebview,
  parseWebviewToHost,
  type QueryViewState,
  type WebviewToHost,
} from "../shared/webview-messages";
import { buildWebviewHtml, createNonce } from "./webview-html";

export const RESULTS_VIEW_ID = "dbclient.results";

/**
 * Hosts the results webview and relays row pages between it and the core.
 * The webview never talks to the core directly.
 *
 * Phase 0 shows one query at a time; starting a query disposes the previous
 * result so the core frees its rows.
 */
export class ResultsPanel implements vscode.WebviewViewProvider, vscode.Disposable {
  private view: vscode.WebviewView | undefined;
  private state: QueryViewState | null = null;
  private readonly queryChanged = new vscode.EventEmitter<void>();
  readonly onDidChangeQuery = this.queryChanged.event;
  private selectedResult: string | undefined;
  private viewListeners: vscode.Disposable | undefined;
  private readonly disposables: vscode.Disposable[] = [];

  constructor(
    private readonly extensionUri: vscode.Uri,
    private readonly core: CoreClient,
    private readonly pageSize: () => number,
  ) {
    this.disposables.push(
      core.onQueryEvent((event) => this.onQueryEvent(event)),
      core.onDidLoseState(() => this.onCoreLost()),
    );
  }

  get runningQueryId(): string | undefined {
    return this.state?.status === "running" ? this.state.queryId : undefined;
  }

  resolveWebviewView(view: vscode.WebviewView): void {
    this.viewListeners?.dispose();
    this.view = view;
    const assets = vscode.Uri.joinPath(this.extensionUri, "dist", "webview");
    view.webview.options = { enableScripts: true, localResourceRoots: [assets] };
    view.webview.html = buildWebviewHtml({
      cspSource: view.webview.cspSource,
      nonce: createNonce(),
      scriptUri: view.webview.asWebviewUri(vscode.Uri.joinPath(assets, "grid.js")).toString(),
      styleUri: view.webview.asWebviewUri(vscode.Uri.joinPath(assets, "grid.css")).toString(),
    });
    this.viewListeners = vscode.Disposable.from(
      view.webview.onDidReceiveMessage((raw: unknown) => {
        const message = parseWebviewToHost(raw);
        if (message) {
          void this.onWebviewMessage(view, message);
        }
      }),
      view.onDidDispose(() => {
        this.view = undefined;
        this.viewListeners?.dispose();
        this.viewListeners = undefined;
      }),
    );
  }

  /** Shows the panel without taking focus from the editor. */
  async reveal(): Promise<void> {
    if (this.view) {
      this.view.show(true);
      return;
    }
    await vscode.commands.executeCommand(`${RESULTS_VIEW_ID}.focus`);
    await vscode.commands.executeCommand("workbench.action.focusActiveEditorGroup");
  }

  /** Starts tracking a new query and frees the previous result. */
  beginQuery(queryId: string, statement: string): void {
    this.disposeCurrentResult();
    this.state = {
      queryId,
      results: [],
      messages: [],
      status: "running",
      statement,
      resultId: null,
      columns: [],
      rowCount: 0,
      rowsAffected: null,
      elapsedMs: 0,
      truncated: false,
      error: null,
      pageSize: this.pageSize(),
    };
    this.pushState();
  }

  /** Shows a failure that happened before the core accepted the query. */
  showFailure(statement: string, code: QueryViewState["error"], queryId = "local"): void {
    this.disposeCurrentResult();
    this.state = {
      queryId,
      status: "failed",
      statement,
      resultId: null,
      columns: [],
      rowCount: 0,
      rowsAffected: null,
      elapsedMs: 0,
      truncated: false,
      error: code,
      pageSize: this.pageSize(),
    };
    this.pushState();
  }

  dispose(): void {
    this.disposeCurrentResult();
    this.queryChanged.dispose();
    this.viewListeners?.dispose();
    for (const d of this.disposables) {
      d.dispose();
    }
  }

  private onQueryEvent(event: QueryEventParams): void {
    const state = this.state;
    if (!state || state.queryId !== event.queryId) {
      if ((event.kind === "finished" || event.kind === "statementDone") && event.resultId) {
        this.disposeResult(event.resultId);
      }
      return;
    }
    switch (event.kind) {
      case "columns":
        state.results?.push({
          resultId: event.resultId,
          statementIndex: event.statementIndex ?? 0,
          columns: event.columns,
          rowCount: 0,
          complete: false,
          truncated: false,
        });
        state.resultId = event.resultId;
        state.columns = event.columns;
        break;
      case "progress": {
        const result = state.results?.find((tab) => tab.resultId === event.resultId);
        if (result) {
          result.rowCount = event.rowCount;
        }
        state.rowCount = event.rowCount;
        state.elapsedMs = event.elapsedMs;
        break;
      }
      case "notice":
        this.appendMessage(`Statement ${event.statementIndex + 1} · ${event.notice.message}`);
        break;
      case "statementDone": {
        const result = state.results?.find((tab) => tab.statementIndex === event.statementIndex);
        if (result && event.error) {
          state.results = state.results?.filter((tab) => tab !== result) ?? [];
          if (this.selectedResult === result.resultId) {
            this.selectedResult = undefined;
          }
          state.resultId = state.results.at(-1)?.resultId ?? null;
        } else if (result) {
          result.rowCount = event.rowCount;
          result.complete = true;
          result.truncated = event.truncated;
        }
        const count =
          event.rowsAffected === null
            ? `${event.rowCount.toLocaleString()} rows`
            : `${event.rowsAffected.toLocaleString()} rows affected`;
        this.appendMessage(
          `Statement ${event.statementIndex + 1} · ${event.error?.message ?? count} · ${event.elapsedMs} ms`,
        );
        break;
      }
      case "finished": {
        state.status = "finished";
        state.resultId = event.resultId;
        state.rowCount = event.rowCount;
        state.rowsAffected = event.rowsAffected;
        state.elapsedMs = event.elapsedMs;
        state.truncated = event.truncated;
        const result = state.results?.find((tab) => tab.resultId === event.resultId);
        if (result && !result.complete) {
          result.rowCount = event.rowCount;
          result.complete = true;
          result.truncated = event.truncated;
        }
        break;
      }
      case "failed":
        state.status = "failed";
        state.elapsedMs = event.elapsedMs;
        state.error = event.error;
        break;
    }
    this.pushState();
  }

  private onCoreLost(): void {
    if (this.state) {
      this.state = {
        ...this.state,
        status: "lost",
        results: [],
        resultId: null,
        error: {
          code: "SESSION_LOST",
          message:
            "The core restarted, so this result was discarded. Run the query again to see it.",
          position: null,
        },
      };
      this.pushState();
    }
  }

  private async onWebviewMessage(view: vscode.WebviewView, message: WebviewToHost): Promise<void> {
    if (this.view !== view) {
      return;
    }
    switch (message.type) {
      case "ready":
        this.pushState();
        return;
      case "cancel":
        if (this.runningQueryId === message.queryId) {
          await this.cancel(message.queryId);
        }
        return;
      case "selectResult":
        if (this.hasResult(message.resultId)) {
          this.selectedResult = message.resultId;
        }
        return;
      case "inspect":
        if (this.hasResult(message.resultId)) {
          await this.inspect(message);
        }
        return;
      case "fetchRows":
        await this.fetchRows(view, message);
        return;
    }
  }

  private async inspect({
    resultId,
    row,
    column,
  }: Extract<WebviewToHost, { type: "inspect" }>): Promise<void> {
    try {
      const { cell } = await this.core.request<FetchCellResult>(Methods.fetchCell, {
        resultId,
        row,
        column,
      });
      if (!this.hasResult(resultId)) {
        return;
      }
      let content = cell.text ?? "NULL";
      let language = "plaintext";
      if (!cell.binary && !cell.truncated && /^[\s]*[{[]/.test(content)) {
        try {
          JSON.parse(content);
          language = "json";
        } catch {
          // A string can start with a bracket without being JSON.
        }
      }
      if (cell.truncated) {
        content += "\n…";
      }
      const document = await vscode.workspace.openTextDocument({ content, language });
      await vscode.window.showTextDocument(document, {
        preview: true,
        viewColumn: vscode.ViewColumn.Beside,
      });
    } catch (error) {
      void vscode.window.showErrorMessage(
        `Could not inspect the cell: ${toCoreError(error).message}`,
      );
    }
  }

  async exportResult(): Promise<void> {
    const state = this.state;
    const resultId = this.selectedResult ?? state?.resultId;
    const tab = state?.results?.find((result) => result.resultId === resultId);
    if (!resultId || !(tab?.complete ?? state?.status === "finished")) {
      void vscode.window.showInformationMessage(
        "Run a query and wait for its result before exporting.",
      );
      return;
    }
    const formats: { label: string; format: ExportFormat }[] = [
      { label: "CSV", format: "csv" },
      { label: "JSON", format: "json" },
      { label: "SQLite INSERT statements", format: "sql" },
    ];
    const selected = await vscode.window.showQuickPick(formats, { placeHolder: "Export format" });
    if (!selected) {
      return;
    }
    const target = await vscode.window.showSaveDialog({
      filters: { [selected.label]: [selected.format] },
    });
    if (!target) {
      return;
    }
    const params: ExportParams = {
      resultId,
      targetPath: target.fsPath,
      format: selected.format,
    };
    try {
      const result = await this.core.request<ExportResult>(Methods.export, params);
      void vscode.window.showInformationMessage(
        `Exported ${result.rowsWritten.toLocaleString()} rows.`,
      );
    } catch (error) {
      void vscode.window.showErrorMessage(`Export failed: ${toCoreError(error).message}`);
    }
  }

  async cancel(queryId: string): Promise<void> {
    try {
      const params: CancelParams = { queryId };
      await this.core.request(Methods.cancel, params);
    } catch (err) {
      void vscode.window.showErrorMessage(`Cancel failed: ${toCoreError(err).message}`);
    }
  }

  private async fetchRows(
    view: vscode.WebviewView,
    message: Extract<WebviewToHost, { type: "fetchRows" }>,
  ): Promise<void> {
    // Only serve the result on screen, within the page limit.
    if (!this.hasResult(message.resultId)) {
      this.post({
        type: "rowsError",
        requestId: message.requestId,
        message: "That result is gone.",
      });
      return;
    }
    const params: FetchRowsParams = {
      resultId: message.resultId,
      offset: message.offset,
      limit: Math.min(message.limit, MAX_PAGE_LIMIT),
      structuredPreviews: true,
    };
    try {
      const page = await this.core.request<FetchRowsResult>(Methods.fetchRows, params);
      if (this.view !== view || !this.hasResult(message.resultId)) {
        return;
      }
      this.post({
        type: "rows",
        requestId: message.requestId,
        resultId: message.resultId,
        offset: message.offset,
        rows: page.rows,
        totalKnown: page.totalKnown,
        complete: page.complete,
      });
    } catch (err) {
      if (this.view === view && this.hasResult(message.resultId)) {
        this.post({
          type: "rowsError",
          requestId: message.requestId,
          message: toCoreError(err).message,
        });
      }
    }
  }

  private appendMessage(message: string): void {
    const messages = this.state?.messages;
    if (messages) {
      messages.push(message);
      if (messages.length > 1000) {
        messages.shift();
      }
    }
  }

  private hasResult(resultId: string): boolean {
    return this.state?.results?.some((tab) => tab.resultId === resultId) === true;
  }

  private disposeCurrentResult(): void {
    for (const tab of this.state?.results ?? []) {
      if (tab.complete) {
        this.disposeResult(tab.resultId);
      }
    }
    this.selectedResult = undefined;
  }

  private disposeResult(resultId: string): void {
    const params: DisposeResultParams = { resultId };
    this.core.notify(Methods.disposeResult, params);
  }

  private pushState(): void {
    this.queryChanged.fire();
    this.post({ type: "query", state: this.state });
  }

  private post(message: HostToWebview): void {
    void this.view?.webview.postMessage(message);
  }
}
