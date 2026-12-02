import * as vscode from "vscode";
import type { Sessions } from "../connections/sessions";
import type { CoreClient } from "../core/core-client";
import { toCoreError } from "../core/core-error";
import { type BindDocumentParams, type DocumentBinding, Methods } from "../protocol/generated";

export function sqlLanguage(core: CoreClient, sessions: Sessions): vscode.Disposable {
  const sent = new Map<string, string>();

  const bind = (document: vscode.TextDocument) => {
    if (!core.isRunning || document.languageId !== "sql") {
      return;
    }
    const uri = document.uri.toString();
    const profile = sessions.boundProfile(document.uri);
    const params: BindDocumentParams = { uri };
    if (profile) {
      const binding: DocumentBinding = { driver: profile.driver };
      const sessionId = sessions.liveSessionId(profile.id);
      if (sessionId) {
        binding.sessionId = sessionId;
      }
      if (profile.driver === "mysql" && profile.config.database) {
        binding.database = profile.config.database;
      }
      params.binding = binding;
    }
    const serialized = JSON.stringify(params);
    if (sent.get(uri) !== serialized) {
      sent.set(uri, serialized);
      core.notify(Methods.bindDocument, params);
    }
  };
  const bindAll = () => {
    for (const document of vscode.workspace.textDocuments) {
      bind(document);
    }
  };

  return vscode.Disposable.from(
    core.onDidStart(() => {
      sent.clear();
      bindAll();
    }),
    sessions.onDidBind(bindAll),
    vscode.workspace.onDidOpenTextDocument(bind),
    vscode.workspace.onDidCloseTextDocument((document) => sent.delete(document.uri.toString())),
    vscode.commands.registerCommand("dbclient.refreshSqlSchema", async () => {
      const editor = vscode.window.activeTextEditor;
      const profile = editor && sessions.boundProfile(editor.document.uri);
      if (!editor || !profile) {
        void vscode.window.showInformationMessage(
          "Select a Quarry connection for this SQL editor.",
        );
        return;
      }
      try {
        const sessionId = await sessions.session(profile);
        await core.request(Methods.refreshSchema, { sessionId });
        bind(editor.document);
        void vscode.window.setStatusBarMessage("Quarry schema cache cleared", 2500);
      } catch (error) {
        void vscode.window.showErrorMessage(toCoreError(error).message);
      }
    }),
  );
}
