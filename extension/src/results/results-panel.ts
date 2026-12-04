import * as vscode from "vscode";
import type { CoreClient } from "../core/core-client";
import { toCoreError } from "../core/core-error";
import { resolveCoreHostPath } from "../core/host-path";
import type { QueryStartGate } from "../core/query-start-gate";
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

/** Maximum JSON cell length pretty-printed synchronously in the extension host. */
const MAX_PRETTY_JSON_BYTES = 2 * 1024 * 1024;
/** Maximum buffered unknown queryIds while a `db/execute` reply is in flight. */
const MAX_EARLY_QUERIES = 16;

/**
 * Hosts the results webview and relays row pages between it and the core.
 * The webview never talks to the core directly.
 */
export class ResultsPanel implements vscode.WebviewViewProvider, vscode.Disposable {
  private view: vscode.WebviewView | undefined;
  private state: QueryViewState | null = null;
  private sessionId: string | undefined;
  private lastRunningId: string | undefined;
  private pendingExecutes = 0;
  private readonly earlyEvents = new Map<string, QueryEventParams[]>();
  private readonly queryChanged = new vscode.EventEmitter<void>();
  readonly onDidChangeQuery = this.queryChanged.event;
  private selectedResult: string | undefined;
  private viewListeners: vscode.Disposable | undefined;
  private readonly disposables: vscode.Disposable[] = [];

  constructor(
    private readonly extensionUri: vscode.Uri,
    private readonly core: CoreClient,
    private readonly pageSize: () => number,
    /** Queries other surfaces started; their events are not this panel's. */
    private readonly startGate?: QueryStartGate,
    private readonly onOpenExportGui?: (ctx: {
      resultId: string;
      rowCount: number;
      columns: string[];
      defaultTableName: string;
    }) => Promise<void>,
  ) {
    this.disposables.push(
      core.onQueryEvent((event) => this.onQueryEvent(event)),
      // Events held while another surface started a query are disposed once
      // every start settles, unless that surface claimed them.
      startGate?.onDidSettle(() => this.flushEarlyEvents()) ?? { dispose: () => {} },
      core.onDidLoseState(() => {
        this.earlyEvents.clear();
        this.discardLostResult(
          "The core restarted, so this result was discarded. Run the query again to see it.",
        );
      }),
      core.onDidLoseSession((sessionId) => {
        if (this.sessionId === sessionId) {
          this.discardLostResult("The SSH tunnel closed. Reconnect and run the query again.");
        }
      }),
    );
  }

  get runningQueryId(): string | undefined {
    return this.state?.status === "running" ? this.state.queryId : undefined;
  }

  /**
   * Marks that a `db/execute` request is in flight so fast `db/queryEvent`
   * notifications arriving in the same stdout chunk as the execute reply are
   * buffered rather than dropped or prematurely disposed.
   */
  beginExecute(): void {
    this.pendingExecutes += 1;
  }

  /** Balances `beginExecute()` and disposes any orphaned early events. */
  endExecute(): void {
    this.pendingExecutes = Math.max(0, this.pendingExecutes - 1);
    this.flushEarlyEvents();
  }

  private flushEarlyEvents(): void {
    if (this.pendingExecutes > 0 || this.startGate?.isPending || this.earlyEvents.size === 0) {
      return;
    }
    for (const [queryId, events] of this.earlyEvents) {
      if (this.startGate?.owns(queryId)) {
        continue;
      }
      for (const event of events) {
        this.disposeEventResult(event);
      }
    }
    this.earlyEvents.clear();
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
  beginQuery(queryId: string, statement: string, sessionId: string): void {
    this.disposeCurrentResult();
    this.sessionId = sessionId;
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
    const buffered = this.earlyEvents.get(queryId);
    if (buffered) {
      this.earlyEvents.delete(queryId);
      for (const event of buffered) {
        this.applyQueryEvent(this.state, event);
      }
    }
    this.pushState();
  }

  /** Shows a failure that happened before the core accepted the query. */
  showFailure(statement: string, code: QueryViewState["error"], queryId = "local"): void {
    this.disposeCurrentResult();
    this.sessionId = undefined;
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
      messages: code ? [code.message] : [],
    };
    this.pushState();
  }

  dispose(): void {
    this.disposeCurrentResult();
    this.earlyEvents.clear();
    this.queryChanged.dispose();
    this.viewListeners?.dispose();
    for (const d of this.disposables) {
      d.dispose();
    }
  }

