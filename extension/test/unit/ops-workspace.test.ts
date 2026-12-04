import { beforeEach, describe, expect, it, vi } from "vitest";
import type * as vscode from "vscode";
import type {
  ConnectionStore,
  NetworkProfile,
  SqliteProfile,
} from "../../src/connections/connection-store";
import type { Sessions } from "../../src/connections/sessions";
import type { CoreClient } from "../../src/core/core-client";
import { type JobEventParams, Methods } from "../../src/protocol/generated";
import type { HistoryStore } from "../../src/query/history-store";
import type { QueryRunner } from "../../src/query/query-runner";
import type { OpsHostToWebview, OpsWebviewToHost } from "../../src/shared/ops-messages";

interface MockPanelState {
  posted: OpsHostToWebview[];
  receive: ((raw: unknown) => void) | undefined;
  disposeHandler: (() => void) | undefined;
  disposed: boolean;
}

const vscodeMock = vi.hoisted(() => {
  const panels: MockPanelState[] = [];
  const progressPromises: Promise<unknown>[] = [];

  const makeUri = (fsPath: string, scheme = "file") => ({
    scheme,
    fsPath,
    path: fsPath,
    toString: () => `${scheme}://${fsPath}`,
  });

  return {
    panels,
    progressPromises,
    env: { remoteName: "ssh-remote" as string | undefined },
    ViewColumn: { Active: 1 },
    ProgressLocation: { Notification: 15 },
    Uri: {
      file: (fsPath: string) => makeUri(fsPath, "file"),
      joinPath: (base: { scheme: string; fsPath: string }, ...parts: string[]) => {
        const joined = [base.fsPath.replace(/\/+$/, ""), ...parts].join("/");
        return makeUri(joined, base.scheme);
      },
    },
    Disposable: {
      from: (...items: Array<{ dispose(): void }>) => ({
        dispose: () => {
          for (const item of items) {
            item.dispose();
          }
        },
      }),
    },
    workspace: {
      workspaceFolders: [{ uri: makeUri("/workspace", "file") }] as
        | Array<{ uri: { scheme: string; fsPath: string } }>
        | undefined,
      openTextDocument: vi.fn(),
    },
    window: {
      createWebviewPanel: vi.fn((_viewType: string, title: string) => {
        const state: MockPanelState = {
          posted: [],
          receive: undefined,
          disposeHandler: undefined,
          disposed: false,
        };
        panels.push(state);
        return {
          title,
          reveal: vi.fn(),
          dispose: vi.fn(() => {
            state.disposed = true;
            state.disposeHandler?.();
          }),
          onDidDispose: (listener: () => void) => {
            state.disposeHandler = listener;
            return { dispose: () => {} };
          },
          webview: {
            cspSource: "vscode-webview://test",
            html: "",
            options: {},
            asWebviewUri: (uri: { toString(): string }) => uri,
            postMessage: vi.fn((message: OpsHostToWebview) => {
              state.posted.push(message);
              return Promise.resolve(true);
            }),
            onDidReceiveMessage: (listener: (raw: unknown) => void) => {
              state.receive = listener;
              return { dispose: () => {} };
            },
          },
        };
      }),
      showOpenDialog: vi.fn(),
      showSaveDialog: vi.fn(),
      showErrorMessage: vi.fn(),
      showInformationMessage: vi.fn(),
      showWarningMessage: vi.fn(),
      showTextDocument: vi.fn(),
      withProgress: vi.fn(
        (
          _options: unknown,
          task: (
            progress: { report(v: unknown): void },
            token: { onCancellationRequested(fn: () => void): void },
          ) => Promise<unknown>,
        ) => {
          const promise = Promise.resolve().then(() =>
            task({ report: vi.fn() }, { onCancellationRequested: vi.fn() }),
          );
          progressPromises.push(promise);
          return promise;
        },
      ),
    },
  };
});

vi.mock("vscode", () => vscodeMock);

import { OpsWorkspaceManager } from "../../src/ops/ops-workspace";

