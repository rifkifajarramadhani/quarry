const assert = require("node:assert/strict");
const { readFile } = require("node:fs/promises");
const { join } = require("node:path");
const { setTimeout: delay } = require("node:timers/promises");
const { chromium } = require("playwright-core");
const vscode = require("vscode");

const TIMEOUT = 15_000;

async function waitFor(read, description) {
  const deadline = Date.now() + TIMEOUT;
  do {
    const value = await read();
    if (value) return value;
    await delay(50);
  } while (Date.now() < deadline);
  assert.fail(`Timed out waiting for ${description}`);
}

async function openEditor(content) {
  const document = await vscode.workspace.openTextDocument({ language: "sql", content });
  return vscode.window.showTextDocument(document);
}

async function run() {
  const root = process.env["QUARRY_SMOKE_ROOT"];
  assert(root);
  const workspace = join(root, "workspace");
  const debugPortFile = join(root, "user-data", "DevToolsActivePort");
  const port = await waitFor(async () => {
    try {
      return (await readFile(debugPortFile, "utf8")).split("\n")[0];
    } catch (error) {
      if (error.code === "ENOENT") return undefined;
      throw error;
    }
  }, "VS Code's Chromium debugging port");
  const browser = await chromium.connectOverCDP(`http://127.0.0.1:${port}`, { timeout: TIMEOUT });
  try {
    const window = await waitFor(
      () =>
        browser
          .contexts()
          .flatMap((context) => context.pages())
          .find((page) => page.url().includes("workbench.html")),
      "the VS Code workbench",
    );
    window.setDefaultTimeout(TIMEOUT);
    const grid = window.frameLocator("iframe.webview").frameLocator("iframe#active-frame");
    const cell = (name) => grid.locator('[role="gridcell"]').filter({ hasText: name });
    const runStatement = () => vscode.commands.executeCommand("dbclient.runStatement");

    const extension = vscode.extensions.getExtension("quarry-dev.quarry");
    assert(extension);
    assert(extension.extensionPath.startsWith(join(root, "extensions", "quarry-dev.quarry-")));
    const api = await extension.activate();
    assert.equal(api.corePid(), undefined, "activation should leave the sidecar stopped");

    const document = await vscode.workspace.openTextDocument(join(workspace, "smoke.sql"));
    const editor = await vscode.window.showTextDocument(document);
    const database = { path: join(workspace, "smoke.sqlite") };
    assert(await vscode.commands.executeCommand("dbclient.openSqlite", database));
    const completion = await waitFor(async () => {
      const response = await vscode.commands.executeCommand(
        "vscode.executeCompletionItemProvider",
        document.uri,
        new vscode.Position(0, 25),
      );
      return response?.items.find((item) => item.label === "smoke");
    }, "the SQLite table from Quarry's LSP");
    assert.equal(completion.label, "smoke");
    const hover = await vscode.commands.executeCommand(
      "vscode.executeHoverProvider",
      document.uri,
      new vscode.Position(0, 12),
    );
    assert(hover.some((item) => item.contents.some((part) => part.value.includes("TEXT"))));
    const lenses = await vscode.commands.executeCommand(
      "vscode.executeCodeLensProvider",
      document.uri,
    );
    assert.equal(lenses.length, 2, "there is a Run lens for each statement");
    await vscode.commands.executeCommand(lenses[0].command.command, ...lenses[0].command.arguments);

    await grid.getByTestId("data-grid-canvas").waitFor();
    await cell("<script>literal</script>").waitFor({ state: "attached" });
    await cell("NULL").first().waitFor({ state: "attached" });
    await grid.locator(".dvn-scroller").evaluate((node) => {
      node.scrollTop = node.scrollHeight;
    });
    await cell("205").waitFor({ state: "attached" });

    await vscode.window.showTextDocument(document);
    editor.selection = new vscode.Selection(1, 0, 1, document.lineAt(1).text.length);
    await runStatement();
    await grid
      .locator('[role="columnheader"]')
      .filter({ hasText: "selected" })
      .waitFor({ state: "attached" });
    await cell("99").waitFor({ state: "attached" });

    // Phase 1: Run File with multiple statements creates one tab per result set.
    await vscode.window.showTextDocument(document);
    await vscode.commands.executeCommand("dbclient.runFile");
    await grid.getByRole("tab", { name: "Result 1" }).waitFor();
    await grid.getByRole("tab", { name: "Result 2" }).waitFor();
    await grid.getByRole("tab", { name: "Result 2" }).click();
    await cell("99").waitFor({ state: "attached" });

    // Phase 1: Cancel stops a long-running SQLite query cleanly.
    const slow = await openEditor(
      "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 100000000) SELECT sum(x) FROM c;",
    );
    assert(await vscode.commands.executeCommand("dbclient.openSqlite", database));
    await vscode.window.showTextDocument(slow.document);
    await runStatement();
    await grid.getByRole("button", { name: "Cancel", exact: true }).waitFor();
    await vscode.commands.executeCommand("dbclient.cancelQuery");
    await grid.getByRole("alert").filter({ hasText: "CANCELLED" }).waitFor();

    // Phase 1: Query history was persisted to globalStorageUri.
    const historyPath = join(
      root,
      "user-data",
      "User",
      "globalStorage",
      "quarry-dev.quarry",
      "history.jsonl",
    );
    await waitFor(async () => {
      try {
        const text = await readFile(historyPath, "utf8");
        return text.includes("SELECT 99 AS selected");
      } catch {
        return false;
      }
    }, "query history persistence");

    const counter = await openEditor(
      "UPDATE counter SET executions = executions + 1 RETURNING executions;",
    );
    assert(await vscode.commands.executeCommand("dbclient.openSqlite", database));
    await runStatement();
    await grid.getByText(/^1 row[s]? in /).waitFor();

    const oldPid = api.corePid();
    assert(oldPid, "the packaged sidecar should be running");
    process.kill(oldPid, "SIGKILL");
    await grid.getByText("Result discarded", { exact: true }).waitFor();
    await waitFor(() => {
      const pid = api.corePid();
      return pid && pid !== oldPid;
    }, "a replacement sidecar");
    const prompt = window.getByRole("dialog", {
      name: /The Quarry core restarted and closed a session/,
    });
    await prompt.getByRole("button", { name: "Reconnect", exact: true }).click();
    await vscode.window.showTextDocument(counter.document);
    assert(
      await counter.edit((edit) => {
        edit.replace(
          counter.document.lineAt(0).range,
          "SELECT executions AS after_crash FROM counter;",
        );
      }),
    );
    await runStatement();
    await grid
      .locator('[role="columnheader"]')
      .filter({ hasText: "after_crash" })
      .waitFor({ state: "attached" });
    await cell(/^1$/).waitFor({ state: "attached" });

    const config = vscode.workspace.getConfiguration("dbclient.core");
    const setBinary = (path) => config.update("path", path, vscode.ConfigurationTarget.Global);
    const restart = () => vscode.commands.executeCommand("dbclient.restartCore");
    await setBinary(join(root, "broken-core"));
    await restart();
    assert.equal(api.corePid(), undefined, "a spawn failure must clear the sidecar");

    await setBinary(join(root, "silent-core"));
    const stuck = restart();
    const silentPid = await waitFor(() => api.corePid(), "the silent sidecar");
    await setBinary(undefined);
    await Promise.all([stuck, restart()]);
    assert(api.corePid() && api.corePid() !== silentPid, "restart must replace the timed-out core");
    assert.throws(() => process.kill(silentPid, 0), { code: "ESRCH" });
    process.stdout.write(
      "Packaged SQLite editor, paging, crash recovery, and startup checks passed.\n",
    );
  } finally {
    await browser.close();
  }
}

module.exports = { run };
