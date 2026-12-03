import { randomBytes } from "node:crypto";

export interface WebviewHtmlInput {
  /** `webview.cspSource`. */
  cspSource: string;
  scriptUri: string;
  styleUri: string;
  nonce: string;
  title?: string;
}

export type WebviewSurface = "grid" | "connection" | "table-view" | "table-designer" | "ops";

export function createNonce(): string {
  return randomBytes(16).toString("base64");
}

function escapeAttribute(value: string): string {
  return value
    .replaceAll("&", "&amp;")
    .replaceAll('"', "&quot;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;");
}

/**
 * The results webview document. The CSP allows only the bundled script
 * (by nonce) and stylesheet; no inline script, remote content, or eval.
 */
export function buildWebviewHtml(input: WebviewHtmlInput): string {
  const nonce = escapeAttribute(input.nonce);
  const title = escapeAttribute(input.title ?? "Quarry results");
  const csp = [
    "default-src 'none'",
    `script-src 'nonce-${nonce}'`,
    `style-src ${input.cspSource}`,
    `font-src ${input.cspSource}`,
    `img-src ${input.cspSource}`,
  ].join("; ");
  return `<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta http-equiv="Content-Security-Policy" content="${escapeAttribute(csp)}">
<meta name="viewport" content="width=device-width, initial-scale=1">
<link rel="stylesheet" href="${escapeAttribute(input.styleUri)}">
<title>${title}</title>
</head>
<body>
<div id="root"></div>
<script nonce="${nonce}" src="${escapeAttribute(input.scriptUri)}"></script>
</body>
</html>
`;
}
