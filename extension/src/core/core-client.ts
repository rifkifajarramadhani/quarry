import { type ChildProcess, spawn } from "node:child_process";
import { createInterface } from "node:readline";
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
  Methods,
  PROTOCOL_VERSION,
  type QueryEventParams,
} from "../protocol/generated";
import { resolveCoreBinary } from "./core-binary";
import { CoreError, toCoreError } from "./core-error";

const HEALTH_INTERVAL_MS = 30_000;
const HEALTH_TIMEOUT_MS = 5_000;
const STOP_TIMEOUT_MS = 2_000;
/** Crash-loop guard: give up after this many unexpected exits in the window. */
const MAX_CRASHES = 5;
const CRASH_WINDOW_MS = 3 * 60_000;

export type CoreStopReason = "crash" | "hang" | "restart";

export interface CoreSettings {
  path: string;
  logLevel: string;
}

/**
 * Owns the `dbcored` process for this window: lazy spawn, the protocol
 * version check, health pings while sessions exist, and crash recovery.
 *
 * Crash recovery never replays SQL. It reports which work was lost through
 * `onDidLoseState` and restarts the process; reconnecting is the user's call.
 */
export class CoreClient implements vscode.Disposable {
  private client: LanguageClient | undefined;
  private starting: Promise<LanguageClient> | undefined;
  private process: ChildProcess | undefined;
  private intentionalStop = false;
  private disposed = false;
  private crashes: number[] = [];
  private healthTimer: NodeJS.Timeout | undefined;

  private readonly queryEvents = new vscode.EventEmitter<QueryEventParams>();
  private readonly lostState = new vscode.EventEmitter<CoreStopReason>();

  /** `db/queryEvent` notifications. */
  readonly onQueryEvent = this.queryEvents.event;
  /** The core stopped; every session and result handle is now invalid. */
  readonly onDidLoseState = this.lostState.event;

  constructor(
    private readonly extensionPath: string,
    private readonly output: vscode.LogOutputChannel,
    private readonly settings: () => CoreSettings,
    private readonly workspaceRoot: () => string | undefined,
    private readonly hasSessions: () => boolean,
  ) {}

  /** The running process ID, for diagnostics and tests. */
  get pid(): number | undefined {
    return this.process?.pid;
  }

  get isRunning(): boolean {
    return this.client?.isRunning() ?? false;
  }

  async request<R>(method: string, params: unknown): Promise<R> {
    const client = await this.ensureStarted();
    try {
      return await client.sendRequest<R>(method, params);
    } catch (err) {
      throw toCoreError(err);
    }
  }

  /** Sends a notification if the core is running; otherwise drops it. */
  notify(method: string, params: unknown): void {
    if (this.client?.isRunning()) {
      this.client.sendNotification(method, params).catch((err: unknown) => {
        this.output.warn(`Notification ${method} failed: ${toCoreError(err).message}`);
      });
    }
  }

  ensureStarted(): Promise<LanguageClient> {
    if (this.disposed) {
      return Promise.reject(new CoreError("The extension is shutting down.", "CORE_UNAVAILABLE"));
    }
    if (this.client?.isRunning()) {
      return Promise.resolve(this.client);
    }
    this.starting ??= this.start().finally(() => {
      this.starting = undefined;
    });
    return this.starting;
  }

  /** User-requested restart: stop, report lost state, start again. */
  async restart(): Promise<void> {
    await this.stop();
    this.lostState.fire("restart");
    this.crashes = [];
    await this.ensureStarted();
  }

  async dispose(): Promise<void> {
    this.disposed = true;
    await this.stop();
    this.queryEvents.dispose();
    this.lostState.dispose();
  }

