import { Methods } from "../protocol/generated";

const MAX_LINES = 1_000;
const MAX_LINE_LENGTH = 8_192;
const LEVELS = new Set(["TRACE", "DEBUG", "INFO", "WARN", "ERROR"]);
const DRIVERS = new Set(["sqlite", "postgres", "mysql"]);
const TLS_MODES = new Set(["disable", "prefer", "require", "verify-ca", "verify-full"]);
const CODES = new Set([
  "AUTH_FAILED",
  "NETWORK",
  "TLS",
  "TIMEOUT",
  "SQL_ERROR",
  "CANCELLED",
  "SESSION_LOST",
  "INTERNAL",
]);
const METHODS = new Set<string>([
  ...Object.values(Methods),
  "initialize",
  "shutdown",
  "textDocument/completion",
  "textDocument/hover",
]);
const TARGETS = new Set([
  "dbcored",
  "dbcored::server",
  "dbcore_engine::session",
  "dbcore_engine::result_store",
  "dbcore_engine::spill",
  "dbcore_driver_sqlite",
  "dbcore_driver_mysql",
  "dbcore_driver_postgres",
  "dbcore_driver_postgres::connection",
]);
const MESSAGES = new Set([
  "initialized",
  "connected",
  "connection opened",
  "session opened",
  "session closed",
  "request handled",
  "request handler panicked",
  "core task panicked",
  "notification ignored",
  "session task panicked; closing the session",
  "postgres connection ended",
  "disconnect failed during shutdown",
  "cancelling after the sink stopped failed",
  "cancelling at the row cap failed",
  "cancelling at the row cap timed out",
  "storing rows failed",
  "evicted least recently used results",
  "spilling results to disk",
  "could not spill final result chunk; keeping it in memory",
  "could not open spill directory for final chunk; keeping it in memory",
  "could not remove the result spill directory",
  "removed stale result spill directories",
  "failed to encode an outgoing message",
  "stdout closed; stopping the writer",
  "stdout writer stopped; exiting",
  "stdin closed",
  "unreadable input frame; exiting",
]);

type LogLine = Record<string, string | number | boolean>;

function object(value: unknown): Record<string, unknown> {
  return typeof value === "object" && value !== null ? (value as Record<string, unknown>) : {};
}

export function redactStderr(line: string): LogLine {
  let entry: Record<string, unknown>;
  try {
    entry = object(JSON.parse(line));
  } catch {
    return { message: "[redacted stderr]" };
  }
  const fields = object(entry["fields"]);
  const safe: LogLine = { message: "[redacted stderr]" };
  for (const [key, value, allowed] of [
    ["level", entry["level"], LEVELS],
    ["target", entry["target"], TARGETS],
    ["message", fields["message"], MESSAGES],
    ["driver", fields["driver"], DRIVERS],
    ["tls", fields["tls"], TLS_MODES],
    ["code", fields["code"], CODES],
    ["method", fields["method"], METHODS],
  ] as const) {
    if (typeof value === "string" && allowed.has(value)) {
      safe[key] = value;
    }
  }
  const timestamp = entry["timestamp"];
  if (
    typeof timestamp === "string" &&
    /^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d{1,9})?Z$/.test(timestamp)
  ) {
    safe["timestamp"] = timestamp;
  }
  for (const key of ["elapsed_us", "protocol_version", "count", "removed"]) {
    const value = fields[key];
    if (typeof value === "number" && Number.isSafeInteger(value) && value >= 0) {
      safe[key] = value;
    }
  }
  if (typeof fields["ok"] === "boolean") {
    safe["ok"] = fields["ok"];
  }
  return safe;
}

export class DiagnosticsLog {
  private readonly lines: LogLine[] = [];

  recent(): LogLine[] {
    return this.lines.slice();
  }

  /** Each sidecar gets a fresh stream decoder. Store only redacted records. */
  stream(report: (line: LogLine) => void): { write(chunk: string): void; end(): void } {
    let pending = "";
    let oversized = false;

    const finish = () => {
      if (oversized || pending.trim()) {
        const line = oversized ? { message: "[redacted stderr]" } : redactStderr(pending);
        this.lines.push(line);
        if (this.lines.length > MAX_LINES) {
          this.lines.shift();
        }
        report(line);
      }
      pending = "";
      oversized = false;
    };
    return {
      write: (chunk) => {
        const fragments = chunk.split("\n");
        for (const [index, fragment] of fragments.entries()) {
          if (!oversized) {
            if (pending.length + fragment.length > MAX_LINE_LENGTH) {
              oversized = true;
              pending = "";
            } else {
              pending += fragment;
            }
          }
          if (index < fragments.length - 1) {
            finish();
          }
        }
      },
      end: finish,
    };
  }
}
