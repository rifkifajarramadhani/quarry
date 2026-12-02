import { beforeEach, describe, expect, it, vi } from "vitest";
import type * as vscode from "vscode";
import type { SqliteProfile } from "../../src/connections/connection-store";
import type { Sessions } from "../../src/connections/sessions";
import type { CoreClient } from "../../src/core/core-client";
import { Methods, type QueryEventParams } from "../../src/protocol/generated";
import type { HistoryStore } from "../../src/query/history-store";

const vscodeMock = vi.hoisted(() => {
  class MockEventEmitter<T> {
    private readonly listeners = new Set<(value: T) => void>();
    readonly event = (listener: (value: T) => void) => {
      this.listeners.add(listener);
      return {
        dispose: () => {
          this.listeners.delete(listener);
        },
      };
    };
    fire(value: T): void {
      for (const listener of this.listeners) {
        listener(value);
      }
    }
    dispose(): void {
      this.listeners.clear();
    }
  }

  return {
    env: { remoteName: undefined as string | undefined },
    Disposable: {
      from: (...items: Array<{ dispose(): void }>) => ({
        dispose: () => {
          for (const item of items) {
            item.dispose();
          }
        },
      }),
    },
    EventEmitter: MockEventEmitter,
    ProgressLocation: { Notification: 15 },
    window: {
      activeTextEditor: undefined as vscode.TextEditor | undefined,
      showOpenDialog: vi.fn(),
      showSaveDialog: vi.fn(),
      showQuickPick: vi.fn(),
      showErrorMessage: vi.fn(),
      showInformationMessage: vi.fn(),
      setStatusBarMessage: vi.fn(),
      withProgress: vi.fn(
        async <T>(_options: unknown, task: () => Promise<T>): Promise<T> => task(),
      ),
    },
  };
});

vi.mock("vscode", () => vscodeMock);

import { QueryRunner } from "../../src/query/query-runner";
import { ResultsPanel } from "../../src/results/results-panel";

function fakeCore() {
  const queryListeners = new Set<(event: QueryEventParams) => void>();
  const lostListeners = new Set<() => void>();
  const request = vi.fn();
  const notify = vi.fn();
  const core = {
    onQueryEvent: (listener: (event: QueryEventParams) => void) => {
      queryListeners.add(listener);
      return {
        dispose: () => {
          queryListeners.delete(listener);
        },
      };
    },
    onDidLoseState: (listener: () => void) => {
      lostListeners.add(listener);
      return {
        dispose: () => {
          lostListeners.delete(listener);
        },
      };
    },
    onDidLoseSession: () => ({ dispose: () => {} }),
    request,
    notify,
  } as unknown as CoreClient;
  return {
    core,
    request,
    notify,
    emitQueryEvent: (event: QueryEventParams) => {
      for (const listener of queryListeners) {
        listener(event);
      }
    },
  };
}

