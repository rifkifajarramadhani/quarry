import { execFileSync } from "node:child_process";
import { chmodSync, copyFileSync, mkdirSync, readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { parseArgs } from "node:util";

const extensionDir = join(dirname(fileURLToPath(import.meta.url)), "..");
const repoRoot = join(extensionDir, "..");
const { values } = parseArgs({ options: { target: { type: "string", default: "linux-x64" } } });

if (values.target !== "linux-x64" || process.platform !== "linux" || process.arch !== "x64") {
  throw new Error("Phase 0 packages linux-x64 on a Linux x64 host.");
}

function run(command, args, cwd) {
  execFileSync(command, args, { cwd, stdio: "inherit" });
}

const rustTarget = "x86_64-unknown-linux-gnu";
run("cargo", ["build", "--release", "--locked", "-p", "dbcored", "--target", rustTarget], repoRoot);
const { target_directory: targetDirectory } = JSON.parse(
  execFileSync("cargo", ["metadata", "--locked", "--no-deps", "--format-version", "1"], {
    cwd: repoRoot,
    encoding: "utf8",
  }),
);
const binary = join(extensionDir, "bin", "dbcored");
mkdirSync(dirname(binary), { recursive: true });
copyFileSync(join(targetDirectory, rustTarget, "release", "dbcored"), binary);
chmodSync(binary, 0o755);

run(process.execPath, ["scripts/build.mjs"], extensionDir);
const { version } = JSON.parse(readFileSync(join(extensionDir, "package.json"), "utf8"));
const out = join(extensionDir, `quarry-linux-x64-${version}.vsix`);
run(
  "pnpm",
  [
    "exec",
    "vsce",
    "package",
    "--target",
    values.target,
    "--no-dependencies",
    "--skip-license",
    "--allow-missing-repository",
    "--out",
    out,
  ],
  extensionDir,
);
process.stdout.write(`${out}\n`);
