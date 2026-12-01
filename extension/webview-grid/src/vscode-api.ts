import type { WebviewToHost } from "../../src/shared/webview-messages";

export interface GridPosition {
  column: number;
  row: number;
  widths: Record<number, number>;
}

interface PersistedState {
  queryId?: string;
  tab?: string;
  positions?: Record<string, GridPosition>;
}

interface VsCodeApi {
  postMessage(message: unknown): void;
  getState(): PersistedState | undefined;
  setState(state: PersistedState): void;
}

declare function acquireVsCodeApi(): VsCodeApi;

let api: VsCodeApi | undefined;

function vscode(): VsCodeApi {
  api ??= acquireVsCodeApi();
  return api;
}

export function postToHost(message: WebviewToHost): void {
  vscode().postMessage(message);
}

export function gridState(): PersistedState {
  return vscode().getState() ?? {};
}

export function saveGridState(update: Partial<PersistedState>): void {
  vscode().setState({ ...gridState(), ...update });
}
