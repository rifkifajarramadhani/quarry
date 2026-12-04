import { stat } from "node:fs/promises";
import { dirname } from "node:path";
import * as vscode from "vscode";
import type { ConnectionStore, Profile } from "../connections/connection-store";
import type { Sessions } from "../connections/sessions";
import type { CoreClient } from "../core/core-client";
import { CoreError, toCoreError } from "../core/core-error";
import { resolveCoreHostPath } from "../core/host-path";
import {
  type CancelJobParams,
  type ConnectConfig,
  type DescribeTableParams,
  type DescribeTableResult,
  type ExportFormat,
  type ExportOptions,
  type ExportParams,
  type ExportResult,
  type ImportDataParams,
  type JobEventParams,
  Methods,
  type PreviewImportParams,
  type PreviewImportResult,
  type StartBackupParams,
  type StartJobResult,
  type StartRestoreParams,
} from "../protocol/generated";
import type { HistoryStore } from "../query/history-store";
import type { QueryRunner } from "../query/query-runner";
import { attachSurfaceWebview } from "../results/webview-panel";
import { type ConfirmWarning, confirmWarning } from "../shared/confirm-warning";
import {
  type OpsBackupContext,
  type OpsExportContext,
  type OpsHistoryContext,
  type OpsHostToWebview,
  type OpsImportContext,
  type OpsInitContext,
  type OpsJobState,
  type OpsProfileRef,
  type OpsWebviewToHost,
  parseOpsWebviewToHost,
} from "../shared/ops-messages";

const LARGE_SQLITE_WARNING_BYTES = 512 * 1024 * 1024;
/** Bounds early job events buffered while a job-start request is in flight. */
const MAX_HELD_JOB_EVENTS = 64;

function sanitizeSaveFileName(raw: string, fallback: string): string {
  const cleaned = raw.replace(/[^a-zA-Z0-9._-]+/g, "_").replace(/^[._-]+/, "");
  return cleaned.length > 0 ? cleaned : fallback;
}

/**
 * Anchors a save dialog's default URI to a real directory on the extension
 * host (preferred directory or first workspace folder) so remote hosts never
 * default to filesystem root `/`.
 */
function buildSaveDefaultUri(fileName: string, preferredDir?: string): vscode.Uri | undefined {
  const safeName = sanitizeSaveFileName(fileName, "quarry-output");
  if (preferredDir && preferredDir.length > 0) {
    return vscode.Uri.joinPath(vscode.Uri.file(preferredDir), safeName);
  }
  const workspaceUri = vscode.workspace.workspaceFolders?.[0]?.uri;
  if (workspaceUri && workspaceUri.scheme === "file") {
    return vscode.Uri.joinPath(workspaceUri, safeName);
  }
  return undefined;
}

interface PanelEntry {
  key: string;
  panel: vscode.WebviewPanel;
  context: OpsInitContext;
  profile?: Profile;
  ready: boolean;
  lastJob?: OpsJobState;
  disposable: vscode.Disposable;
}

interface ActiveJobTracker {
  panelKey: string;
  state: OpsJobState;
  report?: (value: { message?: string; increment?: number }) => void;
  finish?: () => void;
}

/**
 * Manages the GUI workspace panels for Export Options, Data Import Wizard,
 * Database Backup & Restore, and Query History / Saved Queries.
 *
 * All file pickers, secret lookups, and core RPCs execute in the extension
 * host; the webview never sees credentials or touches the filesystem directly.
 */
export class OpsWorkspaceManager implements vscode.Disposable {
  private readonly panels = new Map<string, PanelEntry>();
  private readonly jobs = new Map<string, ActiveJobTracker>();
  private pendingJobStarts = 0;
  private readonly earlyJobEvents = new Map<string, JobEventParams[]>();
  private readonly disposables: vscode.Disposable[] = [];

  constructor(
    private readonly extensionUri: vscode.Uri,
    private readonly core: CoreClient,
    private readonly store: ConnectionStore,
    private readonly sessions: Sessions,
    private readonly history: HistoryStore,
    private readonly runner: QueryRunner,
    private readonly confirm: ConfirmWarning = confirmWarning,
  ) {
    this.disposables.push(
      core.onJobEvent((event) => this.handleJobEvent(event)),
      core.onDidLoseState(() => this.failAllJobs("The Quarry core restarted; job aborted.")),
    );
  }

