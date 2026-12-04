import * as vscode from "vscode";
import type { Profile } from "../connections/connection-store";
import type { Sessions } from "../connections/sessions";
import type { CoreClient } from "../core/core-client";
import { toCoreError } from "../core/core-error";
import { resolveCoreHostPath } from "../core/host-path";
import type { QueryStartGate } from "../core/query-start-gate";
import {
  type ApplyTableEditsParams,
  type ApplyTableEditsResult,
  type BrowseTableParams,
  type BrowseTableResult,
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
  type PlanTableEditsParams,
  type PlanTableEditsResult,
  type QueryEventParams,
  type TableEdit,
} from "../protocol/generated";
import { attachSurfaceWebview } from "../results/webview-panel";
import { type ConfirmWarning, confirmWarning } from "../shared/confirm-warning";
import {
  parseTableViewWebviewToHost,
  type TableQueryState,
  type TableViewHostToWebview,
  type TableViewWebviewToHost,
} from "../shared/table-view-messages";

interface TableTab {
  readonly key: string;
  readonly panel: vscode.WebviewPanel;
  profile: Profile;
  readonly path: string[];
  readonly isView: boolean;
  sessionId?: string | undefined;
  state?: TableQueryState | undefined;
  resultIds: Set<string>;
  /** Increments per browse so a superseded start can tell it lost. */
  browseSeq: number;
}

/**
 * Manages multi-tab editor-area Table Data Views.
 *
 * Each open table or view lives in its own `WebviewPanel` with
 * `retainContextWhenHidden: false`. Every `resultId` created for a tab is
 * strictly disposed via `db/disposeResult` on refresh or tab close. A browse
 * still running when it is replaced or its tab closes is cancelled, and the
 * results it produces afterwards are disposed as they arrive.
 */
export class TableDataViewManager implements vscode.Disposable {
  private readonly tabs = new Map<string, TableTab>();
  private readonly disposables: vscode.Disposable[] = [];

  constructor(
    private readonly extensionUri: vscode.Uri,
    private readonly core: CoreClient,
    private readonly gate: QueryStartGate,
    private readonly sessions: Sessions,
    private readonly pageSize: () => number,
    private readonly confirm: ConfirmWarning = confirmWarning,
    private readonly onOpenExportGui?: (ctx: {
      resultId: string;
      rowCount: number;
      columns: string[];
      defaultTableName: string;
    }) => Promise<void>,
  ) {
    this.disposables.push(
      core.onDidLoseState(() => {
        for (const tab of this.tabs.values()) {
          tab.sessionId = undefined;
          tab.resultIds.clear();
          if (tab.state) {
            tab.state = {
              ...tab.state,
              status: "lost",
              resultId: null,
              error: {
                code: "SESSION_LOST",
                message: "The core restarted, so this view was reset. Click Refresh to reload.",
              },
            };
            this.post(tab, { type: "query", state: tab.state });
          }
        }
      }),
      core.onDidLoseSession((sessionId) => {
        for (const tab of this.tabs.values()) {
          if (tab.sessionId === sessionId) {
            tab.sessionId = undefined;
            tab.resultIds.clear();
            if (tab.state) {
              tab.state = {
                ...tab.state,
                status: "lost",
                resultId: null,
                error: {
                  code: "SESSION_LOST",
                  message: "The session closed. Click Refresh to reconnect.",
                },
              };
              this.post(tab, { type: "query", state: tab.state });
            }
          }
        }
      }),
    );
  }

  async open(profile: Profile, path: string[], isView: boolean): Promise<void> {
    const key = JSON.stringify([profile.id, ...path]);
    const existing = this.tabs.get(key);
    if (existing) {
      existing.profile = this.sessions.profile(profile.id) ?? profile;
      existing.panel.reveal();
      return;
    }

    const tableName = path.at(-1) ?? "Table";
    const title = `${tableName} (${profile.label})`;
    const panel = vscode.window.createWebviewPanel(
      "dbclient.tableDataView",
      title,
      vscode.ViewColumn.Active,
      {
        enableScripts: true,
        retainContextWhenHidden: false,
      },
    );
    attachSurfaceWebview(panel.webview, this.extensionUri, "table-view", title);

    const tab: TableTab = {
      key,
      panel,
      profile,
      path,
      isView,
      resultIds: new Set(),
      browseSeq: 0,
    };
    this.tabs.set(key, tab);

    const listener = panel.webview.onDidReceiveMessage((raw: unknown) => {
      const msg = parseTableViewWebviewToHost(raw);
      if (msg) {
        void this.onMessage(tab, msg);
      }
    });

    panel.onDidDispose(() => {
      listener.dispose();
      tab.browseSeq += 1;
      this.retireRunningQuery(tab);
      this.disposeTabResults(tab);
      if (this.tabs.get(key) === tab) {
        this.tabs.delete(key);
      }
    });
  }

