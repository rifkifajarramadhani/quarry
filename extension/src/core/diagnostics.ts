import * as vscode from "vscode";
import type { CoreClient } from "./core-client";

export async function collectDiagnostics(
  context: vscode.ExtensionContext,
  core: CoreClient,
): Promise<void> {
  const target = await vscode.window.showSaveDialog({
    defaultUri: vscode.Uri.joinPath(context.globalStorageUri, "quarry-diagnostics.json"),
    filters: { JSON: ["json"] },
    saveLabel: "Save Quarry Diagnostics",
  });
  if (!target) {
    return;
  }
  try {
    const config = vscode.workspace.getConfiguration("dbclient");
    const policy = config.get<string>("confirmDestructive");
    const bundle = {
      extensionVersion: context.extension.packageJSON.version,
      vscodeVersion: vscode.version,
      platform: process.platform,
      architecture: process.arch,
      remote: vscode.env.remoteName !== undefined,
      settings: {
        confirmDestructive: policy === "always" || policy === "never" ? policy : "productionOnly",
        pageSize: Math.min(2_000, Math.max(25, Number(config.get("results.pageSize")) || 200)),
      },
      ...core.diagnostics(),
    };
    await vscode.workspace.fs.writeFile(
      target,
      Buffer.from(`${JSON.stringify(bundle, null, 2)}\n`),
    );
    void vscode.window.showInformationMessage("Quarry diagnostics saved.");
  } catch {
    void vscode.window.showErrorMessage("Could not save Quarry diagnostics.");
  }
}