  dispose(): void {
    for (const tracker of this.jobs.values()) {
      tracker.finish?.();
    }
    this.jobs.clear();
    this.earlyJobEvents.clear();
    for (const entry of this.panels.values()) {
      entry.disposable.dispose();
      entry.panel.dispose();
    }
    this.panels.clear();
    for (const d of this.disposables) {
      d.dispose();
    }
  }

  async openExport(options: Omit<OpsExportContext, "mode">): Promise<void> {
    const key = `export:${options.resultId}`;
    const context: OpsExportContext = { mode: "export", ...options };
    this.openOrReveal(key, "Export Result", context);
  }

  async openImport(profile: Profile, path: string[]): Promise<void> {
    if (profile.readOnly) {
      void vscode.window.showWarningMessage(
        `${profile.label} is marked read-only. Disable read-only mode to import data.`,
      );
      return;
    }
    try {
      const sessionId = await this.sessions.session(profile);
      const params: DescribeTableParams = { sessionId, path };
      const desc = await this.core.request<DescribeTableResult>(Methods.describeTable, params);
      if (desc.isView) {
        void vscode.window.showWarningMessage("Views are read-only and cannot be imported into.");
        return;
      }
      const tableName = path.join(".");
      const context: OpsImportContext = {
        mode: "import",
        profileId: profile.id,
        profileLabel: profile.label,
        driver: profile.driver,
        path,
        tableName,
        columns: desc.columns.map((c) => ({
          name: c.name,
          dataType: c.dataType,
          nullable: c.nullable,
        })),
        readOnly: Boolean(profile.readOnly),
      };
      this.openOrReveal(
        `import:${profile.id}:${tableName}`,
        `Import: ${desc.table}`,
        context,
        profile,
      );
    } catch (error) {
      void vscode.window.showErrorMessage(
        `Cannot open import wizard: ${toCoreError(error).message}`,
      );
    }
  }

  async openBackup(profile: Profile): Promise<void> {
    let sourceSizeBytes: number | undefined;
    let largeDbWarning: string | undefined;
    let sourceSummary: string;
    let supportsBackup = false;
    let supportsRestore = false;
    let restoreNote: string | undefined;

    if (profile.driver === "sqlite") {
      sourceSummary = profile.path;
      supportsBackup = true;
      supportsRestore = false;
      restoreNote =
        "SQLite backups are self-contained database files. To inspect or restore one, open the backup file as a connection or replace the original file while disconnected.";
      try {
        const info = await stat(profile.path);
        sourceSizeBytes = info.size;
        if (info.size > LARGE_SQLITE_WARNING_BYTES) {
          largeDbWarning = `Source database is ${(info.size / (1024 * 1024)).toFixed(1)} MiB. Online backup uses throttled page batches and may take several minutes.`;
        }
      } catch {
        // File stats are advisory; the core performs authoritative preflight checks.
      }
    } else if (profile.driver === "postgres") {
      sourceSummary = `${profile.config.host}:${profile.config.port}/${profile.config.database || "(default)"}`;
      supportsBackup = true;
      supportsRestore = true;
    } else {
      sourceSummary = `${profile.config.host}:${profile.config.port}/${profile.config.database || "(default)"}`;
      supportsBackup = false;
      supportsRestore = false;
      restoreNote =
        "MySQL/MariaDB backup and restore are not yet supported in this release. Use query result export (CSV / JSON / SQL) for logical extracts.";
    }

    const context: OpsBackupContext = {
      mode: "backup",
      profileId: profile.id,
      profileLabel: profile.label,
      driver: profile.driver,
      readOnly: Boolean(profile.readOnly),
      sourceSummary,
      ...(sourceSizeBytes !== undefined ? { sourceSizeBytes } : {}),
      ...(largeDbWarning !== undefined ? { largeDbWarning } : {}),
      supportsBackup,
      supportsRestore,
      ...(restoreNote !== undefined ? { restoreNote } : {}),
    };
    this.openOrReveal(`backup:${profile.id}`, `Backup: ${profile.label}`, context, profile);
  }

