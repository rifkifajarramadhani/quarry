import { type ChildProcess, spawn } from "node:child_process";
import { once } from "node:events";
import * as vscode from "vscode";
import {
  CloseAction,
  ErrorAction,
  LanguageClient,
  type LanguageClientOptions,
  type ServerOptions,
} from "vscode-languageclient/node";
import {
  type InitializationOptions,
  type JobEventParams,
  Methods,
  PROTOCOL_VERSION,
  type QueryEventParams,
} from "../protocol/generated";
import { resolveCoreBinary } from "./core-binary";
import { CoreError, toCoreError } from "./core-error";
import { DiagnosticsLog } from "./diagnostics-log";

const HEALTH_INTERVAL_MS = 30_000;
const HEALTH_TIMEOUT_MS = 5_000;
const START_TIMEOUT_MS = 5_000;
const STOP_TIMEOUT_MS = 2_000;
/** Crash-loop guard: give up after this many unexpected exits in the window. */
const MAX_CRASHES = 5;
const CRASH_WINDOW_MS = 3 * 60_000;

// LanguageClient otherwise traces full JSON-RPC bodies to the core output
// channel. Request bodies include passwords, SQL, and result values.
const discard = () => {};
const protocolTrace: vscode.LogOutputChannel = {
  name: "Quarry protocol trace",
  logLevel: vscode.LogLevel.Off,
  onDidChangeLogLevel: () => ({ dispose: discard }),
  append: discard,
  appendLine: discard,
  replace: discard,
  clear: discard,
  show: discard,
  hide: discard,
  dispose: discard,
  trace: discard,
  debug: discard,
  info: discard,
  warn: discard,
  error: discard,
};

export type CoreStopReason = "crash" | "hang" | "restart";

export interface CoreSettings {
  path: string;
  logLevel: string;
  /** Rows stored per result before truncation. */
  maxRows: number;
  /** Memory budget for stored rows, in MiB, before they spill to disk. */
  maxMemoryMb: number;
}

interface CoreProcess {
  client: LanguageClient;
  child?: ChildProcess;
  exited?: Promise<void>;
  ready: boolean;
}

/**
 * Owns the `dbcored` process for this window: lazy spawn, the protocol
 * version check, health pings while sessions exist, and crash recovery.
 *
 * Crash recovery never replays SQL. It reports which work was lost through
 * `onDidLoseState` and restarts the process; reconnecting is the user's call.
 */
export class CoreClient implements vscode.Disposable {
  private instance: CoreProcess | undefined;
  private lifecycle: Promise<void> = Promise.resolve();
  private disposed = false;
  private readonly logs = new DiagnosticsLog();
  private coreVersion: string | undefined;
  private crashes: number[] = [];
  private healthTimer: NodeJS.Timeout | undefined;

  private readonly started = new vscode.EventEmitter<void>();
  readonly onDidStart = this.started.event;
  private readonly lostSession = new vscode.EventEmitter<string>();
  readonly onDidLoseSession = this.lostSession.event;
  private readonly queryEvents = new vscode.EventEmitter<QueryEventParams>();
  private readonly jobEvents = new vscode.EventEmitter<JobEventParams>();
  private readonly lostState = new vscode.EventEmitter<CoreStopReason>();

  /** `db/queryEvent` notifications. */
  readonly onQueryEvent = this.queryEvents.event;
  /** `db/jobEvent` notifications for async import/backup/restore jobs. */
  readonly onJobEvent = this.jobEvents.event;
  /** The core stopped; every session and result handle is now invalid. */
  readonly onDidLoseState = this.lostState.event;

  constructor(
    private readonly extensionPath: string,
    /** The extension's `globalStorageUri` path; result spill files go here. */
    private readonly storagePath: string,
    private readonly output: vscode.LogOutputChannel,
    private readonly settings: () => CoreSettings,
    private readonly hasSessions: () => boolean,
  ) {}