function fakeHarness() {
  const jobListeners = new Set<(event: JobEventParams) => void>();
  const lostListeners = new Set<() => void>();
  const request = vi.fn();
  const core = {
    onJobEvent: (listener: (event: JobEventParams) => void) => {
      jobListeners.add(listener);
      return { dispose: () => jobListeners.delete(listener) };
    },
    onDidLoseState: (listener: () => void) => {
      lostListeners.add(listener);
      return { dispose: () => lostListeners.delete(listener) };
    },
    requireFeature: vi.fn().mockResolvedValue(undefined),
    request,
  } as unknown as CoreClient;
  const store = {
    password: vi.fn().mockResolvedValue("synthetic-pw"),
    sshSecret: vi.fn().mockResolvedValue(undefined),
  } as unknown as ConnectionStore;
  const sessions = {
    session: vi.fn().mockResolvedValue("sess-1"),
    profiles: vi.fn().mockReturnValue([]),
    profile: vi.fn(),
    bind: vi.fn(),
  } as unknown as Sessions;
  const history = {
    readAll: vi.fn().mockResolvedValue([]),
    listSavedQueries: vi.fn().mockResolvedValue([]),
  } as unknown as HistoryStore;
  const runner = {
    clearHistory: vi.fn(),
    openQuery: vi.fn(),
    runFile: vi.fn(),
  } as unknown as QueryRunner;
  const confirm = vi.fn().mockResolvedValue(true);

  const manager = new OpsWorkspaceManager(
    vscodeMock.Uri.file("/ext") as unknown as vscode.Uri,
    core,
    store,
    sessions,
    history,
    runner,
    confirm,
  );

  return {
    manager,
    request,
    confirm,
    emitJobEvent: (event: JobEventParams) => {
      for (const listener of jobListeners) {
        listener(event);
      }
    },
    emitLostState: () => {
      for (const listener of lostListeners) {
        listener();
      }
    },
  };
}

const PG_PROFILE: NetworkProfile = {
  id: "pg-remote",
  driver: "postgres",
  label: "Prod / PG",
  config: {
    host: "pg.internal",
    port: 5432,
    user: "quarryqa",
    database: "quarry",
    tls: { mode: "disable" },
  },
};

const SQLITE_PROFILE: SqliteProfile = {
  id: "sqlite-remote",
  driver: "sqlite",
  label: "App DB",
  path: "/workspace/data/app.sqlite",
};

async function sendFromWebview(panel: MockPanelState, msg: OpsWebviewToHost): Promise<void> {
  panel.receive?.(msg);
  await new Promise((resolve) => setTimeout(resolve, 0));
}

