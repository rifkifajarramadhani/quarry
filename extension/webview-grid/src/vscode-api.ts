import type { WebviewToHost } from "../../src/shared/webview-messages";

interface VsCodeApi {
  postMessage(message: unknown): void;
}

declare function acquireVsCodeApi(): VsCodeApi;

let api: VsCodeApi | undefined;

/** Sends a typed message to the extension host. */
export function postToHost(message: WebviewToHost): void {
  api ??= acquireVsCodeApi();
  api.postMessage(message);
}
