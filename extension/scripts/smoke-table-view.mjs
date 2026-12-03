import assert from "node:assert/strict";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { chromium } from "playwright-core";

const bundle = new URL("../dist/webview/", import.meta.url);
const dir = await mkdtemp(join(tmpdir(), "quarry-tv-"));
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
<link rel="stylesheet" href="${new URL("table-view.css", bundle)}">
</head><body class="vscode-dark"><div id="root"></div>
<script src="${new URL("table-view.js", bundle)}"></script></body></html>`,
  );

  const page = await browser.newPage({ viewport: { width: 1100, height: 700 } });
  const failures = [];
  page.on("pageerror", (error) => failures.push(error.message));

  await page.addInitScript(() => {
    const outbox = [];
    let querySeq = 0;
    window.quarryTestOutbox = outbox;
    const send = (data) => window.postMessage(data, "*");
    window.acquireVsCodeApi = () => ({
      getState: () => JSON.parse(sessionStorage.getItem("tv") ?? "null"),
      setState: (value) => sessionStorage.setItem("tv", JSON.stringify(value)),
      postMessage: (message) => {
        outbox.push(message);
        if (message.type === "ready") {
          send({
            type: "init",
            payload: {
              title: "public.users",
              path: ["app", "public", "users"],
              driver: "postgres",
              profileLabel: "Local PG",
              environment: "dev",
              readOnly: false,
              isView: false,
              pageSize: 200,
            },
          });
        } else if (message.type === "browse") {
          querySeq += 1;
          const resultId = `r-${querySeq}`;
          const wherePart = message.filters.length
            ? ` WHERE "${message.filters[0].column}" = '${message.filters[0].value ?? ""}'`
            : "";
          const orderPart = message.sort.length
            ? ` ORDER BY "${message.sort[0].column}" ${message.sort[0].descending ? "DESC" : "ASC"}`
            : "";
          send({
            type: "query",
            state: {
              queryId: `q-${querySeq}`,
              status: "finished",
              sql: `SELECT * FROM "public"."users"${wherePart}${orderPart} LIMIT ${message.limit}`,
              resultId,
              columns: [
                { name: "id", typeName: "int4", isPrimaryKey: true },
                { name: "name", typeName: "text" },
                { name: "meta", typeName: "jsonb" },
              ],
              rowCount: 2,
              elapsedMs: 4,
              truncated: false,
              error: null,
            },
          });
        } else if (message.type === "fetchRows") {
          send({
            type: "rows",
            requestId: message.requestId,
            resultId: message.resultId,
            offset: message.offset,
            rows: [
              [1, "Alice", '{"role":"admin"}'],
              [2, "Bob", '{"role":"user"}'],
            ],
            totalKnown: 2,
            complete: true,
          });
        } else if (message.type === "fetchCell") {
          send({
            type: "cellDetail",
            detail: {
              resultId: message.resultId,
              row: message.row,
              column: message.column,
              columnName: "meta",
              typeName: "jsonb",
              cell: { text: '{"role":"admin"}', binary: false, len: 16, truncated: false },
            },
          });
        } else if (message.type === "planEdits") {
          send({
            type: "editPlan",
            plan: {
              statements: [
                'UPDATE "public"."users" SET "name" = NULL WHERE "id" = 1;',
                'INSERT INTO "public"."users" ("id", "name", "meta") VALUES (NULL, NULL, NULL);',
              ],
              destructive: false,
              summary: { inserts: 1, updates: 1, deletes: 0 },
            },
          });
        } else if (message.type === "applyEdits") {
          send({
            type: "editApplied",
            result: { inserted: 1, updated: 1, deleted: 0, elapsedMs: 6 },
          });
        }
      },
    });
  });

  await page.goto(pathToFileURL(harness).href);
  await page.getByText("public.users").waitFor();
  await page.waitForFunction(() =>
    window.quarryTestOutbox.some((m) => m.type === "fetchRows" && m.resultId === "r-1"),
  );

  // 1. Add a visual filter chip and verify browse RPC is sent with structured filter.
  await page.getByLabel("Filter column").selectOption("name");
  await page.getByLabel("Filter value").fill("Alice");
  await page.getByRole("button", { name: "+ Filter" }).click();
  await page.getByText("name = Alice").waitFor();
  await page.waitForFunction(() =>
    window.quarryTestOutbox.some(
      (m) => m.type === "browse" && m.filters.length === 1 && m.filters[0].value === "Alice",
    ),
  );

  // 2. Open SQL preview popover and click "Open SQL in Editor".
  await page.getByRole("button", { name: "SQL", exact: true }).click();
  await page
    .getByText('SELECT * FROM "public"."users" WHERE "name" = \'Alice\' LIMIT 200')
    .waitFor();
  await page.getByRole("button", { name: "Open SQL in Editor" }).click();
  await page.waitForFunction(() =>
    window.quarryTestOutbox.some((m) => m.type === "openSqlInEditor"),
  );

  // 3. Open Cell Inspector, click a cell in the canvas, verify formatted JSON renders.
  await page.getByRole("button", { name: "Inspector" }).click();
  const canvas = page.locator(".tv-grid-pane canvas").first();
  const box = await canvas.boundingBox();
  assert(box && box.width > 100 && box.height > 80);
  await page.mouse.click(box.x + 260, box.y + 48);
  await page.getByText("Formatted JSON").waitFor();
  await page.getByText('"role": "admin"').waitFor();

  // 4. Inline editing: Set NULL on selected cell, + Add Row, Review SQL & Apply modal.
  await page.getByRole("button", { name: "Set NULL" }).click();
  await page.getByRole("button", { name: "+ Add Row" }).click();
  await page.getByRole("button", { name: "Review SQL & Apply (2)" }).click();
  await page.getByRole("dialog", { name: "Review SQL & Apply Changes" }).waitFor();
  await page.getByText('UPDATE "public"."users" SET "name" = NULL WHERE "id" = 1;').waitFor();
  await page.getByRole("button", { name: "Apply Changes" }).click();
  await page.getByText("Applied 1 inserts, 1 updates, 0 deletes in 6 ms.").waitFor();

  // 5. Verify theme switching.
  for (const theme of ["vscode-light", "vscode-dark", "vscode-high-contrast"]) {
    await page.evaluate((themeClass) => {
      document.body.className = themeClass;
    }, theme);
    const scheme = await page.evaluate(() => getComputedStyle(document.body).colorScheme);
    assert.equal(scheme, theme === "vscode-light" ? "light" : "dark");
  }

  assert.deepEqual(failures, []);
  process.stdout.write(`Table Data View smoke passed for ${fileURLToPath(bundle)}\n`);
} finally {
  await browser.close();
  await rm(dir, { recursive: true, force: true });
}
