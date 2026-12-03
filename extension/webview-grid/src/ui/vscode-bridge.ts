interface RawVsCodeApi {
  postMessage(message: unknown): void;
  getState(): unknown;
  setState(state: unknown): void;
}

declare function acquireVsCodeApi(): RawVsCodeApi;

let cachedApi: RawVsCodeApi | undefined;

function rawApi(): RawVsCodeApi {
  cachedApi ??= acquireVsCodeApi();
  return cachedApi;
}

export interface WebviewBridge<TState, TOut> {
  post(message: TOut): void;
  getState(): TState | undefined;
  setState(state: TState): void;
}

export function createWebviewBridge<TState, TOut>(): WebviewBridge<TState, TOut> {
  return {
    post(message: TOut): void {
      rawApi().postMessage(message);
    },
    getState(): TState | undefined {
      return rawApi().getState() as TState | undefined;
    },
    setState(state: TState): void {
      rawApi().setState(state);
    },
  };
}