  /** The running process ID, for diagnostics and tests. */
  get pid(): number | undefined {
    return this.instance?.child?.pid;
  }

  /** Whether a ready sidecar is currently running without spawning one. */
  get isRunning(): boolean {
    return Boolean(this.instance?.ready && this.instance.client.isRunning());
  }

  diagnostics() {
    const { path, logLevel, maxRows, maxMemoryMb } = this.settings();
    return {
      coreVersion: this.coreVersion ?? null,
      protocolVersion: PROTOCOL_VERSION,
      coreRunning: this.isRunning,
      coreSettings: { binary: path ? "custom" : "bundled", logLevel, maxRows, maxMemoryMb },
      stderr: this.logs.recent(),
    };
  }

  async requireFeature(feature: "querySafety" | "sshTunnels"): Promise<void> {
    const client = await this.ensureStarted();
    const result = client.initializeResult;
    if (result?.[feature] !== true) {
      throw new CoreError(
        "Update the Quarry core to use this connection feature.",
        "UNSUPPORTED_PROTOCOL",
      );
    }
  }

  async request<R>(method: string, params: unknown, token?: vscode.CancellationToken): Promise<R> {
    const client = await this.ensureStarted();
    try {
      return await (token
        ? client.sendRequest<R>(method, params, token)
        : client.sendRequest<R>(method, params));
    } catch (err) {
      throw toCoreError(err);
    }
  }

  /** Sends a notification if the core is running; otherwise drops it. */
  notify(method: string, params: unknown): void {
    const client = this.instance?.client;
    if (client?.isRunning()) {
      client.sendNotification(method, params).catch((err: unknown) => {
        this.output.warn(`Notification ${method} failed: ${toCoreError(err).message}`);
      });
    }
  }

  private ensureStarted(): Promise<LanguageClient> {
    return this.transition(async () => {
      this.checkActive();
      if (this.instance?.client.isRunning()) {
        return this.instance.client;
      }
      if (this.instance) {
        await this.stop(true);
        this.lostState.fire("crash");
      }
      return this.start();
    });
  }

  /** User-requested restart: stop, report lost state, start again. */
  restart(): Promise<void> {
    return this.transition(async () => {
      this.checkActive();
      await this.stop();
      this.lostState.fire("restart");
      this.crashes = [];
      await this.start();
    });
  }

  async dispose(): Promise<void> {
    this.disposed = true;
    await this.transition(() => this.stop());
    this.started.dispose();
    this.lostSession.dispose();
    this.queryEvents.dispose();
    this.jobEvents.dispose();
    this.lostState.dispose();
  }

  private transition<T>(run: () => Promise<T>): Promise<T> {
    const next = this.lifecycle.then(run);
    this.lifecycle = next.then(
      () => undefined,
      () => undefined,
    );
    return next;
  }

  private checkActive(): void {
    if (this.disposed) {
      throw new CoreError("The extension is shutting down.", "CORE_UNAVAILABLE");
    }
  }

