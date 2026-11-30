import { constants } from "node:fs";
import { access, chmod, stat } from "node:fs/promises";
import { isAbsolute, join } from "node:path";

const BINARY_NAME = process.platform === "win32" ? "dbcored.exe" : "dbcored";

/**
 * Finds the core binary: the `dbclient.core.path` override (development
 * builds) or the binary bundled in this platform's VSIX.
 */
export async function resolveCoreBinary(
  extensionPath: string,
  configuredPath: string,
  workspaceRoot: string | undefined,
): Promise<string> {
  const override = configuredPath.trim();
  if (override.length > 0) {
    const path =
      isAbsolute(override) || workspaceRoot === undefined
        ? override
        : join(workspaceRoot, override);
    await assertExecutable(path, "dbclient.core.path");
    return path;
  }
  const bundled = join(extensionPath, "bin", BINARY_NAME);
  await ensureExecutable(bundled);
  return bundled;
}

async function assertExecutable(path: string, source: string): Promise<void> {
  try {
    const info = await stat(path);
    if (!info.isFile()) {
      throw new Error("not a file");
    }
    if (process.platform !== "win32") {
      await access(path, constants.X_OK);
    }
  } catch {
    throw new Error(`The core binary from ${source} is missing or not executable: ${path}`);
  }
}

/**
 * VSIX extraction does not always preserve the executable bit, so restore it
 * on the bundled binary before the first spawn.
 */
async function ensureExecutable(path: string): Promise<void> {
  try {
    await stat(path);
  } catch {
    throw new Error(
      `This Quarry build has no core binary for ${process.platform}-${process.arch} (expected ${path}).`,
    );
  }
  if (process.platform === "win32") {
    return;
  }
  try {
    await access(path, constants.X_OK);
  } catch {
    await chmod(path, 0o755);
  }
}
