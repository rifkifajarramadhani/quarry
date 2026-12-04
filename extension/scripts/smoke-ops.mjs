import assert from "node:assert/strict";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import { chromium } from "playwright-core";

const bundle = new URL("../dist/webview/", import.meta.url);
const dir = await mkdtemp(join(tmpdir(), "quarry-ops-"));
const browser = await chromium.launch({
  executablePath: process.env["QUARRY_CHROMIUM"] || undefined,
  headless: true,
});

try {
  const harness = join(dir, "index.html");
  await writeFile(
    harness,
    `<!doctype html>
<html lang="en"><head><meta charset="utf-8">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src file:; script-src file:; img-src file: data:; font-src file:;">
<link rel="stylesheet" href="${new URL("ops.css", bundle)}">
</head><body class="vscode-dark"><div id="root"></div>
<script src="${new URL("ops.js", bundle)}"></script></body></html>`,
  );

  const page = await browser.newPage({ viewport: { width: 1020, height: 760 } });
  const failures = [];
  page.on("pageerror", (error) => failures.push(error.message));

  await page.addInitScript(() => {
    const outbox = [];
    window.quarryTestOutbox = outbox;
    const send = (data) => window.postMessage(data, "*");
    window.quarrySendFromHost = send;
    window.acquireVsCodeApi = () => ({
      getState: () => null,
      setState: () => {},
      postMessage: (message) => {
        outbox.push(message);
        if (message.type === "ready") {
          send({
            type: "init",
            context: {
              mode: "export",
              resultId: "r-1",
              rowCount: 42,
              columns: ["id", "name"],
              defaultTableName: "public.users",
            },
          });
        } else if (message.type === "runExport") {
          send({ type: "exportDone", rowsWritten: 42, targetPath: "/tmp/out.ndjson" });
        } else if (message.type === "pickImportFile") {
          send({
            type: "importPreview",
            sourcePath: "/tmp/users.csv",
            headers: ["id", "name"],
            rows: [
              ["1", "Ada"],
              ["2", "Grace"],
            ],
          });
        } else if (message.type === "startImport") {
          send({
            type: "jobUpdate",
            job: {
              jobId: "job-imp-1",
              jobKind: "import",
              status: "running",
              completed: 1,
              unit: "rows",
              message: "Imported 1 rows…",
            },
          });
        } else if (message.type === "cancelJob") {
          send({
            type: "jobUpdate",
            job: {
              jobId: message.jobId,
              jobKind: "import",
              status: "cancelled",
              completed: 1,
              unit: "rows",
              message: "Import cancelled",
            },
          });
        } else if (message.type === "pickBackupTarget") {
          send({ type: "backupTargetPicked", path: "/tmp/prod-backup.db" });
        } else if (message.type === "pickRestoreSource") {
          send({ type: "restoreSourcePicked", path: "/tmp/prod-backup.dump" });
        } else if (message.type === "startBackup") {
          send({
            type: "jobUpdate",
            job: {
              jobId: "job-bak-1",
              jobKind: "backup",
              status: "finished",
              completed: 64,
              total: 64,
              unit: "pages",
              bytesWritten: 262144,
              targetPath: message.targetPath,
              message: "SQLite backup saved (262144 bytes, 64 pages)",
            },
          });
        } else if (message.type === "startRestore") {
          send({
            type: "jobUpdate",
            job: {
              jobId: "job-res-1",
              jobKind: "restore",
              status: "finished",
              completed: 2,
              unit: "steps",
              message: "PostgreSQL restore completed",
            },
          });
        } else if (message.type === "saveQuery") {
          send({
            type: "historyData",
            profiles: [{ id: "p1", label: "Local SQLite", driver: "sqlite" }],
            history: [
              {
                timestamp: "2026-01-02T03:04:05.000Z",
                profileId: "p1",
                profileLabel: "Local SQLite",
                sql: "SELECT * FROM users;",
                elapsedMs: 12,
                rowCount: 2,
                status: "success",
              },
            ],
            savedQueries: [
              {
                id: "sq-1",
                name: message.name,
                sql: message.sql,
                profileId: "p1",
                profileLabel: "Local SQLite",
                pinned: true,
                createdAt: "2026-01-02T03:04:05.000Z",
                updatedAt: "2026-01-02T03:04:05.000Z",
              },
            ],
          });
        }
      },
    });
  });

  await page.goto(pathToFileURL(harness).href);

  // 1. Export Options mode
  await page.getByRole("heading", { name: "Export Result" }).waitFor();
  await page.getByRole("tab", { name: "JSON / NDJSON" }).click();
  await page.getByLabel(/Newline-delimited JSON/).check();
  await page.getByRole("button", { name: /Choose File & Export/ }).click();
  await page.getByText("Exported 42 rows to /tmp/out.ndjson.").waitFor();

  // 2. Data Import Wizard mode
  await page.evaluate(() => {
    window.quarrySendFromHost({
      type: "init",
      context: {
        mode: "import",
        profileId: "p1",
        profileLabel: "Local SQLite",
        driver: "sqlite",
        path: ["main", "users"],
        tableName: "main.users",
        columns: [
          { name: "id", dataType: "INTEGER", nullable: false },
          { name: "name", dataType: "TEXT", nullable: false },
        ],
        readOnly: false,
      },
    });
  });
  await page.getByRole("heading", { name: "Import Data into main.users" }).waitFor();
  await page.getByRole("button", { name: "Browse File…" }).click();
  await page.getByText("2. Column Mapping").waitFor();
  await page.getByRole("button", { name: /Start Import \(2 columns\)/ }).click();
  await page.getByRole("button", { name: "Cancel Job" }).click();
  await page.getByText("Job cancelled").waitFor();

  // 3. Backup & Restore mode
  await page.evaluate(() => {
    window.quarrySendFromHost({
      type: "init",
      context: {
        mode: "backup",
        profileId: "p1",
        profileLabel: "Local SQLite",
        driver: "sqlite",
        readOnly: false,
        sourceSummary: "/tmp/local.db",
        sourceSizeBytes: 600 * 1024 * 1024,
        largeDbWarning: "Source database is 600.0 MiB.",
        supportsBackup: true,
        supportsRestore: false,
        restoreNote: "SQLite backups are self-contained database files.",
      },
    });
  });
  await page.getByRole("heading", { name: /Backup & Restore: Local SQLite/ }).waitFor();
  await page.getByText("Source database is 600.0 MiB.").waitFor();
  await page.getByRole("button", { name: "Choose Destination…" }).click();
  await page.getByRole("button", { name: "Start Backup" }).click();
  await page.getByText("SQLite backup saved (262144 bytes, 64 pages)").waitFor();

  // 3b. PostgreSQL Backup & Restore mode (read-only lock + writable restore)
  await page.evaluate(() => {
    window.quarrySendFromHost({
      type: "init",
      context: {
        mode: "backup",
        profileId: "p-pg-ro",
        profileLabel: "Prod Postgres",
        driver: "postgres",
        readOnly: true,
        sourceSummary: "pg.internal:5432/prod",
        supportsBackup: true,
        supportsRestore: true,
      },
    });
  });
  await page.getByText("This profile is marked read-only. Restore is disabled").waitFor();
  assert.equal(await page.getByRole("button", { name: "Browse Archive…" }).isDisabled(), true);
  assert.equal(await page.getByRole("button", { name: "Restore Database…" }).isDisabled(), true);

  await page.evaluate(() => {
    window.quarrySendFromHost({
      type: "init",
      context: {
        mode: "backup",
        profileId: "p-pg-rw",
        profileLabel: "Staging Postgres",
        driver: "postgres",
        readOnly: false,
        sourceSummary: "pg.internal:5432/staging",
        supportsBackup: true,
        supportsRestore: true,
      },
    });
  });
  await page.getByRole("button", { name: "Browse Archive…" }).click();
  await page.getByRole("button", { name: "Restore Database…" }).click();
  await page.getByText("PostgreSQL restore completed").waitFor();

  // 4. Query History & Saved Queries mode
  await page.evaluate(() => {
    window.quarrySendFromHost({
      type: "init",
      context: {
        mode: "history",
        initialTab: "history",
        profiles: [{ id: "p1", label: "Local SQLite", driver: "sqlite" }],
        history: [
          {
            timestamp: "2026-01-02T03:04:05.000Z",
            profileId: "p1",
            profileLabel: "Local SQLite",
            sql: "SELECT * FROM users;",
            elapsedMs: 12,
            rowCount: 2,
            status: "success",
          },
          {
            timestamp: "2026-01-02T03:05:05.000Z",
            profileId: "p1",
            profileLabel: "Local SQLite",
            sql: "SELECT * FROM missing_tbl;",
            elapsedMs: 3,
            rowCount: 0,
            status: "error",
          },
        ],
        savedQueries: [],
      },
    });
  });
  await page.getByRole("heading", { name: "Query History & Saved Queries" }).waitFor();
  await page.getByLabel("Filter by status").selectOption("error");
  await page.getByText("SELECT * FROM missing_tbl;").first().waitFor();
  await page.getByLabel("Filter by status").selectOption("all");
  await page.getByLabel("Save as Reusable Query").fill("All users");
  await page.getByRole("button", { name: "Save Query" }).click();
  await page.getByRole("tab", { name: /Saved Queries/ }).click();
  await page.getByText("★ All users").waitFor();

  // 5. Verify themes (light, dark, high-contrast)
  for (const theme of ["vscode-light", "vscode-dark", "vscode-high-contrast"]) {
    await page.evaluate((themeClass) => {
      document.body.className = themeClass;
    }, theme);
    const scheme = await page.evaluate(() => getComputedStyle(document.body).colorScheme);
    assert.equal(scheme, theme === "vscode-light" ? "light" : "dark");
  }

  assert.deepEqual(failures, []);
  process.stdout.write("ops workspace smoke passed\n");
} finally {
  await browser.close();
  await rm(dir, { recursive: true, force: true });
}