  async openHistory(initialTab: "history" | "saved" = "history"): Promise<void> {
    const [entries, savedQueries] = await Promise.all([
      this.history.readAll(),
      this.history.listSavedQueries(),
    ]);
    const profiles = this.profileRefs();
    const context: OpsHistoryContext = {
      mode: "history",
      initialTab,
      profiles,
      history: [...entries].reverse(),
      savedQueries,
    };
    this.openOrReveal(
      "history",
      initialTab === "saved" ? "Saved Queries" : "Query History",
      context,
    );
  }

  private profileRefs(): OpsProfileRef[] {
    return this.sessions.profiles().map((p) => ({
      id: p.id,
      label: p.label,
      driver: p.driver,
    }));
  }

  private openOrReveal(
    key: string,
    title: string,
    context: OpsInitContext,
    profile?: Profile,
  ): void {
    const existing = this.panels.get(key);
    if (existing) {
      existing.context = context;
      if (profile) {
        existing.profile = profile;
      }
      existing.panel.title = title;
      existing.panel.reveal(vscode.ViewColumn.Active);
      if (existing.ready) {
        this.post(existing, { type: "init", context });
      }
      return;
    }

    const panel = vscode.window.createWebviewPanel(
      "dbclient.ops",
      title,
      vscode.ViewColumn.Active,
      {
        enableScripts: true,
        retainContextWhenHidden: false,
      },
    );
    attachSurfaceWebview(panel.webview, this.extensionUri, "ops", title);

    const entry: PanelEntry = {
      key,
      panel,
      context,
      ...(profile ? { profile } : {}),
      ready: false,
      disposable: vscode.Disposable.from(),
    };
    entry.disposable = vscode.Disposable.from(
      panel.webview.onDidReceiveMessage((raw: unknown) => {
        const message = parseOpsWebviewToHost(raw);
        if (message) {
          void this.handleMessage(entry, message);
        }
      }),
      panel.onDidDispose(() => {
        entry.disposable.dispose();
        this.panels.delete(key);
      }),
    );
    this.panels.set(key, entry);
  }

  private post(entry: PanelEntry, message: OpsHostToWebview): void {
    void entry.panel.webview.postMessage(message);
  }