  /** Result IDs held by open tabs; used by the packaged extension tests. */
  liveResultIds(): string[] {
    return [...this.tabs.values()].flatMap((tab) => [...tab.resultIds]);
  }

  dispose(): void {
    for (const tab of [...this.tabs.values()]) {
      tab.panel.dispose();
    }
    this.tabs.clear();
    for (const d of this.disposables) {
      d.dispose();
    }
  }

  private async onMessage(tab: TableTab, message: TableViewWebviewToHost): Promise<void> {
    switch (message.type) {
      case "ready": {
        const latestProfile = this.sessions.profile(tab.profile.id) ?? tab.profile;
        tab.profile = latestProfile;
        this.post(tab, {
          type: "init",
          payload: {
            title: tab.path.join("."),
            path: tab.path,
            driver: latestProfile.driver,
            profileLabel: latestProfile.label,
            environment: latestProfile.environment ?? "dev",
            readOnly: Boolean(latestProfile.readOnly),
            isView: tab.isView,
            pageSize: this.pageSize(),
          },
        });
        if (tab.state) {
          this.post(tab, { type: "query", state: tab.state });
        }
        return;
      }
      case "browse":
        await this.runBrowse(tab, message);
        return;
      case "fetchRows":
        await this.fetchRows(tab, message);
        return;
      case "fetchCell":
        await this.fetchCell(tab, message);
        return;
      case "cancel":
        if (tab.state?.status === "running" && tab.state.queryId === message.queryId) {
          const params: CancelParams = { queryId: message.queryId };
          await this.core.request(Methods.cancel, params).catch(() => {});
        }
        return;
      case "openSqlInEditor": {
        const profile = this.sessions.profile(tab.profile.id) ?? tab.profile;
        const document = await vscode.workspace.openTextDocument({
          language: "sql",
          content: message.sql,
        });
        await this.sessions.bind(document.uri, profile.id);
        await vscode.window.showTextDocument(document, { preview: false });
        return;
      }
      case "exportResult":
        await this.exportResult(tab, message.resultId);
        return;
      case "planEdits":
        await this.planEdits(tab, message.edits);
        return;
      case "applyEdits":
        await this.applyEdits(tab, message.edits);
        return;
    }
  }

  private async planEdits(tab: TableTab, edits: TableEdit[]): Promise<void> {
    const profile = this.sessions.profile(tab.profile.id) ?? tab.profile;
    if (profile.readOnly) {
      this.post(tab, {
        type: "editError",
        code: "INVALID_PARAMS",
        message: "This connection profile is configured as read-only.",
      });
      return;
    }
    try {
      const sessionId = await this.sessions.session(profile);
      const params: PlanTableEditsParams = { sessionId, path: tab.path, edits };
      const plan = await this.core.request<PlanTableEditsResult>(Methods.planTableEdits, params);
      if (this.tabs.has(tab.key)) {
        this.post(tab, { type: "editPlan", plan });
      }
    } catch (error) {
      const coreErr = toCoreError(error);
      if (this.tabs.has(tab.key)) {
        this.post(tab, { type: "editError", code: coreErr.code, message: coreErr.message });
      }
    }
  }

