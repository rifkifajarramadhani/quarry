import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdir, mkdtemp, readdir, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { fileURLToPath } from "node:url";
import {
  downloadAndUnzipVSCode,
  resolveCliArgsFromVSCodeExecutablePath,
  runTests,
} from "@vscode/test-electron";

const vsix = process.argv[2];
assert(vsix && process.argv.length === 3, "usage: smoke-vsix.mjs <path-to-linux-x64.vsix>");

const root = await mkdtemp(join(tmpdir(), "quarry-vsix-"));
try {
  const extensions = join(root, "extensions");
  const userData = join(root, "user-data");
  const workspace = join(root, "workspace");
  const profileFlags = [`--extensions-dir=${extensions}`, `--user-data-dir=${userData}`];
  await mkdir(workspace);
  await writeFile(
    join(workspace, "smoke.sql"),
    "SELECT n, label FROM smoke ORDER BY n;\nSELECT 99 AS selected;\n",
  );
  await writeFile(join(root, "broken-core"), "#!/missing-quarry-smoke-interpreter\n", {
    mode: 0o755,
  });
  await writeFile(join(root, "silent-core"), "#!/bin/sh\nexec sleep 60\n", { mode: 0o755 });

  const db = new DatabaseSync(join(workspace, "smoke.sqlite"));
  try {
    db.exec(`
      CREATE TABLE smoke (n INTEGER PRIMARY KEY, label TEXT);
      WITH RECURSIVE seq(n) AS (VALUES (1) UNION ALL SELECT n + 1 FROM seq WHERE n < 205)
      INSERT INTO smoke SELECT n, CASE n WHEN 1 THEN '<script>literal</script>' END FROM seq;
      CREATE TABLE counter (executions INTEGER);
      INSERT INTO counter VALUES (0);
    `);
  } finally {
    db.close();
  }

  const vscodeExecutablePath =
    process.env["QUARRY_VSCODE_EXECUTABLE"] ??
    (await downloadAndUnzipVSCode({
      version: "1.95.3",
      cachePath: fileURLToPath(new URL("../.vscode-test", import.meta.url)),
    }));
  const [cli, ...args] = resolveCliArgsFromVSCodeExecutablePath(vscodeExecutablePath, {
    reuseMachineInstall: true,
  });
  execFileSync(cli, [...args, ...profileFlags, "--install-extension", resolve(vsix)], {
    stdio: "inherit",
    timeout: 60_000,
  });

  const installs = (await readdir(extensions)).filter((name) =>
    name.startsWith("quarry-dev.quarry-"),
  );
  assert.equal(installs.length, 1, "expected one VSIX installation");
  // Point test mode at the installed extension so its PID test hook is available.
  await runTests({
    vscodeExecutablePath,
    extensionDevelopmentPath: join(extensions, installs[0]),
    extensionTestsPath: fileURLToPath(new URL("../test/e2e/phase-zero.cjs", import.meta.url)),
    extensionTestsEnv: {
      QUARRY_SMOKE_ROOT: root,
      ELECTRON_RUN_AS_NODE: undefined,
    },
    launchArgs: [
      workspace,
      ...profileFlags,
      "--remote-debugging-port=0",
      "--disable-gpu",
      "--disable-telemetry",
    ],
  });
} finally {
  await rm(root, { recursive: true, force: true });
}