  private async handleMessage(entry: PanelEntry, message: OpsWebviewToHost): Promise<void> {
    switch (message.type) {
      case "ready": {
        entry.ready = true;
        this.post(entry, { type: "init", context: entry.context });
        if (entry.lastJob) {
          this.post(entry, { type: "jobUpdate", job: entry.lastJob });
        }
        return;
      }
      case "runExport": {
        if (entry.context.mode !== "export") {
          return;
        }
        await this.runExport(entry, entry.context, message.format, message.options);
        return;
      }
      case "pickImportFile": {
        if (entry.context.mode !== "import") {
          return;
        }
        const filters: Record<string, string[]> =
          message.format === "csv"
            ? { CSV: ["csv", "tsv", "txt"], "All Files": ["*"] }
            : { JSON: ["json", "ndjson", "jsonl"], "All Files": ["*"] };
        const picked = await vscode.window.showOpenDialog({
          canSelectMany: false,
          openLabel: "Select Import File",
          filters,
        });
        const uri = picked?.[0];
        if (!uri) {
          return;
        }
        const hostPath = resolveCoreHostPath(uri, vscode.env.remoteName, "openFile");
        if (!hostPath.ok) {
          this.post(entry, { type: "notice", tone: "error", message: hostPath.message });
          return;
        }
        await this.previewImportFile(
          entry,
          hostPath.path,
          message.format,
          message.delimiter,
          message.hasHeader,
        );
        return;
      }
      case "previewImport": {
        if (entry.context.mode !== "import") {
          return;
        }
        await this.previewImportFile(
          entry,
          message.sourcePath,
          message.format,
          message.delimiter,
          message.hasHeader,
        );
        return;
      }
      case "startImport": {
        if (entry.context.mode !== "import" || !entry.profile) {
          return;
        }
        await this.startImportJob(entry, entry.profile, entry.context, message);
        return;
      }
      case "pickBackupTarget": {
        if (entry.context.mode !== "backup") {
          return;
        }
        const ext = entry.context.driver === "sqlite" ? "db" : "dump";
        const filters: Record<string, string[]> =
          entry.context.driver === "sqlite"
            ? { "SQLite Database": ["db", "sqlite", "sqlite3"], "All Files": ["*"] }
            : { "PostgreSQL Archive": ["dump", "backup", "pgdump"], "All Files": ["*"] };
        const defaultName = `${sanitizeSaveFileName(entry.context.profileLabel, "database")}-backup.${ext}`;
        const preferredDir =
          entry.profile?.driver === "sqlite" ? dirname(entry.profile.path) : undefined;
        const defaultUri = buildSaveDefaultUri(defaultName, preferredDir);
        const uri = await vscode.window.showSaveDialog({
          saveLabel: "Save Backup",
          title: `Save Backup (${entry.context.profileLabel})`,
          ...(defaultUri ? { defaultUri } : {}),
          filters,
        });
        if (!uri) {
          return;
        }
        const hostPath = resolveCoreHostPath(uri, vscode.env.remoteName, "exportResult");
        if (!hostPath.ok) {
          this.post(entry, { type: "notice", tone: "error", message: hostPath.message });
          return;
        }
        this.post(entry, { type: "backupTargetPicked", path: hostPath.path });
        return;
      }
      case "pickRestoreSource": {
        if (entry.context.mode !== "backup") {
          return;
        }
        const picked = await vscode.window.showOpenDialog({
          canSelectMany: false,
          openLabel: "Select Backup Archive",
          filters: { "PostgreSQL Archive": ["dump", "backup", "pgdump"], "All Files": ["*"] },
        });
        const uri = picked?.[0];
        if (!uri) {
          return;
        }
        const hostPath = resolveCoreHostPath(uri, vscode.env.remoteName, "openFile");
        if (!hostPath.ok) {
          this.post(entry, { type: "notice", tone: "error", message: hostPath.message });
          return;
        }
        this.post(entry, { type: "restoreSourcePicked", path: hostPath.path });
        return;
      }
      case "startBackup": {
        if (entry.context.mode !== "backup" || !entry.profile) {
          return;
        }
        await this.startBackupJob(entry, entry.profile, message.targetPath);
        return;
      }
      case "startRestore": {
        if (entry.context.mode !== "backup" || !entry.profile) {
          return;
        }
        await this.startRestoreJob(entry, entry.profile, message.sourcePath);
        return;
      }
      case "cancelJob": {
        await this.cancelJob(message.jobId);
        return;
      }
      case "refreshHistory": {
        await this.sendHistoryData(entry);
        return;
      }
      case "clearHistory": {
        await this.runner.clearHistory();
        await this.sendHistoryData(entry);
        return;
      }
      case "openSql": {
        const profile = message.profileId ? this.sessions.profile(message.profileId) : undefined;
        if (profile && message.run) {
          await this.runner.openQuery(profile, message.sql);
        } else {
          const document = await vscode.workspace.openTextDocument({
            language: "sql",
            content: message.sql,
          });
          if (profile) {
            await this.sessions.bind(document.uri, profile.id);
          }
          await vscode.window.showTextDocument(document, { preview: false });
          if (message.run) {
            await this.runner.runFile();
          }
        }
        return;
      }
      case "saveQuery": {
        const profile = message.profileId ? this.sessions.profile(message.profileId) : undefined;
        await this.history.saveQuery({
          ...(message.id ? { id: message.id } : {}),
          name: message.name,
          sql: message.sql,
          ...(profile ? { profileId: profile.id, profileLabel: profile.label } : {}),
          ...(message.pinned !== undefined ? { pinned: message.pinned } : {}),
        });
        await this.sendHistoryData(entry);
        this.post(entry, {
          type: "notice",
          tone: "success",
          message: `Saved query "${message.name}".`,
        });
        return;
      }
      case "togglePinQuery": {
        await this.history.togglePinned(message.id);
        await this.sendHistoryData(entry);
        return;
      }
      case "deleteSavedQuery": {
        await this.history.deleteSavedQuery(message.id);
        await this.sendHistoryData(entry);
        return;
      }
    }
  }

