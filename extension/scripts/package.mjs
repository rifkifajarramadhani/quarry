import { execFileSync } from "node:child_process";
import { chmodSync, copyFileSync, mkdirSync, readFileSync, rmSync } from "node:fs";
import { createRequire } from "node:module";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { parseArgs } from "node:util";

const extensionDir = join(dirname(fileURLToPath(import.meta.url)), "..");
const repoRoot = join(extensionDir, "..");
const require = createRequire(import.meta.url);
const { values } = parseArgs({
  options: {
    target: { type: "string", default: "linux-x64" },
    binary: { type: "string" },
  },
});

const rustTargets = new Map([
  ["linux-x64", "x86_64-unknown-linux-gnu"],
  ["linux-arm64", "aarch64-unknown-linux-gnu"],
  ["alpine-x64", "x86_64-unknown-linux-musl"],
  ["darwin-x64", "x86_64-apple-darwin"],
  ["darwin-arm64", "aarch64-apple-darwin"],
  ["win32-x64", "x86_64-pc-windows-msvc"],
  ["win32-arm64", "aarch64-pc-windows-msvc"],
]);
const rustTarget = rustTargets.get(values.target);
if (!rustTarget) {
  throw new Error(`Unsupported VSIX target: ${values.target}`);
}
const executable = values.target.startsWith("win32-") ? "dbcored.exe" : "dbcored";

function run(command, args, cwd) {
  execFileSync(command, args, { cwd, stdio: "inherit" });
}

let source = values.binary && resolve(values.binary);
if (!source) {
  run(
    "cargo",
    ["build", "--release", "--locked", "-p", "dbcored", "--target", rustTarget],
    repoRoot,
  );
  const { target_directory: targetDirectory } = JSON.parse(
    execFileSync("cargo", ["metadata", "--locked", "--no-deps", "--format-version", "1"], {
      cwd: repoRoot,
      encoding: "utf8",
    }),
  );
  source = join(targetDirectory, rustTarget, "release", executable);
}
const binDir = join(extensionDir, "bin");
const binary = join(binDir, executable);
mkdirSync(binDir, { recursive: true });
// Remove any leftover binary for another OS before staging this target.
for (const stale of ["dbcored", "dbcored.exe"]) {
  if (stale !== executable) {
    rmSync(join(binDir, stale), { force: true });
  }
}
if (source !== binary) {
  copyFileSync(source, binary);
}
if (process.platform !== "win32") {
  chmodSync(binary, 0o755);
}

run(process.execPath, ["scripts/build.mjs"], extensionDir);
copyFileSync(join(repoRoot, "LICENSE"), join(extensionDir, "LICENSE"));
const { version } = JSON.parse(readFileSync(join(extensionDir, "package.json"), "utf8"));
const out = join(extensionDir, `quarry-${values.target}-${version}.vsix`);
run(
  process.execPath,
  [
    require.resolve("@vscode/vsce/vsce"),
    "package",
    "--target",
    values.target,
    "--no-dependencies",
    "--allow-missing-repository",
    "--out",
    out,
  ],
  extensionDir,
);
process.stdout.write(`${out}\n`);