  private async start(): Promise<LanguageClient> {
    this.checkActive();
    const settings = this.settings();
    const binary = await resolveCoreBinary(this.extensionPath, settings.path);
    const initializationOptions: InitializationOptions = {
      protocolVersion: PROTOCOL_VERSION,
      globalStoragePath: this.storagePath,
      maxRows: settings.maxRows,
      maxMemoryMb: settings.maxMemoryMb,
    };

    let instance: CoreProcess;
    const serverOptions: ServerOptions = async () => {
      if (this.instance !== instance || this.disposed) {
        throw new CoreError(
          "The extension stopped the core before it started.",
          "CORE_UNAVAILABLE",
        );
      }
      const child = spawn(binary, ["--stdio"], {
        // RUST_LOG only carries a level; credentials never travel in the
        // environment or arguments.
        env: { ...process.env, RUST_LOG: settings.logLevel },
        stdio: ["pipe", "pipe", "pipe"],
        windowsHide: true,
      });
      instance.child = child;
      instance.exited = new Promise((resolve) => {
        child.once("exit", () => resolve());
      });
      child.on("exit", (code, signal) => {
        this.output.info(`Core exited (code ${code ?? "none"}, signal ${signal ?? "none"}).`);
        this.scheduleRecovery(instance, "crash");
      });
      await once(child, "spawn");
      child.on("error", (err) => {
        this.output.error(`Core process error: ${err.message}`);
      });
      return child;
    };

    const clientOptions: LanguageClientOptions = {
      documentSelector: [{ language: "sql" }],
      outputChannel: this.output,
      traceOutputChannel: protocolTrace,
      stdioOptions: {
        stdout: discard,
        stderr: (input, output) => {
          const lines = this.logs.stream((line) => output.appendLine(JSON.stringify(line)));
          input.setEncoding("utf8");
          input.on("data", lines.write);
          input.on("end", lines.end);
        },
      },
      initializationOptions,
      initializationFailedHandler: (error) => {
        this.output.error(`Core initialization failed: ${toCoreError(error).message}`);
        return false;
      },
      errorHandler: {
        error: (_error, _message, count) => ({
          action: (count ?? 0) <= 3 ? ErrorAction.Continue : ErrorAction.Shutdown,
          handled: true,
        }),
        closed: () => {
          this.scheduleRecovery(instance, "crash");
          return { action: CloseAction.DoNotRestart, handled: true };
        },
      },
    };

    const client = new LanguageClient(
      "dbclient.core",
      "DB Client: Core",
      serverOptions,
      clientOptions,
    );
    client.onNotification(Methods.queryEvent, (params: QueryEventParams) => {
      if (this.instance === instance && instance.ready) {
        this.queryEvents.fire(params);
      }
    });

    client.onNotification(Methods.jobEvent, (params: JobEventParams) => {
      if (this.instance === instance && instance.ready) {
        this.jobEvents.fire(params);
      }
    });

    client.onNotification(Methods.sessionLost, (params: unknown) => {
      if (
        this.instance === instance &&
        instance.ready &&
        typeof params === "object" &&
        params !== null &&
        "sessionId" in params &&
        typeof params.sessionId === "string" &&
        params.sessionId.length > 0
      ) {
        this.lostSession.fire(params.sessionId);
      }
    });

    instance = { client, ready: false };
    this.instance = instance;
    let timer: NodeJS.Timeout | undefined;
    try {
      const deadline = new Promise<never>((_resolve, reject) => {
        timer = setTimeout(() => {
          reject(new CoreError("The Quarry core timed out during initialization.", "TIMEOUT"));
        }, START_TIMEOUT_MS);
      });
      const started = client.start();
      // Prevent an unhandled rejection if `deadline` wins and `stop()` disposes the client.
      started.catch(() => {});
      await Promise.race([started, deadline]);
      const serverVersion = readProtocolVersion(client.initializeResult);
      if (serverVersion !== PROTOCOL_VERSION) {
        throw new CoreError(
          `The core at ${binary} speaks protocol ${serverVersion ?? "unknown"}, but this extension needs protocol ${PROTOCOL_VERSION}. Rebuild the core or clear dbclient.core.path.`,
          "UNSUPPORTED_PROTOCOL",
        );
      }
      this.checkActive();
      const version = client.initializeResult?.serverInfo?.version;
      this.coreVersion =
        typeof version === "string" && /^\d+\.\d+\.\d+$/.test(version) ? version : undefined;
      instance.ready = true;
      this.started.fire();
      this.startHealthChecks();
      this.output.info(
        `Core started (pid ${instance.child?.pid ?? "?"}, protocol ${serverVersion}).`,
      );
      return client;
    } catch (err) {
      await this.stop(true);
      if (err instanceof CoreError) {
        throw err;
      }
      throw new CoreError(
        `The Quarry core failed to start: ${toCoreError(err).message}`,
        "CORE_UNAVAILABLE",
      );
    } finally {
      clearTimeout(timer);
    }
  }

