import * as vscode from "vscode";
import type { CoreClient } from "../core/core-client";
import { toCoreError } from "../core/core-error";
import {
  type CancelParams,
  type DisposeResultParams,
  type ExportFormat,
  type ExportParams,
  type ExportResult,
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
    this.viewListeners?.dispose();
    for (const d of this.disposables) {
      d.dispose();
    }
  }

  private onQueryEvent(event: QueryEventParams): void {
    const state = this.state;
    if (!state || state.queryId !== event.queryId) {
      // A result for a query nobody shows anymore: free it right away.
      if (event.kind === "finished" && event.resultId) {
        this.core.notify(Methods.disposeResult, { resultId: event.resultId });
      }
      return;
    }
    switch (event.kind) {
      case "started":
        break;
      case "columns":
        state.resultId = event.resultId;
        state.columns = event.columns;
        break;
      case "progress":
        state.rowCount = event.rowCount;
        state.elapsedMs = event.elapsedMs;
        break;
      case "finished":
        state.status = "finished";
        state.resultId = event.resultId;
        state.rowCount = event.rowCount;
        state.rowsAffected = event.rowsAffected;
        state.elapsedMs = event.elapsedMs;
        state.truncated = event.truncated;
        break;
      case "failed":
        state.status = "failed";
        state.resultId = null;
        state.elapsedMs = event.elapsedMs;
        state.error = {
          code: event.error.code,
          message: event.error.message,
          position: event.error.position,
        };
        break;
    }
    this.pushState();
  }

  private onCoreLost(): void {
    if (this.state) {
      this.state = {
        ...this.state,
        status: "lost",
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
      case "fetchRows":
        await this.fetchRows(view, message);
        return;
    }
  }

  async exportResult(): Promise<void> {
    const state = this.state;
    if (!state?.resultId || state.status !== "finished") {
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
      resultId: state.resultId,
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
    if (message.resultId !== this.state?.resultId) {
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
      if (this.view !== view || message.resultId !== this.state?.resultId) {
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
      if (this.view === view && message.resultId === this.state?.resultId) {
        this.post({
          type: "rowsError",
          requestId: message.requestId,
          message: toCoreError(err).message,
        });
      }
    }
  }

  private disposeCurrentResult(): void {
    const resultId = this.state?.resultId;
    if (resultId) {
      const params: DisposeResultParams = { resultId };
      this.core.notify(Methods.disposeResult, params);
    }
  }

  private pushState(): void {
    this.post({ type: "query", state: this.state });
  }

  private post(message: HostToWebview): void {
    void this.view?.webview.postMessage(message);
  }
}
