import * as vscode from "vscode";

export type ConfirmWarning = (message: string, action: string, detail?: string) => Promise<boolean>;

export const confirmWarning: ConfirmWarning = async (message, action, detail) => {
  const choice = await vscode.window.showWarningMessage(
    message,
    detail === undefined ? { modal: true } : { modal: true, detail },
    action,
  );
  return choice === action;
};