  private async runExport(
    entry: PanelEntry,
    context: OpsExportContext,
    format: ExportFormat,
    options: ExportOptions,
  ): Promise<void> {
    const ext = format === "json" && options.jsonNdjson ? "ndjson" : format;
    const filters: Record<string, string[]> =
      format === "csv"
        ? { CSV: ["csv", "tsv"] }
        : format === "json"
          ? { JSON: ["json", "ndjson"] }
          : { SQL: ["sql"] };
    const defaultUri = buildSaveDefaultUri(
      `${sanitizeSaveFileName(context.defaultTableName || "result", "result")}.${ext}`,
    );
    const uri = await vscode.window.showSaveDialog({
      saveLabel: "Export",
      title: `Export as ${format.toUpperCase()}`,
      ...(defaultUri ? { defaultUri } : {}),
      filters,
    });
    if (!uri) {
      return;
    }
    const hostPath = resolveCoreHostPath(uri, vscode.env.remoteName, "exportResult");
    if (!hostPath.ok) {
      this.post(entry, { type: "notice", tone: "error", message: hostPath.message });
      return;
    }
    try {
      const params: ExportParams = {
        resultId: context.resultId,
        format,
        targetPath: hostPath.path,
        options,
      };
      const result = await this.core.request<ExportResult>(Methods.export, params);
      this.post(entry, {
        type: "exportDone",
        rowsWritten: result.rowsWritten,
        targetPath: hostPath.path,
      });
      void vscode.window.showInformationMessage(
        `Exported ${result.rowsWritten.toLocaleString()} rows to ${hostPath.path}.`,
      );
    } catch (error) {
      this.post(entry, {
        type: "notice",
        tone: "error",
        message: `Export failed: ${toCoreError(error).message}`,
      });
    }
  }

  private async previewImportFile(
    entry: PanelEntry,
    sourcePath: string,
    format: "csv" | "json",
    delimiter?: string,
    hasHeader?: boolean,
  ): Promise<void> {
    try {
      const params: PreviewImportParams = {
        sourcePath,
        format,
        ...(delimiter !== undefined ? { delimiter } : {}),
        ...(hasHeader !== undefined ? { hasHeader } : {}),
        maxRows: 20,
      };
      const preview = await this.core.request<PreviewImportResult>(Methods.previewImport, params);
      this.post(entry, {
        type: "importPreview",
        sourcePath,
        headers: preview.headers,
        rows: preview.rows,
      });
    } catch (error) {
      this.post(entry, {
        type: "notice",
        tone: "error",
        message: `Could not preview import file: ${toCoreError(error).message}`,
      });
    }
  }

  private async startImportJob(
    entry: PanelEntry,
    profile: Profile,
    context: OpsImportContext,
    message: Extract<OpsWebviewToHost, { type: "startImport" }>,
  ): Promise<void> {
    try {
      const sessionId = await this.sessions.session(profile);
      const params: ImportDataParams = {
        sessionId,
        profileId: profile.id,
        path: context.path,
        format: message.format,
        sourcePath: message.sourcePath,
        mapping: message.mapping,
        options: message.options,
      };
      await this.runJobStart(entry, "import", `Importing into ${context.tableName}`, () =>
        this.core.request<StartJobResult>(Methods.importData, params),
      );
    } catch (error) {
      this.post(entry, {
        type: "notice",
        tone: "error",
        message: `Import failed to start: ${toCoreError(error).message}`,
      });
    }
  }

  private async startBackupJob(
    entry: PanelEntry,
    profile: Profile,
    targetPath: string,
  ): Promise<void> {
    try {
      const base = await this.buildProfileJobAuth(profile);
      const params: StartBackupParams = { ...base, targetPath };
      await this.runJobStart(entry, "backup", `Backing up ${profile.label}`, () =>
        this.sendJobStartWithSshTofu(Methods.startBackup, params, profile),
      );
    } catch (error) {
      const err = toCoreError(error);
      if (err.code === "CANCELLED") {
        this.post(entry, { type: "notice", tone: "info", message: "Backup cancelled." });
        return;
      }
      this.post(entry, {
        type: "notice",
        tone: "error",
        message: `Backup failed to start: ${err.message}`,
      });
    }
  }

  private async startRestoreJob(
    entry: PanelEntry,
    profile: Profile,
    sourcePath: string,
  ): Promise<void> {
    if (profile.readOnly) {
      this.post(entry, {
        type: "notice",
        tone: "error",
        message: "Cannot restore into a read-only connection profile.",
      });
      return;
    }
    const approved = await this.confirm(
      `Restore backup archive into ${profile.label}?`,
      "Restore Database",
      `This runs pg_restore --single-transaction --exit-on-error against ${profile.label} and may overwrite or alter database objects.`,
    );
    if (!approved) {
      return;
    }
    try {
      const base = await this.buildProfileJobAuth(profile);
      const params: StartRestoreParams = { ...base, sourcePath, confirmed: true };
      await this.runJobStart(entry, "restore", `Restoring ${profile.label}`, () =>
        this.sendJobStartWithSshTofu(Methods.startRestore, params, profile),
      );
    } catch (error) {
      const err = toCoreError(error);
      if (err.code === "CANCELLED") {
        this.post(entry, { type: "notice", tone: "info", message: "Restore cancelled." });
        return;
      }
      this.post(entry, {
        type: "notice",
        tone: "error",
        message: `Restore failed to start: ${err.message}`,
      });
    }
  }

