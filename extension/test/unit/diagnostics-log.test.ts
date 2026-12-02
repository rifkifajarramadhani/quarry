import { describe, expect, it } from "vitest";
import { DiagnosticsLog, redactStderr } from "../../src/core/diagnostics-log";

describe("diagnostics log redaction", () => {
  it("keeps known fields and drops strings carrying SQL, credentials, or server messages", () => {
    const line = JSON.stringify({
      timestamp: "2026-12-02T08:00:00.123Z",
      level: "DEBUG",
      target: "dbcored::server",
      fields: {
        message: "request handled",
        method: "db/execute",
        elapsed_us: 5,
        ok: true,
        sql: "SELECT sentinel_sql;",
        password: "db_sentinel_password",
        sshSecret: "ssh_sentinel_passphrase",
        host: "sensitive.example.internal",
        error: "server echoed a credential",
        profile_id: "/home/private/database.db",
      },
    });
    expect(redactStderr(line)).toEqual({
      timestamp: "2026-12-02T08:00:00.123Z",
      level: "DEBUG",
      target: "dbcored::server",
      message: "request handled",
      method: "db/execute",
      elapsed_us: 5,
      ok: true,
    });
    expect(redactStderr('{"fields":{"message":"SQL with a secret","method":"secret"}}')).toEqual({
      message: "[redacted stderr]",
    });
    expect(redactStderr("panic payload containing unstructured SQL")).toEqual({
      message: "[redacted stderr]",
    });
  });

  it("bounds retained lines and redacts truncated or oversized records", () => {
    const log = new DiagnosticsLog();
    const stream = log.stream(() => {});
    for (let line = 0; line <= 1_000; line++) {
      stream.write(`{"fields":{"message":"request handled","elapsed_us":${line}`);
      stream.write("}}\n");
    }
    stream.write("sensitive".repeat(1000));
    stream.end();
    const retained = log.recent();
    expect(retained).toHaveLength(1_000);
    expect(retained[0]?.["elapsed_us"]).toBe(2);
    expect(retained.at(-1)).toEqual({ message: "[redacted stderr]" });
  });
});
