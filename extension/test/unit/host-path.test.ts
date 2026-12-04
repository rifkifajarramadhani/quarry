import { describe, expect, it } from "vitest";
import { resolveCoreHostPath } from "../../src/core/host-path";

describe("resolveCoreHostPath", () => {
  it("accepts file URIs in local windows", () => {
    expect(
      resolveCoreHostPath({ scheme: "file", fsPath: "/tmp/local.sqlite" }, undefined, "openSqlite"),
    ).toEqual({ ok: true, path: "/tmp/local.sqlite" });
    expect(
      resolveCoreHostPath({ scheme: "file", fsPath: "/tmp/out.csv" }, undefined, "exportResult"),
    ).toEqual({ ok: true, path: "/tmp/out.csv" });
  });

  it("accepts file URIs in Remote-SSH, Dev Containers, and WSL windows", () => {
    for (const remoteName of ["ssh-remote", "dev-container", "wsl"]) {
      expect(
        resolveCoreHostPath(
          { scheme: "file", fsPath: "/workspace/remote-fixture.sqlite" },
          remoteName,
          "openSqlite",
        ),
      ).toEqual({ ok: true, path: "/workspace/remote-fixture.sqlite" });
      expect(
        resolveCoreHostPath(
          { scheme: "file", fsPath: "/workspace/quarry-qa-output.csv" },
          remoteName,
          "exportResult",
        ),
      ).toEqual({ ok: true, path: "/workspace/quarry-qa-output.csv" });
    }
  });

  it("rejects desktop-local vscode-local URIs when running remotely", () => {
    const open = resolveCoreHostPath(
      { scheme: "vscode-local", fsPath: "/home/desktop/local.sqlite" },
      "ssh-remote",
      "openSqlite",
    );
    expect(open.ok).toBe(false);
    if (!open.ok) {
      expect(open.message).toContain("remote workspace filesystem");
      expect(open.message).toContain("local desktop file path");
    }

    const exported = resolveCoreHostPath(
      { scheme: "vscode-local", fsPath: "/home/desktop/out.csv" },
      "dev-container",
      "exportResult",
    );
    expect(exported.ok).toBe(false);
    if (!exported.ok) {
      expect(exported.message).toContain("remote workspace filesystem");
      expect(exported.message).toContain("cannot write to a local file path");
    }
  });

  it("rejects non-file schemes in both remote and local windows", () => {
    const remoteVfs = resolveCoreHostPath(
      { scheme: "vscode-vfs", fsPath: "/repo/db.sqlite" },
      "ssh-remote",
      "openSqlite",
    );
    expect(remoteVfs.ok).toBe(false);
    if (!remoteVfs.ok) {
      expect(remoteVfs.message).toContain("remote workspace filesystem");
    }

    const remoteOtherHost = resolveCoreHostPath(
      { scheme: "vscode-remote", fsPath: "/other/out.csv" },
      "dev-container",
      "exportResult",
    );
    expect(remoteOtherHost.ok).toBe(false);
    if (!remoteOtherHost.ok) {
      expect(remoteOtherHost.message).toContain("remote workspace filesystem");
    }

    const localVfs = resolveCoreHostPath(
      { scheme: "vscode-vfs", fsPath: "/repo/db.sqlite" },
      undefined,
      "openSqlite",
    );
    expect(localVfs.ok).toBe(false);
    if (!localVfs.ok) {
      expect(localVfs.message).toContain("virtual filesystem");
    }

    const localExportVfs = resolveCoreHostPath(
      { scheme: "untitled", fsPath: "export.csv" },
      undefined,
      "exportResult",
    );
    expect(localExportVfs.ok).toBe(false);
    if (!localExportVfs.ok) {
      expect(localExportVfs.message).toContain("virtual filesystem");
    }
  });

  it("rejects file URIs with an empty fsPath", () => {
    expect(resolveCoreHostPath({ scheme: "file", fsPath: "" }, undefined, "openSqlite")).toEqual({
      ok: false,
      message: "Choose a valid database file path.",
    });
    expect(resolveCoreHostPath({ scheme: "file", fsPath: "" }, undefined, "openFile")).toEqual({
      ok: false,
      message: "Choose a valid file path.",
    });
    expect(
      resolveCoreHostPath({ scheme: "file", fsPath: "" }, "ssh-remote", "exportResult"),
    ).toEqual({
      ok: false,
      message: "Choose a valid destination file path.",
    });
  });

  it("uses generic file wording for openFile on remote Show Local and virtual filesystems", () => {
    const remoteLocal = resolveCoreHostPath(
      { scheme: "vscode-local", fsPath: "/Users/me/archive.dump" },
      "ssh-remote",
      "openFile",
    );
    expect(remoteLocal.ok).toBe(false);
    if (!remoteLocal.ok) {
      expect(remoteLocal.message).toContain("Choose a file on the remote workspace filesystem");
      expect(remoteLocal.message).not.toContain("database path");
    }

    const localVfs = resolveCoreHostPath(
      { scheme: "vscode-vfs", fsPath: "/repo/data.csv" },
      undefined,
      "openFile",
    );
    expect(localVfs.ok).toBe(false);
    if (!localVfs.ok) {
      expect(localVfs.message).toContain("Choose a file on the local filesystem");
      expect(localVfs.message).not.toContain("database path");
    }
  });
});
