import * as vscode from "vscode";
import type { Profile } from "../connections/connection-store";
import type { ConnectionsView } from "../connections/connections-view";
import type { Sessions } from "../connections/sessions";
import type { CoreClient } from "../core/core-client";
import { toCoreError } from "../core/core-error";
import type { QueryStartGate } from "../core/query-start-gate";
import {
  type DdlOperation,
  type DescribeTableParams,
  type DescribeTableResult,
  type DriverName,
  type ExecuteParams,
  type ExecuteResult,
  Methods,
  type PlanTableDdlParams,
  type PlanTableDdlResult,
  type QueryEventParams,
} from "../protocol/generated";
import { attachSurfaceWebview } from "../results/webview-panel";
import { type ConfirmWarning, confirmWarning } from "../shared/confirm-warning";
import {
  type DesignerHostToWebview,
  type DesignerMode,
  type DesignerWebviewToHost,
  type ObjectOpKind,
  parseDesignerWebviewToHost,
} from "../shared/table-designer-messages";

export type CopySqlKind = "qualifiedName" | "select" | "insert" | "update";

function quoteIdent(name: string, driver: DriverName): string {
  return driver === "mysql"
    ? `\`${name.replaceAll("`", "``")}\``
    : `"${name.replaceAll('"', '""')}"`;
}

function formatQualifiedPath(path: string[], driver: DriverName): string {
  const parts =
    driver === "postgres" && path.length >= 3
      ? path.slice(-2)
      : path.length >= 2
        ? path.slice(-2)
        : path;
  return parts.map((p) => quoteIdent(p, driver)).join(".");
}

export class TableDesignerManager implements vscode.Disposable {
  private readonly panels = new Map<string, vscode.WebviewPanel>();
  private readonly pendingDdlQueries = new Map<
    string,
    { resolve: () => void; reject: (err: Error) => void }
  >();
  private readonly disposables: vscode.Disposable[] = [];

  constructor(
    private readonly extensionUri: vscode.Uri,
    private readonly core: CoreClient,
    private readonly gate: QueryStartGate,
    private readonly sessions: Sessions,
    private readonly view: ConnectionsView,
    private readonly confirm: ConfirmWarning = confirmWarning,
  ) {
    this.disposables.push(
      core.onDidLoseState(() => {
        for (const pending of this.pendingDdlQueries.values()) {
          pending.reject(new Error("The Quarry core restarted before DDL completed."));
        }
        this.pendingDdlQueries.clear();
      }),
    );
  }

  private onDdlEvent(event: QueryEventParams): void {
    if (
      (event.kind === "columns" || event.kind === "finished" || event.kind === "statementDone") &&
      event.resultId
    ) {
      this.core.notify(Methods.disposeResult, { resultId: event.resultId });
    }
    const pending = this.pendingDdlQueries.get(event.queryId);
    if (!pending) return;
    if (event.kind === "finished") {
      this.pendingDdlQueries.delete(event.queryId);
      pending.resolve();
    } else if (event.kind === "failed") {
      this.pendingDdlQueries.delete(event.queryId);
      pending.reject(new Error(event.error.message));
    }
  }

  async openViewDdl(profile: Profile, path: string[]): Promise<void> {
    const sessionId = await this.sessions.session(profile);
    const params: DescribeTableParams = { sessionId, path };
    const desc = await this.core.request<DescribeTableResult>(Methods.describeTable, params);
    const header = `-- DDL for ${path.join(".")} (${profile.label})\n`;
    const content = desc.ddl.trim()
      ? `${header}${desc.ddl.trim()}\n`
      : `${header}-- No DDL returned by server.\n`;
    const doc = await vscode.workspace.openTextDocument({ language: "sql", content });
    await this.sessions.bind(doc.uri, profile.id);
    await vscode.window.showTextDocument(doc, { preview: true });
  }