  private async applyEdits(tab: TableTab, edits: TableEdit[]): Promise<void> {
    const profile = this.sessions.profile(tab.profile.id) ?? tab.profile;
    if (profile.readOnly) {
      this.post(tab, {
        type: "editError",
        code: "INVALID_PARAMS",
        message: "This connection profile is configured as read-only.",
      });
      return;
    }
    const policy = vscode.workspace
      .getConfiguration("dbclient")
      .get<string>("confirmDestructive", "productionOnly");
    const confirmDestructive =
      policy === "always" || (policy !== "never" && profile.environment === "production");
    try {
      const sessionId = await this.sessions.session(profile);
      const params: ApplyTableEditsParams = {
        sessionId,
        path: tab.path,
        edits,
        confirmDestructive,
      };
      let result: ApplyTableEditsResult;
      try {
        result = await this.core.request<ApplyTableEditsResult>(Methods.applyTableEdits, params);
      } catch (error) {
        if (toCoreError(error).code !== "CONFIRMATION_REQUIRED") {
          throw error;
        }
        const approved = await this.confirm(
          `Apply destructive table edits on ${profile.label} (${profile.environment ?? "dev"})?`,
          "Apply Edits",
          "Changes will run inside a single transaction and roll back completely if any statement fails.",
        );
        if (!approved) {
          this.post(tab, { type: "editError", code: "CANCELLED", message: "Apply canceled." });
          return;
        }
        result = await this.core.request<ApplyTableEditsResult>(Methods.applyTableEdits, {
          ...params,
          confirmed: true,
        });
      }
      if (this.tabs.has(tab.key)) {
        this.post(tab, { type: "editApplied", result });
      }
    } catch (error) {
      const coreErr = toCoreError(error);
      if (coreErr.code === "SESSION_LOST" && tab.sessionId) {
        this.sessions.forget(tab.sessionId);
      }
      if (this.tabs.has(tab.key)) {
        this.post(tab, { type: "editError", code: coreErr.code, message: coreErr.message });
      }
    }
  }

  private async runBrowse(
    tab: TableTab,
    message: Extract<TableViewWebviewToHost, { type: "browse" }>,
  ): Promise<void> {
    const profile = this.sessions.profile(tab.profile.id) ?? tab.profile;
    tab.profile = profile;
    let sessionId: string;
    try {
      sessionId = await this.sessions.session(profile);
    } catch (error) {
      const coreErr = toCoreError(error);
      tab.state = {
        queryId: "local",
        status: "failed",
        sql: "",
        resultId: null,
        columns: [],
        rowCount: 0,
        elapsedMs: 0,
        truncated: false,
        error: { code: coreErr.code, message: coreErr.message, sqlstate: coreErr.sqlstate },
      };
      this.post(tab, { type: "query", state: tab.state });
      return;
    }

    this.retireRunningQuery(tab);
    this.disposeTabResults(tab);
    tab.sessionId = sessionId;
    tab.browseSeq += 1;
    const seq = tab.browseSeq;

    const params: BrowseTableParams = {
      sessionId,
      path: tab.path,
      ...(message.filters.length > 0 ? { filters: message.filters } : {}),
      ...(message.rawWhere.trim() ? { rawWhere: message.rawWhere.trim() } : {}),
      ...(message.sort.length > 0 ? { sort: message.sort } : {}),
      limit: message.limit,
      offset: message.offset,
    };

    try {
      await this.gate.start(
        () => this.core.request<BrowseTableResult>(Methods.browseTable, params),
        (accepted) => {
          if (!this.tabs.has(tab.key) || tab.browseSeq !== seq) {
            // The tab closed or a newer browse replaced this one in flight.
            this.cancelQuery(accepted.queryId);
            return this.drainEvent;
          }
          tab.state = {
            queryId: accepted.queryId,
            status: "running",
            sql: accepted.sql,
            resultId: null,
            columns: [],
            rowCount: 0,
            elapsedMs: 0,
            truncated: false,
            error: null,
          };
          return (event) => this.onTabEvent(tab, event);
        },
      );
      if (this.tabs.has(tab.key) && tab.browseSeq === seq && tab.state) {
        this.post(tab, { type: "query", state: tab.state });
      }
    } catch (error) {
      const coreErr = toCoreError(error);
      if (coreErr.code === "SESSION_LOST") {
        this.sessions.forget(sessionId);
      }
      if (tab.browseSeq !== seq) {
        return;
      }
      tab.state = {
        queryId: "local",
        status: "failed",
        sql: "",
        resultId: null,
        columns: [],
        rowCount: 0,
        elapsedMs: 0,
        truncated: false,
        error: { code: coreErr.code, message: coreErr.message, sqlstate: coreErr.sqlstate },
      };
      this.post(tab, { type: "query", state: tab.state });
    }
  }

  private onTabEvent(tab: TableTab, event: QueryEventParams): void {
    const state = tab.state;
    if (state?.queryId !== event.queryId) {
      this.drainEvent(event);
      return;
    }
    this.applyEvent(tab, event);
    this.post(tab, { type: "query", state });
  }

  /** Cancels a still-running browse and disposes the results it still produces. */
  private retireRunningQuery(tab: TableTab): void {
    const state = tab.state;
    if (state?.status !== "running" || !this.gate.owns(state.queryId)) {
      return;
    }
    this.gate.reroute(state.queryId, this.drainEvent);
    this.cancelQuery(state.queryId);
  }

