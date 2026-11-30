import { describe, expect, it } from "vitest";
import { buildWebviewHtml, createNonce } from "../../src/results/webview-html";

describe("buildWebviewHtml", () => {
  const html = buildWebviewHtml({
    cspSource: "https://file+.vscode-resource.vscode-cdn.net",
    scriptUri: "https://example.invalid/grid.js",
    styleUri: "https://example.invalid/grid.css",
    nonce: "abc123",
  });

  it("locks scripts to the nonce and denies everything else by default", () => {
    const csp = /content="([^"]*)"/.exec(html)?.[1] ?? "";
    expect(csp).toContain("default-src 'none'");
    expect(csp).toContain("script-src 'nonce-abc123'");
    expect(csp).not.toContain("unsafe-inline");
    expect(csp).not.toContain("unsafe-eval");
    expect(html).toContain('<script nonce="abc123" src="https://example.invalid/grid.js">');
  });

  it("escapes attribute values", () => {
    const hostile = buildWebviewHtml({
      cspSource: "x",
      scriptUri: '"><script>alert(1)</script>',
      styleUri: "s",
      nonce: "n",
    });
    expect(hostile).not.toContain("<script>alert(1)</script>");
  });

  it("creates unpredictable nonces", () => {
    expect(createNonce()).not.toBe(createNonce());
    expect(createNonce().length).toBeGreaterThanOrEqual(22);
  });
});
