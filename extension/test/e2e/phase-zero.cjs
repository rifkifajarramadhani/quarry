const assert = require("node:assert/strict");
const { execFileSync } = require("node:child_process");
const { readFile } = require("node:fs/promises");
const { join } = require("node:path");
const { setTimeout: delay } = require("node:timers/promises");
const { chromium } = require("playwright-core");
const vscode = require("vscode");

const { publisher, name } = require("../../package.json");
const EXTENSION_ID = process.env["QUARRY_EXTENSION_ID"] || `${publisher}.${name}`;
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

    const extension = vscode.extensions.getExtension(EXTENSION_ID);
    assert(extension);
    assert(extension.extensionPath.startsWith(join(root, "extensions", `${EXTENSION_ID}-`)));
    const api = await extension.activate();
    assert.equal(api.corePid(), undefined, "activation should leave the sidecar stopped");

    await window.locator(".activitybar [aria-label^='Quarry']").first().click();
    const sidebar = window.locator(".sidebar");
    await sidebar.getByRole("button", { name: "Open SQLite Database…" }).waitFor();
    assert.equal(api.corePid(), undefined, "opening the sidebar must leave the sidecar stopped");

    const document = await vscode.workspace.openTextDocument(join(workspace, "smoke.sql"));
    await vscode.window.showTextDocument(document);
    const database = { path: join(workspace, "smoke.sqlite") };
    const smokeProfile = await vscode.commands.executeCommand("dbclient.openSqlite", database);
    assert(smokeProfile);

    const connection = sidebar.getByRole("treeitem", { name: /smoke\.sqlite/ });
    await connection.hover();
    await connection.getByRole("button", { name: "New Query" }).click();
    await waitFor(() => {
      const query = vscode.window.activeTextEditor?.document;
      return query?.isUntitled && query.languageId === "sql" && query.getText() === "";
    }, "a blank SQL editor from the connection");
    await window
      .locator(".statusbar")
      .getByText(/smoke\.sqlite · dev/)
      .waitFor();

    await connection.click();
    await connection.press("ArrowRight");
    const view = sidebar.getByRole("treeitem", { name: 'Preview "rows"' });
    await view.hover();
    await view.getByRole("button", { name: "Browse Rows" }).click();
    await cell(/^quarry-preview$/).waitFor({ state: "attached" });
    assert.equal(
      vscode.window.activeTextEditor?.document.getText(),
      'SELECT * FROM "main"."Preview ""rows""" LIMIT 200;',
    );

    // Table Data View tabs hold one result each and release it on close.
    // Wait for each tab to load: opening the next one hides it.
    for (const [index, table] of ["smoke", "counter"].entries()) {
      await api.openTableView(smokeProfile, ["main", table], false);
      await waitFor(
        () => api.tableViewResultIds().length === index + 1,
        `a result for the ${table} Table Data View`,
      );
    }
    const tableResults = api.tableViewResultIds();
    for (const resultId of tableResults) {
      assert(await api.isResultLive(resultId), "an open tab's result must stay live");
    }
    await vscode.commands.executeCommand("workbench.action.closeAllEditors");
    assert.deepEqual(api.tableViewResultIds(), []);
    await waitFor(async () => {
      const live = await Promise.all(tableResults.map((id) => api.isResultLive(id)));
      return live.every((isLive) => !isLive);
    }, "the core to release closed Table Data View results");

    await vscode.window.showTextDocument(document);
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
    // A compact workbench can virtualize the second row out of the first viewport.
    await grid.locator(".dvn-scroller").evaluate((node) => {
      node.scrollTop = 160;
    });
    await cell("NULL").first().waitFor({ state: "attached" });
    await grid.locator(".dvn-scroller").evaluate((node) => {
      node.scrollTop = node.scrollHeight;
    });
    await cell("205").waitFor({ state: "attached" });

    const editor = await vscode.window.showTextDocument(document);
    editor.selection = new vscode.Selection(1, 0, 1, document.lineAt(1).text.length);
    await window.locator(".editor-actions [aria-label^='Run Statement / Selection']").click();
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
      EXTENSION_ID,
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

    // A production profile must ask before executing an unqualified UPDATE.
    const counter = await openEditor(
      "UPDATE counter SET executions = executions + 1 RETURNING executions;",
    );
    const profile = await vscode.commands.executeCommand("dbclient.openSqlite", database);
    assert(profile);
    await api.saveProfile({ ...profile, environment: "production" });
    // VS Code disables blocking dialogs in extension test mode. Record the
    // prompt at the adapter, and exercise both choices through the real core.
    let approve = false;
    const confirmations = [];
    api.setConfirmationHandler(async (message, action, detail) => {
      confirmations.push({ message, action, detail });
      return approve;
    });
    await runStatement();
    assert.match(confirmations.at(-1).message, /Run potentially destructive SQL .*production/);
    assert.equal(confirmations.at(-1).action, "Run SQL");
    approve = true;
    await runStatement();
    assert.equal(confirmations.filter((prompt) => prompt.action === "Run SQL").length, 2);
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

    await vscode.commands.executeCommand("dbclient.beginTransaction");
    const warning = window.getByText("Transaction open", { exact: true });
    await warning.waitFor();
    await openEditor("SELECT 1");
    await warning.waitFor();
    approve = false;
    await vscode.commands.executeCommand("dbclient.restartCore");
    assert.equal(confirmations.at(-1).action, "Restart and Roll Back");
    await warning.waitFor();
    await vscode.window.showTextDocument(counter.document);
    await vscode.commands.executeCommand("dbclient.rollbackTransaction");
    await warning.waitFor({ state: "hidden" });

    const sshPort = Number(process.env["QUARRY_SMOKE_SSH_PORT"]);
    if (sshPort) {
      const ssh = {
        id: "smoke-ssh",
        label: "SSH fixture",
        driver: "postgres",
        environment: "dev",
        config: {
          host: "127.0.0.1",
          port: 5432,
          user: "quarry",
          database: "quarry",
          tls: { mode: "disable" },
        },
        ssh: { host: "127.0.0.1", port: sshPort, user: "quarry_ssh", authentication: "password" },
      };
      await api.saveProfile(ssh, "test-only-database-password", "test-only-ssh-password");
      const testConnection = () =>
        vscode.commands.executeCommand("dbclient.testConnection", { profile: ssh });
      await testConnection();
      assert.equal(confirmations.at(-1).action, "Trust SSH Host Key");
      assert.match(confirmations.at(-1).detail, /SHA256:[A-Za-z0-9+/]{43}/);
      approve = true;
      await testConnection();
      const tunneled = await openEditor("SELECT 42 AS via_ssh");
      await api.bindEditor(tunneled.document.uri, ssh.id);
      await runStatement();
      await cell(/^42$/).waitFor({ state: "attached" });
      assert.equal(
        confirmations.filter((prompt) => prompt.action === "Trust SSH Host Key").length,
        2,
      );
      const container = process.env["QUARRY_SMOKE_SSH_CONTAINER"];
      assert(container && /^[a-f0-9]{64}$/.test(container));
      execFileSync("docker", ["stop", "--time", "0", container], { timeout: 10_000 });
      await grid.getByText("Result discarded", { exact: true }).waitFor();
      // A new Run must try to connect, even though the fixture is now offline.
      // A stale session ID would instead produce a session-lost execution error.
      await runStatement();
      await grid
        .getByRole("alert")
        .filter({ hasText: "Could not connect to SSH fixture" })
        .waitFor();
    }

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
      "Packaged explorer, editor, query safeguards, completion, and lifecycle checks passed.\n",
    );
  } finally {
    await browser.close();
  }
}

module.exports = { run };