  async copySqlAction(profile: Profile, path: string[], kind: CopySqlKind): Promise<void> {
    const qualified = formatQualifiedPath(path, profile.driver);
    if (kind === "qualifiedName") {
      await vscode.env.clipboard.writeText(qualified);
      void vscode.window.setStatusBarMessage(`Copied ${qualified}`, 3000);
      return;
    }
    const sessionId = await this.sessions.session(profile);
    const desc = await this.core.request<DescribeTableResult>(Methods.describeTable, {
      sessionId,
      path,
    });
    const cols = desc.columns.map((c) => quoteIdent(c.name, profile.driver));
    let sql: string;
    if (kind === "select") {
      sql =
        cols.length > 0
          ? `SELECT ${cols.join(", ")}\nFROM ${qualified}\nLIMIT 200;`
          : `SELECT *\nFROM ${qualified}\nLIMIT 200;`;
    } else if (kind === "insert") {
      const placeholders = desc.columns.map((c) => `/* ${c.name} */`);
      sql = `INSERT INTO ${qualified} (${cols.join(", ")})\nVALUES (${placeholders.join(", ")});`;
    } else {
      const pkSet = new Set(desc.primaryKey);
      const sets = desc.columns
        .filter((c) => !pkSet.has(c.name))
        .map((c) => `${quoteIdent(c.name, profile.driver)} = /* ${c.name} */`);
      const where =
        desc.primaryKey.length > 0
          ? desc.primaryKey
              .map((pk) => `${quoteIdent(pk, profile.driver)} = /* ${pk} */`)
              .join(" AND ")
          : "/* condition */";
      sql = `UPDATE ${qualified}\nSET ${sets.length > 0 ? sets.join(", ") : "/* col = val */"}\nWHERE ${where};`;
    }
    await vscode.env.clipboard.writeText(sql);
    void vscode.window.setStatusBarMessage(`Copied ${kind.toUpperCase()} template`, 3000);
  }

  async openCreateTable(profile: Profile, schema?: string): Promise<void> {
    const key = `create-table:${profile.id}:${schema ?? ""}`;
    await this.openPanel(key, `Create Table (${profile.label})`, profile, {
      kind: "createTable",
      ...(schema ? { schema } : {}),
    });
  }

  async openAlterTable(profile: Profile, path: string[]): Promise<void> {
    const sessionId = await this.sessions.session(profile);
    const existing = await this.core.request<DescribeTableResult>(Methods.describeTable, {
      sessionId,
      path,
    });
    const key = `alter-table:${profile.id}:${path.join(".")}`;
    await this.openPanel(key, `Design Table: ${existing.table} (${profile.label})`, profile, {
      kind: "alterTable",
      path,
      existing,
    });
  }

  async openObjectOp(profile: Profile, opKind: ObjectOpKind, path: string[]): Promise<void> {
    const titles: Record<ObjectOpKind, string> = {
      createDatabase: "Create Database",
      createSchema: "Create Schema",
      renameTable: `Rename ${path.at(-1) ?? "Table"}`,
      truncateTable: `Truncate ${path.at(-1) ?? "Table"}`,
      dropTable: `Drop Table ${path.at(-1) ?? ""}`,
      dropView: `Drop View ${path.at(-1) ?? ""}`,
    };
    const key = `op:${opKind}:${profile.id}:${path.join(".")}`;
    await this.openPanel(key, `${titles[opKind]} (${profile.label})`, profile, {
      kind: "objectOp",
      opKind,
      path,
    });
  }

