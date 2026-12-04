export interface PickedUri {
  readonly scheme: string;
  readonly fsPath: string;
}

export type HostPathPurpose = "openSqlite" | "openFile" | "exportResult";

export type HostPathResult =
  | { readonly ok: true; readonly path: string }
  | { readonly ok: false; readonly message: string };

/**
 * Resolves a VS Code file-picker URI to a filesystem path reachable by `dbcored`.
 *
 * Quarry runs as a workspace extension (`extensionKind: ["workspace"]`), so
 * `dbcored` executes on the extension host's machine. VS Code's remote URI
 * transformer translates remote workspace paths (`vscode-remote://<authority>/...`)
 * into `file:` URIs inside the remote extension host, while desktop-local paths
 * chosen via "Show Local" arrive as `vscode-local:` URIs. In both local and
 * remote windows, `scheme === "file"` is therefore the invariant for paths on
 * the core's filesystem.
 */
export function resolveCoreHostPath(
  uri: PickedUri,
  remoteName: string | undefined,
  purpose: HostPathPurpose,
): HostPathResult {
  if (uri.scheme === "file") {
    if (uri.fsPath.length === 0) {
      return {
        ok: false,
        message:
          purpose === "openSqlite"
            ? "Choose a valid database file path."
            : purpose === "openFile"
              ? "Choose a valid file path."
              : "Choose a valid destination file path.",
      };
    }
    return { ok: true, path: uri.fsPath };
  }

  if (remoteName) {
    if (uri.scheme === "vscode-local") {
      return {
        ok: false,
        message:
          purpose === "openSqlite"
            ? "Choose a database path on the remote workspace filesystem: the Quarry core runs remotely and cannot open a local desktop file path."
            : purpose === "openFile"
              ? "Choose a file on the remote workspace filesystem: the Quarry core runs remotely and cannot open a local desktop file path."
              : "Choose a path on the remote workspace filesystem: the Quarry core runs remotely and cannot write to a local file path.",
      };
    }
    return {
      ok: false,
      message:
        purpose === "openSqlite"
          ? "Choose a database path on the remote workspace filesystem: the Quarry core runs remotely."
          : purpose === "openFile"
            ? "Choose a file on the remote workspace filesystem: the Quarry core runs remotely."
            : "Choose a path on the remote workspace filesystem: the Quarry core runs remotely and cannot write to that location.",
    };
  }

  return {
    ok: false,
    message:
      purpose === "openSqlite"
        ? "Choose a database path on the local filesystem: the Quarry core cannot open virtual filesystem paths."
        : purpose === "openFile"
          ? "Choose a file on the local filesystem: the Quarry core cannot open virtual filesystem paths."
          : "Choose a path on the local filesystem: the Quarry core cannot write to virtual filesystem paths.",
  };
}