describe("OpsWorkspaceManager", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    vscodeMock.panels.length = 0;
    vscodeMock.progressPromises.length = 0;
    vscodeMock.env.remoteName = "ssh-remote";
    vscodeMock.workspace.workspaceFolders = [{ uri: vscodeMock.Uri.file("/workspace") }];
  });

  it("delivers early Failed db/jobEvent emitted before startBackup resolves without hanging", async () => {
    const { manager, request, emitJobEvent } = fakeHarness();
    request.mockImplementation(async (method: string) => {
      if (method === Methods.startBackup) {
        emitJobEvent({ jobId: "job-1", kind: "started", jobKind: "backup" });
        emitJobEvent({
          jobId: "job-1",
          kind: "failed",
          error: {
            code: "INTERNAL",
            message: "'pg_dump' was not found on PATH",
            sqlstate: null,
            position: null,
          },
        });
        return { jobId: "job-1" };
      }
      return {};
    });

    await manager.openBackup(PG_PROFILE);
    const panel = vscodeMock.panels[0];
    expect(panel).toBeDefined();
    if (!panel) return;

    await sendFromWebview(panel, { type: "ready" });
    await sendFromWebview(panel, { type: "startBackup", targetPath: "/workspace/out.dump" });

    expect(panel.posted).toContainEqual({
      type: "jobUpdate",
      job: expect.objectContaining({
        jobId: "job-1",
        status: "failed",
        errorMessage: "'pg_dump' was not found on PATH",
      }),
    });
    expect(vscodeMock.window.showErrorMessage).toHaveBeenCalledWith(
      "'pg_dump' was not found on PATH",
    );
    // Already terminal on replay, so no lingering progress notification is opened.
    expect(vscodeMock.window.withProgress).not.toHaveBeenCalled();

    manager.dispose();
  });

  it("replays early Started/Progress events and resolves progress notification on later Finished", async () => {
    const { manager, request, emitJobEvent } = fakeHarness();
    request.mockImplementation(async (method: string) => {
      if (method === Methods.startRestore) {
        emitJobEvent({ jobId: "job-2", kind: "started", jobKind: "restore" });
        emitJobEvent({
          jobId: "job-2",
          kind: "progress",
          completed: 1,
          unit: "steps",
          message: "Restoring…",
        });
        return { jobId: "job-2" };
      }
      return {};
    });

    await manager.openBackup(PG_PROFILE);
    const panel = vscodeMock.panels[0];
    if (!panel) return;

    await sendFromWebview(panel, { type: "ready" });
    await sendFromWebview(panel, { type: "startRestore", sourcePath: "/workspace/in.dump" });

    expect(vscodeMock.window.withProgress).toHaveBeenCalledTimes(1);
    expect(panel.posted).toContainEqual({
      type: "jobUpdate",
      job: expect.objectContaining({ jobId: "job-2", status: "running", completed: 1 }),
    });

    emitJobEvent({
      jobId: "job-2",
      kind: "finished",
      message: "PostgreSQL restore completed",
    });

    await Promise.all(vscodeMock.progressPromises);
    expect(panel.posted).toContainEqual({
      type: "jobUpdate",
      job: expect.objectContaining({ jobId: "job-2", status: "finished" }),
    });
    expect(vscodeMock.window.showInformationMessage).toHaveBeenCalledWith(
      "PostgreSQL restore completed",
    );

    manager.dispose();
  });

  it("anchors backup and export Save dialogs to workspace/source dir instead of root /", async () => {
    const { manager, request } = fakeHarness();
    request.mockResolvedValue({ rowsWritten: 3 });

    // 1. PostgreSQL backup defaults inside workspace folder with sanitized name.
    vscodeMock.window.showSaveDialog.mockResolvedValue({
      scheme: "file",
      fsPath: "/workspace/Prod_PG-backup.dump",
    });
    await manager.openBackup(PG_PROFILE);
    const pgPanel = vscodeMock.panels[0];
    if (!pgPanel) return;
    await sendFromWebview(pgPanel, { type: "ready" });
    await sendFromWebview(pgPanel, { type: "pickBackupTarget" });
    expect(vscodeMock.window.showSaveDialog).toHaveBeenLastCalledWith(
      expect.objectContaining({
        defaultUri: expect.objectContaining({
          scheme: "file",
          fsPath: "/workspace/Prod_PG-backup.dump",
        }),
      }),
    );
    expect(pgPanel.posted).toContainEqual({
      type: "backupTargetPicked",
      path: "/workspace/Prod_PG-backup.dump",
    });

    // 2. SQLite backup defaults inside the SQLite file's parent directory.
    vscodeMock.window.showSaveDialog.mockResolvedValue({
      scheme: "file",
      fsPath: "/workspace/data/App_DB-backup.db",
    });
    await manager.openBackup(SQLITE_PROFILE);
    const sqlitePanel = vscodeMock.panels[1];
    if (!sqlitePanel) return;
    await sendFromWebview(sqlitePanel, { type: "ready" });
    await sendFromWebview(sqlitePanel, { type: "pickBackupTarget" });
    expect(vscodeMock.window.showSaveDialog).toHaveBeenLastCalledWith(
      expect.objectContaining({
        defaultUri: expect.objectContaining({
          scheme: "file",
          fsPath: "/workspace/data/App_DB-backup.db",
        }),
      }),
    );

    // 3. Without an open workspace folder, PostgreSQL backup omits defaultUri (never /).
    vscodeMock.workspace.workspaceFolders = undefined;
    vscodeMock.window.showSaveDialog.mockResolvedValue(undefined);
    await sendFromWebview(pgPanel, { type: "pickBackupTarget" });
    const noFolderArgs = vscodeMock.window.showSaveDialog.mock.calls.at(-1)?.[0] as Record<
      string,
      unknown
    >;
    expect(noFolderArgs["defaultUri"]).toBeUndefined();

    // 4. Export GUI sanitizes table names and anchors inside workspace folder.
    vscodeMock.workspace.workspaceFolders = [{ uri: vscodeMock.Uri.file("/workspace") }];
    vscodeMock.window.showSaveDialog.mockResolvedValue({
      scheme: "file",
      fsPath: "/workspace/public_orders.csv",
    });
    await manager.openExport({
      resultId: "r-1",
      rowCount: 3,
      columns: ["id"],
      defaultTableName: "public/orders",
    });
    const exportPanel = vscodeMock.panels[2];
    if (!exportPanel) return;
    await sendFromWebview(exportPanel, { type: "ready" });
    await sendFromWebview(exportPanel, {
      type: "runExport",
      format: "csv",
      options: { csvDelimiter: ",", csvIncludeHeader: true, csvQuoteAll: false },
    });
    expect(vscodeMock.window.showSaveDialog).toHaveBeenLastCalledWith(
      expect.objectContaining({
        defaultUri: expect.objectContaining({
          scheme: "file",
          fsPath: "/workspace/public_orders.csv",
        }),
      }),
    );

    manager.dispose();
  });

  it("rejects desktop-local Show Local URIs in backup and restore pickers with clear wording", async () => {
    const { manager } = fakeHarness();
    await manager.openBackup(PG_PROFILE);
    const panel = vscodeMock.panels[0];
    if (!panel) return;
    await sendFromWebview(panel, { type: "ready" });

    vscodeMock.window.showSaveDialog.mockResolvedValue({
      scheme: "vscode-local",
      fsPath: "/Users/desktop/blocked.dump",
    });
    await sendFromWebview(panel, { type: "pickBackupTarget" });
    expect(panel.posted).toContainEqual({
      type: "notice",
      tone: "error",
      message: expect.stringContaining("cannot write to a local file path"),
    });
    expect(panel.posted.some((m) => m.type === "backupTargetPicked")).toBe(false);

    vscodeMock.window.showOpenDialog.mockResolvedValue([
      { scheme: "vscode-local", fsPath: "/Users/desktop/blocked.dump" },
    ]);
    await sendFromWebview(panel, { type: "pickRestoreSource" });
    const restoreNotice = panel.posted.at(-1);
    expect(restoreNotice).toEqual({
      type: "notice",
      tone: "error",
      message: expect.stringContaining("Choose a file on the remote workspace filesystem"),
    });
    if (restoreNotice?.type === "notice") {
      expect(restoreNotice.message).not.toContain("database path");
    }
    expect(panel.posted.some((m) => m.type === "restoreSourcePicked")).toBe(false);

    manager.dispose();
  });

  it("fails running jobs and resolves progress notifications when the core restarts", async () => {
    const { manager, request, emitLostState } = fakeHarness();
    request.mockResolvedValue({ jobId: "job-lost" });

    await manager.openBackup(PG_PROFILE);
    const panel = vscodeMock.panels[0];
    if (!panel) return;
    await sendFromWebview(panel, { type: "ready" });
    await sendFromWebview(panel, { type: "startBackup", targetPath: "/workspace/a.dump" });

    emitLostState();
    await Promise.all(vscodeMock.progressPromises);

    expect(panel.posted).toContainEqual({
      type: "jobUpdate",
      job: expect.objectContaining({
        jobId: "job-lost",
        status: "failed",
        errorMessage: "The Quarry core restarted; job aborted.",
      }),
    });

    manager.dispose();
  });
});