  private async buildProfileJobAuth(profile: Profile): Promise<{
    profileId: string;
    config: ConnectConfig;
    secret?: string;
    ssh?: NonNullable<StartBackupParams["ssh"]>;
    sshSecret?: string;
  }> {
    const config: ConnectConfig =
      profile.driver === "sqlite"
        ? {
            driver: "sqlite",
            path: profile.path,
            createIfMissing: false,
            readOnly: profile.readOnly ?? false,
          }
        : { driver: profile.driver, ...profile.config, readOnly: profile.readOnly ?? false };
    const result: {
      profileId: string;
      config: ConnectConfig;
      secret?: string;
      ssh?: NonNullable<StartBackupParams["ssh"]>;
      sshSecret?: string;
    } = {
      profileId: profile.id,
      config,
    };
    if (profile.driver !== "sqlite") {
      const password = await this.store.password(profile.id);
      if (password !== undefined) {
        result.secret = password;
      }
      if (profile.ssh) {
        await this.core.requireFeature("sshTunnels");
        result.ssh = profile.ssh;
        if (profile.ssh.authentication !== "agent") {
          const sshSecret = await this.store.sshSecret(profile.id);
          if (sshSecret !== undefined) {
            result.sshSecret = sshSecret;
          }
        }
      }
    }
    return result;
  }

  private async sendJobStartWithSshTofu<T extends { approvedSshFingerprint?: string }>(
    method: string,
    params: T,
    profile: Profile,
  ): Promise<StartJobResult> {
    try {
      return await this.core.request<StartJobResult>(method, params);
    } catch (error) {
      const reason = toCoreError(error);
      if (
        reason.code !== "SSH_HOST_UNTRUSTED" ||
        !reason.sshFingerprint ||
        profile.driver === "sqlite" ||
        !profile.ssh
      ) {
        throw error;
      }
      const approved = await this.confirm(
        `Trust the SSH host key for ${profile.ssh.host}:${profile.ssh.port}?`,
        "Trust SSH Host Key",
        `Compare this fingerprint with a trusted copy before accepting.\n${reason.sshFingerprint}`,
      );
      if (!approved) {
        throw new CoreError("SSH connection canceled.", "CANCELLED");
      }
      return this.core.request<StartJobResult>(method, {
        ...params,
        approvedSshFingerprint: reason.sshFingerprint,
      });
    }
  }

  private async runJobStart(
    entry: PanelEntry,
    jobKind: OpsJobState["jobKind"],
    title: string,
    startRequest: () => Promise<StartJobResult>,
  ): Promise<void> {
    this.pendingJobStarts += 1;
    try {
      const { jobId } = await startRequest();
      const early = this.earlyJobEvents.get(jobId);
      this.earlyJobEvents.delete(jobId);
      this.trackJob(entry, jobId, jobKind, title, early);
    } finally {
      this.pendingJobStarts -= 1;
      if (this.pendingJobStarts === 0) {
        this.earlyJobEvents.clear();
      }
    }
  }

  private trackJob(
    entry: PanelEntry,
    jobId: string,
    jobKind: OpsJobState["jobKind"],
    title: string,
    earlyEvents?: JobEventParams[],
  ): void {
    const initial: OpsJobState = {
      jobId,
      jobKind,
      status: "running",
      completed: 0,
      unit: jobKind === "import" ? "rows" : "bytes",
      message: `${title}…`,
    };
    const tracker: ActiveJobTracker = {
      panelKey: entry.key,
      state: initial,
    };
    this.jobs.set(jobId, tracker);
    entry.lastJob = initial;

    if (earlyEvents && earlyEvents.length > 0) {
      for (const event of earlyEvents) {
        this.handleJobEvent(event);
      }
    } else {
      this.post(entry, { type: "jobUpdate", job: initial });
    }

    if (!this.jobs.has(jobId)) {
      return;
    }

    void vscode.window.withProgress(
      {
        location: vscode.ProgressLocation.Notification,
        title,
        cancellable: true,
      },
      (progress, token) => {
        tracker.report = (v) => progress.report(v);
        token.onCancellationRequested(() => {
          void this.cancelJob(jobId);
        });
        return new Promise<void>((resolve) => {
          if (!this.jobs.has(jobId)) {
            resolve();
            return;
          }
          tracker.finish = resolve;
        });
      },
    );
  }

