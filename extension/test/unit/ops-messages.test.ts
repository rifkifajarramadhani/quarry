import { describe, expect, it } from "vitest";
import { parseOpsWebviewToHost } from "../../src/shared/ops-messages";

describe("parseOpsWebviewToHost", () => {
  it("accepts valid export, import, backup/restore, and history messages", () => {
    expect(parseOpsWebviewToHost({ type: "ready" })).toEqual({ type: "ready" });
    expect(
      parseOpsWebviewToHost({
        type: "runExport",
        format: "csv",
        options: { csvDelimiter: ";", csvIncludeHeader: true, csvQuoteAll: false },
      }),
    ).toEqual({
      type: "runExport",
      format: "csv",
      options: { csvDelimiter: ";", csvIncludeHeader: true, csvQuoteAll: false },
    });
    expect(
      parseOpsWebviewToHost({
        type: "startImport",
        sourcePath: "/tmp/in.csv",
        format: "csv",
        mapping: [{ sourceColumn: "name", targetColumn: "name" }],
        options: { delimiter: ",", hasHeader: true, batchSize: 500 },
      }),
    ).toBeDefined();
    expect(parseOpsWebviewToHost({ type: "startBackup", targetPath: "/tmp/out.db" })).toEqual({
      type: "startBackup",
      targetPath: "/tmp/out.db",
    });
    expect(parseOpsWebviewToHost({ type: "startRestore", sourcePath: "/tmp/in.dump" })).toEqual({
      type: "startRestore",
      sourcePath: "/tmp/in.dump",
    });
    expect(parseOpsWebviewToHost({ type: "cancelJob", jobId: "j-1" })).toEqual({
      type: "cancelJob",
      jobId: "j-1",
    });
    expect(
      parseOpsWebviewToHost({
        type: "saveQuery",
        name: "Top customers",
        sql: "SELECT * FROM customers",
        profileId: "p-1",
        pinned: true,
      }),
    ).toEqual({
      type: "saveQuery",
      name: "Top customers",
      sql: "SELECT * FROM customers",
      profileId: "p-1",
      pinned: true,
    });
  });

  it("rejects unknown, malformed, or out-of-range messages", () => {
    expect(parseOpsWebviewToHost(null)).toBeUndefined();
    expect(parseOpsWebviewToHost({ type: "unknown" })).toBeUndefined();
    expect(
      parseOpsWebviewToHost({ type: "runExport", format: "xml", options: {} }),
    ).toBeUndefined();
    expect(
      parseOpsWebviewToHost({
        type: "runExport",
        format: "sql",
        options: { sqlBatchSize: 0 },
      }),
    ).toBeUndefined();
    expect(parseOpsWebviewToHost({ type: "cancelJob", jobId: "" })).toBeUndefined();
    expect(parseOpsWebviewToHost({ type: "openSql", sql: "SELECT 1" })).toBeUndefined();
  });
});