  private cancelQuery(queryId: string): void {
    const params: CancelParams = { queryId };
    this.core.request(Methods.cancel, params).catch(() => {});
  }

  private readonly drainEvent = (event: QueryEventParams): void => {
    if (
      (event.kind === "columns" || event.kind === "finished" || event.kind === "statementDone") &&
      event.resultId
    ) {
      const params: DisposeResultParams = { resultId: event.resultId };
      this.core.notify(Methods.disposeResult, params);
    }
  };

  private applyEvent(tab: TableTab, event: QueryEventParams): void {
    const state = tab.state;
    if (!state || state.queryId !== event.queryId) {
      return;
    }
    switch (event.kind) {
      case "columns":
        tab.resultIds.add(event.resultId);
        state.resultId = event.resultId;
        state.columns = event.columns;
        break;
      case "progress":
        state.rowCount = event.rowCount;
        state.elapsedMs = event.elapsedMs;
        break;
      case "finished":
        state.status = "finished";
        if (event.resultId) {
          tab.resultIds.add(event.resultId);
          state.resultId = event.resultId;
        }
        state.rowCount = event.rowCount;
        state.elapsedMs = event.elapsedMs;
        state.truncated = event.truncated;
        break;
      case "failed":
        state.status = "failed";
        state.elapsedMs = event.elapsedMs;
        state.error = {
          code: event.error.code,
          message: event.error.message,
          sqlstate: event.error.sqlstate,
        };
        break;
    }
  }

  private async fetchRows(
    tab: TableTab,
    message: Extract<TableViewWebviewToHost, { type: "fetchRows" }>,
  ): Promise<void> {
    if (!tab.resultIds.has(message.resultId)) {
      this.post(tab, {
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
      if (!this.tabs.has(tab.key) || !tab.resultIds.has(message.resultId)) {
        return;
      }
      this.post(tab, {
        type: "rows",
        requestId: message.requestId,
        resultId: message.resultId,
        offset: message.offset,
        rows: page.rows,
        totalKnown: page.totalKnown,
        complete: page.complete,
      });
    } catch (error) {
      if (this.tabs.has(tab.key) && tab.resultIds.has(message.resultId)) {
        this.post(tab, {
          type: "rowsError",
          requestId: message.requestId,
          message: toCoreError(error).message,
        });
      }
    }
  }

  private async fetchCell(
    tab: TableTab,
    message: Extract<TableViewWebviewToHost, { type: "fetchCell" }>,
  ): Promise<void> {
    if (!tab.resultIds.has(message.resultId)) {
      return;
    }
    const col = tab.state?.columns[message.column];
    if (!col) {
      return;
    }
    try {
      const { cell } = await this.core.request<FetchCellResult>(Methods.fetchCell, {
        resultId: message.resultId,
        row: message.row,
        column: message.column,
      });
      if (!this.tabs.has(tab.key) || !tab.resultIds.has(message.resultId)) {
        return;
      }
      this.post(tab, {
        type: "cellDetail",
        detail: {
          resultId: message.resultId,
          row: message.row,
          column: message.column,
          columnName: col.name,
          typeName: col.typeName,
          cell,
        },
      });
    } catch (error) {
      if (this.tabs.has(tab.key)) {
        this.post(tab, { type: "cellError", message: toCoreError(error).message });
      }
    }
  }

  private async exportResult(tab: TableTab, resultId: string): Promise<void> {
    if (!tab.resultIds.has(resultId) || tab.state?.status !== "finished") {
      void vscode.window.showInformationMessage(
        "Wait for rows to finish loading before exporting.",
      );
      return;
    }
    if (this.onOpenExportGui) {
      await this.onOpenExportGui({
        resultId,
        rowCount: tab.state.rowCount,
        columns: tab.state.columns.map((c) => c.name),
        defaultTableName: tab.path.join(".") || "result",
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
    if (!tab.resultIds.has(resultId)) {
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

  private disposeTabResults(tab: TableTab): void {
    for (const resultId of tab.resultIds) {
      const params: DisposeResultParams = { resultId };
      this.core.notify(Methods.disposeResult, params);
    }
    tab.resultIds.clear();
  }

  private post(tab: TableTab, message: TableViewHostToWebview): void {
    void tab.panel.webview.postMessage(message);
  }
}
