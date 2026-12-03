import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { describe, expect, it } from "vitest";
import { buildWebviewHtml } from "../../src/results/webview-html";

const WEBVIEW_DIR = join(__dirname, "../../dist/webview");

describe("multi-entry webview bundles", () => {
  it("supports custom surface titles while keeping strict nonce CSP", () => {
    const html = buildWebviewHtml({
      cspSource: "https://example.vscode-cdn.net",
      nonce: "abc123",
      scriptUri: "https://example.vscode-cdn.net/connection.js",
      styleUri: "https://example.vscode-cdn.net/connection.css",
      title: "New Connection",
    });
    expect(html).toContain("<title>New Connection</title>");
    expect(html).toContain("script-src 'nonce-abc123'");
  });

  it("keeps Glide Data Grid out of lightweight form bundles when built", () => {
    for (const surface of ["connection", "table-designer", "ops"]) {
      const bundle = join(WEBVIEW_DIR, `${surface}.js`);
      if (!existsSync(bundle)) {
        continue;
      }
      const code = readFileSync(bundle, "utf8");
      expect(code).not.toContain("dvn-scroller");
      expect(code).not.toContain("glide-data-grid");
    }
  });
});
