import type { ErrorCode } from "../protocol/generated";

export type CoreErrorCode = ErrorCode | "CORE_UNAVAILABLE";

const KNOWN_CODES: ReadonlySet<string> = new Set<ErrorCode>([
  "AUTH_FAILED",
  "NETWORK",
  "TLS",
  "TIMEOUT",
  "SQL_ERROR",
  "CANCELLED",
  "CONFIRMATION_REQUIRED",
  "SSH_HOST_UNTRUSTED",
  "SSH_HOST_KEY_CHANGED",
  "SESSION_LOST",
  "INTERNAL",
  "INVALID_PARAMS",
  "NOT_FOUND",
  "UNSUPPORTED_PROTOCOL",
  "METHOD_NOT_FOUND",
]);

/** A failure from the core with its stable code. Branch on `code`. */
export class CoreError extends Error {
  constructor(
    message: string,
    readonly code: CoreErrorCode,
    readonly position: number | null = null,
    readonly sqlstate: string | null = null,
    readonly sshFingerprint?: string,
  ) {
    super(message);
    this.name = "CoreError";
  }
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

/**
 * Converts a rejected `sendRequest` (a JSON-RPC `ResponseError`, a closed
 * connection, or anything else) into a `CoreError`.
 */
export function toCoreError(err: unknown): CoreError {
  if (err instanceof CoreError) {
    return err;
  }
  if (isRecord(err)) {
    const message = typeof err["message"] === "string" ? err["message"] : "Unknown core error";
    const data = err["data"];
    if (isRecord(data) && typeof data["code"] === "string") {
      const code = KNOWN_CODES.has(data["code"]) ? (data["code"] as ErrorCode) : "INTERNAL";
      const position = typeof data["position"] === "number" ? data["position"] : null;
      const sqlstate = typeof data["sqlstate"] === "string" ? data["sqlstate"] : null;
      const fingerprint = data["sshFingerprint"];
      return new CoreError(
        message,
        code,
        position,
        sqlstate,
        typeof fingerprint === "string" && /^SHA256:[a-zA-Z0-9+/]{43}$/.test(fingerprint)
          ? fingerprint
          : undefined,
      );
    }
    return new CoreError(message, "CORE_UNAVAILABLE");
  }
  return new CoreError(String(err), "CORE_UNAVAILABLE");
}
