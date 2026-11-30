import type { ExecuteParams } from "../protocol/generated";

/** What the editor knows about the text and the user's selection. */
export interface EditorTextState {
  text: string;
  /** Selection start and end as UTF-16 offsets into `text`. */
  selectionStart: number;
  selectionEnd: number;
  /** Cursor position as a UTF-16 offset into `text`. */
  cursor: number;
}

/**
 * Builds `db/execute` params. A non-empty selection runs verbatim; otherwise
 * the core picks the statement under the cursor. No SQL is parsed here.
 */
export function buildExecuteParams(sessionId: string, editor: EditorTextState): ExecuteParams {
  if (editor.selectionEnd > editor.selectionStart) {
    return { sessionId, sql: editor.text.slice(editor.selectionStart, editor.selectionEnd) };
  }
  return { sessionId, sql: editor.text, cursorOffset: editor.cursor };
}

/** A short single-line preview of a statement, for headers. */
export function statementPreview(sql: string, maxLength = 160): string {
  const oneLine = sql.replace(/\s+/g, " ").trim();
  return oneLine.length > maxLength ? `${oneLine.slice(0, maxLength - 1)}…` : oneLine;
}
