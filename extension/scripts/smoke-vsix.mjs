import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdir, mkdtemp, readdir, readFile, rm, writeFile } from "node:fs/promises";
import { connect } from "node:net";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import {
  downloadAndUnzipVSCode,
  resolveCliArgsFromVSCodeExecutablePath,
  runTests,
} from "@vscode/test-electron";

const { publisher, name } = JSON.parse(
  await readFile(new URL("../package.json", import.meta.url), "utf8"),
);
const extensionId = `${publisher}.${name}`;

const vsix = process.argv[2];
assert(vsix && process.argv.length === 3, "usage: smoke-vsix.mjs <path-to-linux-x64.vsix>");

const docker = (args) => execFileSync("docker", args, { encoding: "utf8", timeout: 90_000 }).trim();

async function waitForSsh(port) {
  const deadline = Date.now() + 30_000;
  while (Date.now() < deadline) {
    const ready = await new Promise((resolve) => {
      const socket = connect(port, "127.0.0.1");
      socket.setTimeout(500);
      socket.on("timeout", () => socket.destroy());
      socket.on("error", () => resolve(false));
      socket.on("close", () => resolve(false));
      socket.once("data", (banner) => {
        resolve(banner.toString().startsWith("SSH-"));
        socket.destroy();
      });
    });
    if (ready) return;
    await delay(100);
  }
  throw new Error("Disposable SSH server did not start.");
}

let bastion;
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
      CREATE VIEW "Preview ""rows""" AS SELECT 'quarry-preview' AS sample;
    `);
  } finally {
    db.close();
  }

  let sshPort;
  if (process.env["QUARRY_SMOKE_SSH"] === "1") {
    bastion = docker([
      "run",
      "--detach",
      "--publish",
      "127.0.0.1::22",
      "--env",
      "POSTGRES_USER=quarry",
      "--env",
      "POSTGRES_PASSWORD=test-only-database-password",
      "--entrypoint",
      "/bin/sh",
      "postgres:17-alpine",
      "-ec",
      `
        apk add --no-cache openssh-server openssh-keygen >/dev/null
        adduser -D -s /bin/sh quarry_ssh
        echo 'quarry_ssh:test-only-ssh-password' | chpasswd
        ssh-keygen -A
        docker-entrypoint.sh postgres -c listen_addresses=127.0.0.1 &
        until pg_isready -q -h 127.0.0.1 -U quarry; do sleep 0.1; done
        exec /usr/sbin/sshd -D -e -o PasswordAuthentication=yes -o AllowTcpForwarding=local
      `,
    ]);
    sshPort = Number(docker(["port", bastion, "22/tcp"]).split(":").at(-1));
    assert(sshPort, "expected a published SSH port");
    await waitForSsh(sshPort);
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

  const installs = (await readdir(extensions)).filter((entry) =>
    entry.startsWith(`${extensionId}-`),
  );
  assert.equal(installs.length, 1, "expected one VSIX installation");
  // Point test mode at the installed extension so its PID test hook is available.
  await runTests({
    vscodeExecutablePath,
    extensionDevelopmentPath: join(extensions, installs[0]),
    extensionTestsPath: fileURLToPath(new URL("../test/e2e/phase-zero.cjs", import.meta.url)),
    extensionTestsEnv: {
      QUARRY_EXTENSION_ID: extensionId,
      QUARRY_SMOKE_ROOT: root,
      QUARRY_SMOKE_SSH_PORT: sshPort?.toString(),
      QUARRY_SMOKE_SSH_CONTAINER: bastion,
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
  try {
    if (bastion) docker(["rm", "-f", bastion]);
  } finally {
    await rm(root, { recursive: true, force: true });
  }
}