  private onQueryEvent(event: QueryEventParams): void {
    const state = this.state;
    if (!state || state.queryId !== event.queryId) {
      if (this.startGate?.owns(event.queryId)) {
        return;
      }
      // While another surface's start is in flight, an unknown query may be
      // that surface's, so hold it instead of disposing it.
      if (this.pendingExecutes > 0 || this.startGate?.isPending) {
        const list = this.earlyEvents.get(event.queryId);
        if (list) {
          list.push(event);
          return;
        }
        if (this.earlyEvents.size < MAX_EARLY_QUERIES) {
          this.earlyEvents.set(event.queryId, [event]);
          return;
        }
      }
      this.disposeEventResult(event);
      return;
    }
    this.applyQueryEvent(state, event);
    this.pushState();
  }

  private applyQueryEvent(state: QueryViewState, event: QueryEventParams): void {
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
        const result =
          (event.resultId
            ? state.results?.find((tab) => tab.resultId === event.resultId)
            : undefined) ??
          state.results?.find((tab) => tab.statementIndex === event.statementIndex);
        if (result && event.error) {
          this.disposeResult(result.resultId);
          state.results = state.results?.filter((tab) => tab !== result) ?? [];
          if (this.selectedResult === result.resultId) {
            this.selectedResult = undefined;
          }
          const fallback = state.results.at(-1);
          state.resultId = fallback?.resultId ?? null;
          state.columns = fallback?.columns ?? [];
        } else if (result) {
          result.rowCount = event.rowCount;
          result.complete = true;
          result.truncated = event.truncated;
        }
        const count =
          event.rowsAffected === null
            ? `${event.rowCount.toLocaleString()} ${event.rowCount === 1 ? "row" : "rows"}`
            : `${event.rowsAffected.toLocaleString()} ${event.rowsAffected === 1 ? "row" : "rows"} affected`;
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
        if (!state.messages?.some((line) => line.includes(event.error.message))) {
          this.appendMessage(`Error (${event.error.code}) · ${event.error.message}`);
        }
        break;
    }
  }

  private discardLostResult(message: string): void {
    this.sessionId = undefined;
    this.selectedResult = undefined;
    if (this.state) {
      this.state = {
        ...this.state,
        status: "lost",
        results: [],
        resultId: null,
        error: {
          code: "SESSION_LOST",
          message,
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
        if (message.resultId === null) {
          this.selectedResult = undefined;
        } else if (this.hasResult(message.resultId)) {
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
    const tab = this.state?.results?.find((entry) => entry.resultId === resultId);
    if (!tab || column >= tab.columns.length || (tab.complete && row >= tab.rowCount)) {
      return;
    }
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
      if (
        !cell.binary &&
        !cell.truncated &&
        content.length <= MAX_PRETTY_JSON_BYTES &&
        /^[\s]*[{[]/.test(content)
      ) {
        try {
          content = JSON.stringify(JSON.parse(content), null, 2);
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
    if (this.onOpenExportGui) {
      await this.onOpenExportGui({
        resultId,
        rowCount: tab?.rowCount ?? state?.rowCount ?? 0,
        columns: (tab?.columns ?? state?.columns ?? []).map((c) => c.name),
        defaultTableName: "result",
      });
      return;
    }
    const formats: { label: string; format: ExportFormat }[] = [
      { label: "CSV", format: "csv" },
      { label: "JSON", format: "json" },
      { label: "SQL INSERT statements", format: "sql" },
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
    const resolved = resolveCoreHostPath(target, vscode.env.remoteName, "exportResult");
    if (!resolved.ok) {
      void vscode.window.showErrorMessage(resolved.message);
      return;
    }
    if (!this.hasResult(resultId)) {
      void vscode.window.showInformationMessage("That result is no longer available to export.");
      return;
    }
    const params: ExportParams = {
      resultId,
      targetPath: resolved.path,
      format: selected.format,
    };
    try {
      const result = await vscode.window.withProgress(
        { location: vscode.ProgressLocation.Notification, title: `Exporting ${selected.label}…` },
        () => this.core.request<ExportResult>(Methods.export, params),
      );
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

  private disposeEventResult(event: QueryEventParams): void {
    if (
      (event.kind === "columns" || event.kind === "finished" || event.kind === "statementDone") &&
      event.resultId
    ) {
      this.disposeResult(event.resultId);
    }
  }

  private disposeCurrentResult(): void {
    for (const tab of this.state?.results ?? []) {
      this.disposeResult(tab.resultId);
    }
    this.selectedResult = undefined;
  }

  private disposeResult(resultId: string): void {
    const params: DisposeResultParams = { resultId };
    this.core.notify(Methods.disposeResult, params);
  }

  private pushState(): void {
    const running = this.runningQueryId;
    if (running !== this.lastRunningId) {
      this.lastRunningId = running;
      this.queryChanged.fire();
    }
    this.post({ type: "query", state: this.state });
  }

  private post(message: HostToWebview): void {
    void this.view?.webview.postMessage(message);
  }
}