  private async stop(abrupt = false): Promise<void> {
    this.stopHealthChecks();
    const instance = this.instance;
    this.instance = undefined;
    if (!instance) {
      return;
    }
    if (abrupt) {
      await this.terminate(instance);
    }
    try {
      await instance.client.dispose(STOP_TIMEOUT_MS);
    } catch {
      // An exited or partially initialized client cannot perform LSP shutdown.
    } finally {
      await this.terminate(instance);
    }
  }

  private async terminate({ child, exited }: CoreProcess): Promise<void> {
    if (child?.pid && child.exitCode === null && child.signalCode === null) {
      let killed = false;
      try {
        killed = child.kill("SIGKILL");
      } catch {
        return;
      }
      if (!killed || !exited) {
        return;
      }
      let timer: NodeJS.Timeout | undefined;
      try {
        await Promise.race([
          exited,
          new Promise<void>((resolve) => {
            timer = setTimeout(resolve, STOP_TIMEOUT_MS);
          }),
        ]);
      } finally {
        clearTimeout(timer);
      }
    }
  }

  private scheduleRecovery(instance: CoreProcess, reason: "crash" | "hang"): void {
    if (this.instance === instance && instance.ready && !this.disposed) {
      void this.transition(() => this.recover(instance, reason)).catch((err: unknown) => {
        this.output.error(`Restarting the core failed: ${toCoreError(err).message}`);
      });
    }
  }

  private async recover(instance: CoreProcess, reason: "crash" | "hang"): Promise<void> {
    if (this.instance !== instance || this.disposed) {
      return;
    }
    this.output.error(
      reason === "hang"
        ? "The core stopped answering health checks and was stopped."
        : "The core exited unexpectedly.",
    );
    await this.stop(true);
    this.lostState.fire(reason);

    const now = Date.now();
    this.crashes = [...this.crashes.filter((t) => now - t < CRASH_WINDOW_MS), now];
    if (this.crashes.length > MAX_CRASHES) {
      this.output.error("The core keeps crashing; automatic restarts are paused.");
      void vscode.window.showErrorMessage(
        "The Quarry core keeps crashing. Check the DB Client: Core output, then run DB Client: Restart Core.",
      );
      return;
    }
    await this.start();
  }

  private startHealthChecks(): void {
    this.stopHealthChecks();
    this.healthTimer = setInterval(() => void this.checkHealth(), HEALTH_INTERVAL_MS);
  }

  private stopHealthChecks(): void {
    if (this.healthTimer) {
      clearInterval(this.healthTimer);
      this.healthTimer = undefined;
    }
  }

  private async checkHealth(): Promise<void> {
    const instance = this.instance;
    const client = instance?.client;
    if (!instance || !client?.isRunning() || !this.hasSessions()) {
      return;
    }
    let timer: NodeJS.Timeout | undefined;
    const timeout = new Promise<"timeout">((resolve) => {
      timer = setTimeout(() => resolve("timeout"), HEALTH_TIMEOUT_MS);
    });
    try {
      const ping = client.sendRequest(Methods.ping, {});
      // Prevent an unhandled rejection if timeout triggers recovery and disposes the client.
      ping.catch(() => {});
      const outcome = await Promise.race([ping, timeout]);
      if (outcome === "timeout") {
        this.scheduleRecovery(instance, "hang");
      }
    } catch {
      // A closed connection is handled by the close handler.
    } finally {
      clearTimeout(timer);
    }
  }
}

function readProtocolVersion(result: unknown): number | undefined {
  if (typeof result === "object" && result !== null && "protocolVersion" in result) {
    const version = (result as { protocolVersion: unknown }).protocolVersion;
    return typeof version === "number" ? version : undefined;
  }
  return undefined;
}
