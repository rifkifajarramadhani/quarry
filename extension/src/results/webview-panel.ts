import * as vscode from "vscode";
import { buildWebviewHtml, createNonce, type WebviewSurface } from "./webview-html";

/** Configures CSP, restricted `localResourceRoots`, and HTML for a webview surface. */
export function attachSurfaceWebview(
  webview: vscode.Webview,
  extensionUri: vscode.Uri,
  surface: WebviewSurface,
  title: string,
): void {
  const assets = vscode.Uri.joinPath(extensionUri, "dist", "webview");
  webview.options = { enableScripts: true, localResourceRoots: [assets] };
  webview.html = buildWebviewHtml({
    cspSource: webview.cspSource,
    nonce: createNonce(),
    scriptUri: webview.asWebviewUri(vscode.Uri.joinPath(assets, `${surface}.js`)).toString(),
    styleUri: webview.asWebviewUri(vscode.Uri.joinPath(assets, `${surface}.css`)).toString(),
    title,
  });
}