describe("remote file pickers", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    vscodeMock.env.remoteName = "ssh-remote";
  });

  it("opens a remote workspace SQLite database returned with file: scheme (R03)", async () => {
    const { core } = fakeCore();
    const savedProfile: SqliteProfile = {
      id: "sqlite:/workspace/remote-fixture.sqlite",
      driver: "sqlite",
      path: "/workspace/remote-fixture.sqlite",
      label: "remote-fixture.sqlite",
    };
    const session = vi.fn().mockResolvedValue("sess-1");
    const saveSqliteProfile = vi.fn().mockResolvedValue(savedProfile);
    const sessions = {
      profile: vi.fn().mockReturnValue(undefined),
      session,
      saveSqliteProfile,
      bind: vi.fn(),
    } as unknown as Sessions;
    const panel = new ResultsPanel({} as vscode.Uri, core, () => 200);
    const runner = new QueryRunner(
      core,
      sessions,
      panel,
      { warn: vi.fn(), error: vi.fn() } as unknown as vscode.LogOutputChannel,
      { append: vi.fn() } as unknown as HistoryStore,
    );

    vscodeMock.window.showOpenDialog.mockResolvedValue([
      { scheme: "file", fsPath: "/workspace/remote-fixture.sqlite" },
    ]);

    const opened = await runner.openSqlite();

    expect(opened).toEqual(savedProfile);
    expect(session).toHaveBeenCalledWith(savedProfile, { createIfMissing: false });
    expect(saveSqliteProfile).toHaveBeenCalledWith("/workspace/remote-fixture.sqlite");
    expect(vscodeMock.window.showErrorMessage).not.toHaveBeenCalled();

    runner.dispose();
    panel.dispose();
  });

  it("rejects a desktop-local vscode-local SQLite file when running remotely", async () => {
    const { core } = fakeCore();
    const session = vi.fn();
    const sessions = {
      profile: vi.fn(),
      session,
      saveSqliteProfile: vi.fn(),
      bind: vi.fn(),
    } as unknown as Sessions;
    const panel = new ResultsPanel({} as vscode.Uri, core, () => 200);
    const runner = new QueryRunner(
      core,
      sessions,
      panel,
      { warn: vi.fn(), error: vi.fn() } as unknown as vscode.LogOutputChannel,
      { append: vi.fn() } as unknown as HistoryStore,
    );

    vscodeMock.window.showOpenDialog.mockResolvedValue([
      { scheme: "vscode-local", fsPath: "/home/desktop/local.sqlite" },
    ]);

    const opened = await runner.openSqlite();

    expect(opened).toBeUndefined();
    expect(session).not.toHaveBeenCalled();
    expect(vscodeMock.window.showErrorMessage).toHaveBeenCalledWith(
      expect.stringContaining("remote workspace filesystem"),
    );

    runner.dispose();
    panel.dispose();
  });

  it("exports CSV to a remote workspace path returned with file: scheme (R04)", async () => {
    const { core, request, emitQueryEvent } = fakeCore();
    request.mockResolvedValue({ rowsWritten: 1 });
    const panel = new ResultsPanel({} as vscode.Uri, core, () => 200);

    panel.beginQuery("q-1", "SELECT 1", "s-1");
    emitQueryEvent({
      kind: "columns",
      queryId: "q-1",
      resultId: "r-1",
      statementIndex: 0,
      columns: [{ name: "marker", typeName: "text" }],
    });
    emitQueryEvent({
      kind: "finished",
      queryId: "q-1",
      resultId: "r-1",
      rowCount: 1,
      rowsAffected: null,
      elapsedMs: 4,
      truncated: false,
    });

    vscodeMock.window.showQuickPick.mockResolvedValue({ label: "CSV", format: "csv" });
    vscodeMock.window.showSaveDialog.mockResolvedValue({
      scheme: "file",
      fsPath: "/workspace/quarry-qa-output.csv",
    });

    await panel.exportResult();

    expect(request).toHaveBeenCalledWith(Methods.export, {
      resultId: "r-1",
      targetPath: "/workspace/quarry-qa-output.csv",
      format: "csv",
    });
    expect(vscodeMock.window.showErrorMessage).not.toHaveBeenCalled();
    expect(vscodeMock.window.showInformationMessage).toHaveBeenCalledWith("Exported 1 rows.");

    panel.dispose();
  });

  it("rejects a desktop-local vscode-local export destination without calling the core", async () => {
    vscodeMock.env.remoteName = "dev-container";
    const { core, request, emitQueryEvent } = fakeCore();
    const panel = new ResultsPanel({} as vscode.Uri, core, () => 200);

    panel.beginQuery("q-2", "SELECT 1", "s-2");
    emitQueryEvent({
      kind: "columns",
      queryId: "q-2",
      resultId: "r-2",
      statementIndex: 0,
      columns: [{ name: "marker", typeName: "text" }],
    });
    emitQueryEvent({
      kind: "finished",
      queryId: "q-2",
      resultId: "r-2",
      rowCount: 1,
      rowsAffected: null,
      elapsedMs: 4,
      truncated: false,
    });

    vscodeMock.window.showQuickPick.mockResolvedValue({ label: "CSV", format: "csv" });
    vscodeMock.window.showSaveDialog.mockResolvedValue({
      scheme: "vscode-local",
      fsPath: "/home/desktop/quarry-qa-output.csv",
    });

    await panel.exportResult();

    expect(request).not.toHaveBeenCalled();
    expect(vscodeMock.window.showErrorMessage).toHaveBeenCalledWith(
      expect.stringContaining("cannot write to a local file path"),
    );

    panel.dispose();
  });
});
