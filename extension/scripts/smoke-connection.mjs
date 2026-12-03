import assert from "node:assert/strict";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { chromium } from "playwright-core";

const bundle = new URL("../dist/webview/", import.meta.url);
const dir = await mkdtemp(join(tmpdir(), "quarry-conn-"));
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
<link rel="stylesheet" href="${new URL("connection.css", bundle)}">
</head><body class="vscode-dark"><div id="root"></div>
<script src="${new URL("connection.js", bundle)}"></script></body></html>`,
  );

  const page = await browser.newPage({ viewport: { width: 960, height: 760 } });
  const failures = [];
  page.on("pageerror", (error) => failures.push(error.message));

  await page.addInitScript(() => {
    const outbox = [];
    window.quarryTestOutbox = outbox;
    const send = (data) => window.postMessage(data, "*");
    window.acquireVsCodeApi = () => ({
      getState: () => JSON.parse(sessionStorage.getItem("conn") ?? "null"),
      setState: (value) => sessionStorage.setItem("conn", JSON.stringify(value)),
      postMessage: (message) => {
        outbox.push(message);
        if (message.type === "ready") {
          send({
            type: "init",
            payload: {
              mode: "create",
              draft: {
                driver: "postgres",
                label: "",
                group: "",
                environment: "dev",
                readOnly: false,
                sqlitePath: "",
                createIfMissing: false,
                host: "localhost",
                port: 5432,
                user: "",
                database: "",
                tlsMode: "prefer",
                caFile: "",
                clientCertFile: "",
                clientKeyFile: "",
                sshEnabled: false,
                sshHost: "",
                sshPort: 22,
                sshUser: "",
                sshAuth: "agent",
                sshPrivateKeyPath: "",
              },
              hasSavedPassword: false,
              hasSavedSshSecret: false,
              existingGroups: ["Production", "Staging"],
            },
          });
        } else if (message.type === "pickFile") {
          send({ type: "filePicked", field: message.field, path: "/workspace/sample.db" });
        } else if (message.type === "testConnection") {
          if (message.draft.host === "bad.host") {
            send({
              type: "testResult",
              requestId: message.requestId,
              ok: false,
              code: "AUTH_FAILED",
              message: "password authentication failed",
            });
          } else {
            send({
              type: "testResult",
              requestId: message.requestId,
              ok: true,
              serverVersion: "PostgreSQL 17.2",
              latencyMs: 9,
              tlsActive: true,
            });
          }
        } else if (message.type === "saveConnection") {
          send({
            type: "saved",
            profileId: "pg-saved-1",
            hasSavedPassword: Boolean(message.password),
            hasSavedSshSecret: Boolean(message.sshSecret),
          });
        }
      },
    });
  });

  await page.goto(pathToFileURL(harness).href);
  await page.getByRole("heading", { name: "New Connection" }).waitFor();

  // 1. Validation triggers when saving an empty form.
  await page.getByRole("button", { name: "Save Connection" }).click();
  await page.getByText("Enter a connection name.").waitFor();

  // 2. Parse URI populates fields, clears URI box, and NEVER writes password to vscode.setState.
  await page
    .getByLabel("Connection URI")
    .fill("postgres://alice:super-secret-uri-pw@db.example.com:5433/analytics?sslmode=verify-full");
  await page.getByRole("button", { name: "Parse URI" }).click();
  assert.equal(await page.getByLabel("Connection URI").inputValue(), "");
  assert.equal(await page.getByLabel("Host").inputValue(), "db.example.com");
  assert.equal(await page.getByLabel("Port").inputValue(), "5433");
  assert.equal(await page.getByLabel("User").inputValue(), "alice");
  assert.equal(await page.getByLabel("Database (optional)").inputValue(), "analytics");
  const persistedAfterUri = await page.evaluate(() => sessionStorage.getItem("conn") ?? "");
  assert(
    !persistedAfterUri.includes("super-secret-uri-pw"),
    "password leaked into vscode.setState",
  );

  // 3. Test Connection success and failure states.
  await page.getByRole("button", { name: "Test Connection" }).click();
  await page.getByText("PostgreSQL 17.2 · 9 ms · TLS encrypted").waitFor();

  await page.getByLabel("Host").fill("bad.host");
  await page.getByRole("button", { name: "Test Connection" }).click();
  await page.getByText("password authentication failed").waitFor();

  // 4. Save strips password from form state and updates saved indicator.
  await page.getByLabel("Host").fill("db.example.com");
  await page.getByRole("button", { name: "Save Connection" }).click();
  await page.getByText("Connection saved.").waitFor();
  assert.equal(await page.getByLabel("Password", { exact: true }).inputValue(), "");
  const persistedAfterSave = await page.evaluate(() => sessionStorage.getItem("conn") ?? "");
  assert(!persistedAfterSave.includes("super-secret-uri-pw"));

  // 5. Switch themes and verify light/dark/high-contrast.
  for (const theme of ["vscode-light", "vscode-dark", "vscode-high-contrast"]) {
    await page.evaluate((themeClass) => {
      document.body.className = themeClass;
    }, theme);
    const scheme = await page.evaluate(() => getComputedStyle(document.body).colorScheme);
    assert.equal(scheme, theme === "vscode-light" ? "light" : "dark");
  }

  assert.deepEqual(failures, []);
  process.stdout.write(`Connection Editor smoke passed for ${fileURLToPath(bundle)}\n`);
} finally {
  await browser.close();
  await rm(dir, { recursive: true, force: true });
}