  private async start(): Promise<LanguageClient> {
    const settings = this.settings();
    const binary = await resolveCoreBinary(this.extensionPath, settings.path, this.workspaceRoot());
    const initializationOptions: InitializationOptions = { protocolVersion: PROTOCOL_VERSION };

    const serverOptions: ServerOptions = async () => {
      const child = spawn(binary, ["--stdio"], {
        // RUST_LOG only carries a level; credentials never travel in the
        // environment or arguments.
        env: { ...process.env, RUST_LOG: settings.logLevel },
        stdio: ["pipe", "pipe", "pipe"],
        windowsHide: true,
      });
      this.process = child;
      if (child.stderr) {
        createInterface({ input: child.stderr }).on("line", (line) =>
          this.output.append(`${line}\n`),
        );
      }
      child.on("exit", (code, signal) => {
        this.output.info(`Core exited (code ${code ?? "none"}, signal ${signal ?? "none"}).`);
      });
      return child;
    };

    const clientOptions: LanguageClientOptions = {
      // No document sync in Phase 0: SQL travels only with db/execute.
      documentSelector: [],
      outputChannel: this.output,
      initializationOptions,
      initializationFailedHandler: (error) => {
        this.output.error(`Core initialization failed: ${toCoreError(error).message}`);
        return false;
      },
      errorHandler: {
        error: (_error, _message, count) => ({
          action: (count ?? 0) <= 3 ? ErrorAction.Continue : ErrorAction.Shutdown,
        }),
        closed: () => {
          if (!this.intentionalStop) {
            void this.handleUnexpectedExit("crash");
          }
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
      this.queryEvents.fire(params);
    });

    this.intentionalStop = false;
    try {
      await client.start();
    } catch (err) {
      await this.disposeClient(client);
      throw new CoreError(
        `The Quarry core failed to start: ${toCoreError(err).message}`,
        "CORE_UNAVAILABLE",
      );
    }

    const serverVersion = readProtocolVersion(client.initializeResult);
    if (serverVersion !== PROTOCOL_VERSION) {
      await this.disposeClient(client);
      throw new CoreError(
        `The core at ${binary} speaks protocol ${serverVersion ?? "unknown"}, but this extension needs protocol ${PROTOCOL_VERSION}. Rebuild the core or clear dbclient.core.path.`,
        "UNSUPPORTED_PROTOCOL",
      );
    }

    this.client = client;
    this.startHealthChecks();
    this.output.info(`Core started (pid ${this.process?.pid ?? "?"}, protocol ${serverVersion}).`);
    return client;
  }

  private async stop(): Promise<void> {
    this.stopHealthChecks();
    const client = this.client;
    this.client = undefined;
    if (client) {
      this.intentionalStop = true;
      await this.disposeClient(client);
    }
  }

  private async disposeClient(client: LanguageClient): Promise<void> {
    this.intentionalStop = true;
    try {
      await client.dispose(STOP_TIMEOUT_MS);
    } catch {
      // The process may already be gone; make sure it is.
    }
    this.killProcess();
  }

  private killProcess(): void {
    const child = this.process;
    this.process = undefined;
    if (child && child.exitCode === null && child.signalCode === null) {
      child.kill("SIGKILL");
    }
  }

  private async handleUnexpectedExit(reason: CoreStopReason): Promise<void> {
    if (this.disposed) {
      return;
    }
    this.output.error(
      reason === "hang"
        ? "The core stopped answering health checks and was stopped."
        : "The core exited unexpectedly.",
    );
    const dead = this.client;
    this.client = undefined;
    this.stopHealthChecks();
    if (dead) {
      await this.disposeClient(dead);
    }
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
    try {
      await this.ensureStarted();
    } catch (err) {
      this.output.error(`Restarting the core failed: ${toCoreError(err).message}`);
    }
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
    const client = this.client;
    if (!client?.isRunning() || !this.hasSessions()) {
      return;
    }
    let timer: NodeJS.Timeout | undefined;
    const timeout = new Promise<"timeout">((resolve) => {
      timer = setTimeout(() => resolve("timeout"), HEALTH_TIMEOUT_MS);
    });
    try {
      const outcome = await Promise.race([client.sendRequest(Methods.ping, {}), timeout]);
      if (outcome === "timeout" && this.client === client) {
        // Kill the hung process; the close handler would not run otherwise.
        this.intentionalStop = true;
        this.killProcess();
        await this.handleUnexpectedExit("hang");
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
