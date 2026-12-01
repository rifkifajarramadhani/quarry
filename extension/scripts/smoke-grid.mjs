import assert from "node:assert/strict";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { chromium } from "playwright-core";

const bundle = new URL("../dist/webview/", import.meta.url);
const dir = await mkdtemp(join(tmpdir(), "quarry-grid-"));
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
<link rel="stylesheet" href="${new URL("grid.css", bundle)}">
</head><body class="vscode-dark"><div id="root"></div>
<script src="${new URL("grid.js", bundle)}"></script></body></html>`,
  );
  const page = await browser.newPage({ viewport: { width: 900, height: 500 } });
  const failures = [];
  page.on("pageerror", (error) => failures.push(error.message));
  await page.addInitScript(() => {
    const columns = [
      { name: "ID", typeName: "integer" },
      { name: "Payload", typeName: "text" },
    ];
    const state = {
      queryId: "query",
      status: "finished",
      statement: "SELECT synthetic rows",
      resultId: "first",
      columns,
      rowCount: 1_000_000,
      rowsAffected: null,
      elapsedMs: 12,
      truncated: true,
      error: null,
      pageSize: 200,
      results: [
        {
          resultId: "first",
          columns,
          rowCount: 1_000_000,
          statementIndex: 0,
          complete: true,
          truncated: true,
        },
        {
          resultId: "second",
          columns,
          rowCount: 1,
          statementIndex: 1,
          complete: true,
          truncated: false,
        },
      ],
      messages: ["Statement 1 · 1,000,000 rows · 12 ms"],
    };
    const outbox = [];
    window.quarryTestOutbox = outbox;
    Object.defineProperty(navigator, "clipboard", {
      value: {
        writeText: async (text) => {
          window.quarryTestCopied = text;
        },
        write: async ([item]) => {
          window.quarryTestCopied = await (await item.getType("text/plain")).text();
        },
      },
    });
    const send = (data) => window.postMessage(data, "*");
    window.acquireVsCodeApi = () => ({
      getState: () => JSON.parse(sessionStorage.getItem("grid") ?? "null"),
      setState: (value) => sessionStorage.setItem("grid", JSON.stringify(value)),
      postMessage: (message) => {
        outbox.push(message);
        if (message.type === "ready") {
          send({ type: "query", state });
        } else if (message.type === "fetchRows") {
          const totalKnown = message.resultId === "first" ? 1_000_000 : 1;
          const rows = Array.from(
            { length: Math.min(message.limit, totalKnown - message.offset) },
            (_, i) => [
              message.offset + i + 1,
              { preview: "<script>long payload</script>", len: 100_000, truncated: true },
            ],
          );
          send({ ...message, type: "rows", rows, totalKnown, complete: true });
        }
      },
    });
  });
  await page.goto(pathToFileURL(harness).href);
  await page.getByRole("tab", { name: "Result 1" }).click();
  await page.waitForFunction(() =>
    window.quarryTestOutbox.some(
      (message) =>
        message.type === "fetchRows" && message.resultId === "first" && message.offset === 0,
    ),
  );
  const canvas = page.locator(".grid-wrap canvas").first();
  await canvas.waitFor();
  const box = await canvas.boundingBox();
  assert(box && box.height > 100, "grid has a usable viewport");
  await page.locator('[role="gridcell"]').filter({ hasText: /^1$/ }).waitFor({ state: "attached" });
  await page
    .locator('[role="gridcell"]')
    .filter({ hasText: "<script>long payload</script>" })
    .first()
    .waitFor({ state: "attached" });
  await page.evaluate(() => {
    window.addEventListener("copy", (event) => {
      const copied = event.clipboardData?.getData("text/plain");
      const html = event.clipboardData?.getData("text/html");
      if (copied) window.quarryTestCopied = copied;
      window.quarryTestCopiedHtml = html ?? "";
    });
  });
  // Select column 1 (Payload) and copy; verify plain text intact and HTML stripped.
  await page.mouse.click(box.x + 240, box.y + 48);
  await page.locator('[role="gridcell"][aria-selected="true"]').waitFor({ state: "attached" });
  await page.keyboard.press("Control+c");
  await page
    .waitForFunction(() => window.quarryTestCopied !== undefined, undefined, { timeout: 2000 })
    .catch(async () => {
      const state = await page.evaluate(() => ({
        selected: document.querySelector('[role="gridcell"][aria-selected="true"]')?.textContent,
        focus: document.activeElement?.outerHTML.slice(0, 140),
        copied: window.quarryTestCopied,
      }));
      assert.fail(`Grid copy did not produce text: ${JSON.stringify(state)}`);
    });
  assert.equal(await page.evaluate(() => window.quarryTestCopied), "<script>long payload</script>");
  assert.equal(await page.evaluate(() => window.quarryTestCopiedHtml), "");
  await page.getByRole("button", { name: "Inspect cell" }).click();
  await page.waitForFunction(() =>
    window.quarryTestOutbox.some((message) => message.type === "inspect" && message.column === 1),
  );
  await page.getByRole("button", { name: "Widen selected column" }).click();
  await page.waitForFunction(() => {
    const state = JSON.parse(sessionStorage.getItem("grid") ?? "{}");
    return state.positions?.first?.widths?.[1] > 100;
  });
  await page.locator(".dvn-scroller").evaluate((node) => {
    node.scrollTop = node.scrollHeight;
  });
  await page.waitForFunction(() =>
    window.quarryTestOutbox.some(
      (message) => message.type === "fetchRows" && message.offset >= 999_000,
    ),
  );
  await page
    .locator('[role="gridcell"]')
    .filter({ hasText: /^1000000$/ })
    .waitFor({ state: "attached" });
  // Allow debounced scroll persistence to flush before reload.
  await page.waitForFunction(() => {
    const state = JSON.parse(sessionStorage.getItem("grid") ?? "{}");
    return state.positions?.first?.row >= 999_000;
  });
  assert(await page.getByText("Showing first 1,000,000 rows").isVisible());
  await page.getByRole("tab", { name: "Messages" }).click();
  assert(await page.getByText("Statement 1 · 1,000,000 rows · 12 ms").isVisible());
  await page.getByRole("tab", { name: "Result 1" }).click();
  await page.reload();
  await page.waitForFunction(() =>
    window.quarryTestOutbox.some(
      (message) =>
        message.type === "fetchRows" && message.resultId === "first" && message.offset >= 999_000,
    ),
  );
  await page.waitForFunction(() => {
    const scroller = document.querySelector(".dvn-scroller");
    return scroller && scroller.scrollTop > 1000;
  });
  for (const theme of ["vscode-light", "vscode-dark", "vscode-high-contrast"]) {
    await page.evaluate((themeClass) => {
      const foreground = themeClass === "vscode-light" ? "#202020" : "#ffffff";
      document.body.className = themeClass;
      document.body.style.setProperty("--vscode-foreground", foreground);
      document.body.style.setProperty(
        "--vscode-editor-background",
        themeClass === "vscode-light" ? "#ffffff" : "#202020",
      );
    }, theme);
    const scheme = await page.evaluate(() => getComputedStyle(document.body).colorScheme);
    assert.equal(scheme, theme === "vscode-light" ? "light" : "dark");
    assert(await canvas.isVisible(), `canvas stays visible in ${theme}`);
  }
  assert.deepEqual(failures, []);
  process.stdout.write(`Grid smoke passed for ${fileURLToPath(bundle)}\n`);
} finally {
  await browser.close();
  await rm(dir, { recursive: true, force: true });
}
