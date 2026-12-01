import { createReadStream } from "node:fs";
import { appendFile, mkdir } from "node:fs/promises";
import { join } from "node:path";
import { createInterface } from "node:readline";
import * as vscode from "vscode";
import { statementPreview } from "./execute-params";

export interface HistoryEntry {
  timestamp: string;
  profileId: string;
  profileLabel: string;
  sql: string;
  elapsedMs: number;
  rowCount: number;
}

function isHistoryEntry(value: unknown): value is HistoryEntry {
  if (typeof value !== "object" || value === null) {
    return false;
  }
  const entry = value as Partial<HistoryEntry>;
  return (
    typeof entry.timestamp === "string" &&
    typeof entry.profileId === "string" &&
    typeof entry.profileLabel === "string" &&
    typeof entry.sql === "string" &&
    typeof entry.elapsedMs === "number" &&
    typeof entry.rowCount === "number"
  );
}

export class HistoryStore {
  private readonly file: string;
  private writing = Promise.resolve();

  constructor(private readonly directory: string) {
    this.file = join(directory, "history.jsonl");
  }

  append(entry: HistoryEntry): Promise<void> {
    const write = this.writing.then(async () => {
      await mkdir(this.directory, { recursive: true, mode: 0o700 });
      await appendFile(this.file, `${JSON.stringify(entry)}\n`, { mode: 0o600 });
    });
    this.writing = write.catch(() => {});
    return write;
  }

  async choose(): Promise<HistoryEntry | undefined> {
    await this.writing;
    const entries: HistoryEntry[] = [];
    try {
      const input = createReadStream(this.file, "utf8");
      const lines = createInterface({ input, crlfDelay: Number.POSITIVE_INFINITY });
      for await (const line of lines) {
        try {
          const entry: unknown = JSON.parse(line);
          if (isHistoryEntry(entry)) {
            entries.push(entry);
            if (entries.length > 1000) {
              entries.shift();
            }
          }
        } catch {
          // An interrupted append can leave a partial last line.
        }
      }
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== "ENOENT") {
        throw error;
      }
    }
    const selected = await vscode.window.showQuickPick(
      entries.reverse().map((entry) => ({
        label: statementPreview(entry.sql),
        description: entry.profileLabel,
        detail: `${new Date(entry.timestamp).toLocaleString()} · ${entry.elapsedMs} ms · ${entry.rowCount} rows`,
        entry,
      })),
      {
        placeHolder: "Search the last 1,000 queries",
        matchOnDescription: true,
        matchOnDetail: true,
      },
    );
    return selected?.entry;
  }
}
