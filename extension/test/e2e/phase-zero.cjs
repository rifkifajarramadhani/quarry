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
    const cell = (name) => grid.locator("tbody td.cell").filter({ hasText: name });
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
    await runStatement();

    await cell("<script>literal</script>").waitFor();
    await cell("NULL").first().waitFor();
    await grid.locator("tbody tr").nth(199).waitFor();
    assert.equal(await grid.locator("tbody tr").count(), 200);
    await grid.getByRole("button", { name: "Next ›" }).click();
    await grid.getByText("Rows 201–205 of 205", { exact: true }).waitFor();
    await cell("205").waitFor();
    assert.equal(await grid.locator("tbody tr").count(), 5);

    await vscode.window.showTextDocument(document);
    editor.selection = new vscode.Selection(1, 0, 1, document.lineAt(1).text.length);
    await runStatement();
    await grid.getByRole("columnheader", { name: "selected", exact: true }).waitFor();
    await cell("99").waitFor();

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
    await grid.getByRole("columnheader", { name: "after_crash", exact: true }).waitFor();
    await cell(/^1$/).waitFor();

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