  private async cancelJob(jobId: string): Promise<void> {
    const params: CancelJobParams = { jobId };
    try {
      await this.core.request(Methods.cancelJob, params);
    } catch {
      // Idempotent cancel: ignore if core already finished or stopped.
    }
  }

  private handleJobEvent(event: JobEventParams): void {
    const tracker = this.jobs.get(event.jobId);
    if (!tracker) {
      if (this.pendingJobStarts > 0) {
        const list = this.earlyJobEvents.get(event.jobId);
        if (list) {
          list.push(event);
        } else if (this.earlyJobEvents.size < MAX_HELD_JOB_EVENTS) {
          this.earlyJobEvents.set(event.jobId, [event]);
        }
      }
      return;
    }
    const next: OpsJobState = { ...tracker.state };
    let terminal = false;

    switch (event.kind) {
      case "started":
        next.jobKind = event.jobKind;
        next.status = "running";
        if (event.message) {
          next.message = event.message;
        }
        break;
      case "progress":
        next.status = "running";
        next.completed = event.completed;
        next.total = event.total;
        next.unit = event.unit;
        if (event.message) {
          next.message = event.message;
        }
        tracker.report?.({
          message:
            event.message ??
            (event.total
              ? `${event.completed.toLocaleString()} / ${event.total.toLocaleString()} ${event.unit}`
              : `${event.completed.toLocaleString()} ${event.unit}`),
        });
        break;
      case "finished":
        next.status = "finished";
        next.rowsProcessed = event.rowsProcessed;
        next.bytesWritten = event.bytesWritten;
        next.targetPath = event.targetPath;
        if (event.message) {
          next.message = event.message;
        }
        terminal = true;
        break;
      case "failed":
        next.status = "failed";
        next.errorMessage = event.error.message;
        next.message = event.error.message;
        terminal = true;
        break;
      case "cancelled":
        next.status = "cancelled";
        next.message = event.message ?? "Job cancelled.";
        terminal = true;
        break;
    }

    tracker.state = next;
    const panelEntry = this.panels.get(tracker.panelKey);
    if (panelEntry) {
      panelEntry.lastJob = next;
      if (panelEntry.ready) {
        this.post(panelEntry, { type: "jobUpdate", job: next });
      }
    }

    if (terminal) {
      this.jobs.delete(event.jobId);
      tracker.finish?.();
      if (next.status === "finished" && next.message) {
        void vscode.window.showInformationMessage(next.message);
      } else if (next.status === "failed" && next.errorMessage) {
        void vscode.window.showErrorMessage(next.errorMessage);
      }
    }
  }

  private failAllJobs(reason: string): void {
    this.earlyJobEvents.clear();
    for (const [jobId, tracker] of this.jobs.entries()) {
      const failed: OpsJobState = {
        ...tracker.state,
        status: "failed",
        errorMessage: reason,
        message: reason,
      };
      const panelEntry = this.panels.get(tracker.panelKey);
      if (panelEntry) {
        panelEntry.lastJob = failed;
        if (panelEntry.ready) {
          this.post(panelEntry, { type: "jobUpdate", job: failed });
        }
      }
      tracker.finish?.();
      this.jobs.delete(jobId);
    }
  }

  private async sendHistoryData(entry: PanelEntry): Promise<void> {
    const [entries, savedQueries] = await Promise.all([
      this.history.readAll(),
      this.history.listSavedQueries(),
    ]);
    const profiles = this.profileRefs();
    if (entry.context.mode === "history") {
      entry.context = {
        ...entry.context,
        profiles,
        history: [...entries].reverse(),
        savedQueries,
      };
    }
    this.post(entry, {
      type: "historyData",
      profiles,
      history: [...entries].reverse(),
      savedQueries,
    });
  }
}