  private async openPanel(
    key: string,
    title: string,
    profile: Profile,
    mode: DesignerMode,
  ): Promise<void> {
    const existing = this.panels.get(key);
    if (existing) {
      existing.reveal();
      return;
    }

    const panel = vscode.window.createWebviewPanel(
      "dbclient.tableDesigner",
      title,
      vscode.ViewColumn.Active,
      {
        enableScripts: true,
        retainContextWhenHidden: false,
      },
    );
    attachSurfaceWebview(panel.webview, this.extensionUri, "table-designer", title);
    this.panels.set(key, panel);

    const post = (message: DesignerHostToWebview) => {
      void panel.webview.postMessage(message);
    };

    const onMessage = async (msg: DesignerWebviewToHost) => {
      const latestProfile = this.sessions.profile(profile.id) ?? profile;
      switch (msg.type) {
        case "ready":
          post({
            type: "init",
            payload: {
              mode,
              driver: latestProfile.driver,
              profileLabel: latestProfile.label,
              environment: latestProfile.environment ?? "dev",
              readOnly: Boolean(latestProfile.readOnly),
            },
          });
          return;
        case "close":
          panel.dispose();
          return;
        case "openSqlInEditor": {
          const doc = await vscode.workspace.openTextDocument({
            language: "sql",
            content: msg.sql,
          });
          await this.sessions.bind(doc.uri, latestProfile.id);
          await vscode.window.showTextDocument(doc, { preview: false });
          return;
        }
        case "planDdl":
          try {
            const sessionId = await this.sessions.session(latestProfile);
            const params: PlanTableDdlParams = { sessionId, operation: msg.operation };
            const plan = await this.core.request<PlanTableDdlResult>(Methods.planTableDdl, params);
            post({ type: "ddlPlan", requestId: msg.requestId, plan });
          } catch (error) {
            post({
              type: "ddlPlanError",
              requestId: msg.requestId,
              message: toCoreError(error).message,
            });
          }
          return;
        case "applyDdl":
          await this.applyDdl(latestProfile, msg.operation, post);
          return;
      }
    };

    const listener = panel.webview.onDidReceiveMessage((raw: unknown) => {
      const msg = parseDesignerWebviewToHost(raw);
      if (msg) {
        void onMessage(msg);
      }
    });
    panel.onDidDispose(() => {
      listener.dispose();
      if (this.panels.get(key) === panel) {
        this.panels.delete(key);
      }
    });
  }

  private async applyDdl(
    profile: Profile,
    operation: DdlOperation,
    post: (msg: DesignerHostToWebview) => void,
  ): Promise<void> {
    if (profile.readOnly) {
      post({
        type: "applyError",
        code: "INVALID_PARAMS",
        message: "This connection profile is read-only.",
      });
      return;
    }
    try {
      const sessionId = await this.sessions.session(profile);
      const plan = await this.core.request<PlanTableDdlResult>(Methods.planTableDdl, {
        sessionId,
        operation,
      });
      const policy = vscode.workspace
        .getConfiguration("dbclient")
        .get<string>("confirmDestructive", "productionOnly");
      const shouldConfirm =
        plan.destructive &&
        (policy === "always" || (policy !== "never" && profile.environment === "production"));
      if (shouldConfirm) {
        const approved = await this.confirm(
          `Run destructive DDL on ${profile.label} (${profile.environment ?? "dev"})?`,
          "Run DDL",
          plan.warnings.join("\n") || plan.statements.join("\n"),
        );
        if (!approved) {
          post({ type: "applyError", code: "CANCELLED", message: "DDL execution canceled." });
          return;
        }
      }
      const sql = plan.statements.join("\n");
      const execParams: ExecuteParams = {
        sessionId,
        sql,
        confirmDestructive: false,
        destructiveConfirmed: true,
      };
      let settle: { resolve: () => void; reject: (err: Error) => void } | undefined;
      const done = new Promise<void>((resolve, reject) => {
        settle = { resolve, reject };
      });
      // Register through the gate: a fast DDL can finish before the execute
      // reply is processed, and that early `finished` event must not be lost.
      await this.gate.start(
        () => this.core.request<ExecuteResult>(Methods.execute, execParams),
        (accepted) => {
          if (settle) {
            this.pendingDdlQueries.set(accepted.queryId, settle);
          }
          return (event) => this.onDdlEvent(event);
        },
      );
      await done;
      this.core.request(Methods.refreshSchema, { sessionId }).catch(() => {});
      this.view.refresh();
      post({ type: "applied", statementsCount: plan.statements.length });
      void vscode.window.setStatusBarMessage(
        `Applied ${plan.statements.length} DDL ${plan.statements.length === 1 ? "statement" : "statements"}`,
        3500,
      );
    } catch (error) {
      const coreErr = toCoreError(error);
      post({ type: "applyError", code: coreErr.code, message: coreErr.message });
    }
  }

  dispose(): void {
    for (const panel of this.panels.values()) {
      panel.dispose();
    }
    this.panels.clear();
    this.pendingDdlQueries.clear();
    for (const d of this.disposables) {
      d.dispose();
    }
  }
}
