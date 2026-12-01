import { createReadStream } from "node:fs";
import { appendFile, mkdir, rename, rm, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { createInterface } from "node:readline";
import * as vscode from "vscode";
import { statementPreview } from "./execute-params";

const MAX_PER_PROFILE = 500;
const MAX_TOTAL_ENTRIES = 2000;
const COMPACT_AFTER_LINES = 4000;
const MAX_SQL_LENGTH = 64 * 1024;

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

/** Retains the last `MAX_PER_PROFILE` queries per connection (capped globally). */
export function retainRecentHistory(entries: HistoryEntry[]): HistoryEntry[] {
  const counts = new Map<string, number>();
  const kept: HistoryEntry[] = [];
  for (let i = entries.length - 1; i >= 0 && kept.length < MAX_TOTAL_ENTRIES; i -= 1) {
    const entry = entries[i];
    if (!entry) {
      continue;
    }
    const seen = counts.get(entry.profileId) ?? 0;
    if (seen >= MAX_PER_PROFILE) {
      continue;
    }
    counts.set(entry.profileId, seen + 1);
    kept.push(entry);
  }
  kept.reverse();
  return kept;
}

export class HistoryStore {
  private readonly file: string;
  private writing = Promise.resolve();
  private appendsSinceCompact = 0;

  constructor(private readonly directory: string) {
    this.file = join(directory, "history.jsonl");
  }

  append(entry: HistoryEntry): Promise<void> {
    const bounded: HistoryEntry =
      entry.sql.length > MAX_SQL_LENGTH
        ? { ...entry, sql: entry.sql.slice(0, MAX_SQL_LENGTH) }
        : entry;
    const write = this.writing.then(async () => {
      await mkdir(this.directory, { recursive: true, mode: 0o700 });
      await appendFile(this.file, `${JSON.stringify(bounded)}\n`, { mode: 0o600 });
      this.appendsSinceCompact += 1;
      if (this.appendsSinceCompact >= COMPACT_AFTER_LINES) {
        this.appendsSinceCompact = 0;
        await this.compactLocked();
      }
    });
    this.writing = write.catch(() => {});
    return write;
  }

  clear(): Promise<void> {
    const operation = this.writing.then(async () => {
      await rm(this.file, { force: true });
      this.appendsSinceCompact = 0;
    });
    this.writing = operation.catch(() => {});
    return operation;
  }

  async readAll(profileId?: string): Promise<HistoryEntry[]> {
    await this.writing;
    const all = retainRecentHistory(await this.readRaw());
    return profileId ? all.filter((entry) => entry.profileId === profileId) : all;
  }

  async choose(profileId?: string): Promise<HistoryEntry | undefined> {
    const entries = await this.readAll(profileId);
    if (entries.length === 0) {
      void vscode.window.showInformationMessage("No query history recorded yet.");
      return undefined;
    }
    const selected = await vscode.window.showQuickPick(
      entries.reverse().map((entry) => ({
        label: statementPreview(entry.sql),
        description: entry.profileLabel,
        detail: `${new Date(entry.timestamp).toLocaleString()} · ${entry.elapsedMs} ms · ${entry.rowCount} ${entry.rowCount === 1 ? "row" : "rows"}`,
        entry,
      })),
      {
        placeHolder: profileId
          ? "Search recent queries for this connection"
          : "Search recent queries across connections",
        matchOnDescription: true,
        matchOnDetail: true,
      },
    );
    return selected?.entry;
  }

  private async readRaw(): Promise<HistoryEntry[]> {
    const entries: HistoryEntry[] = [];
    try {
      const input = createReadStream(this.file, "utf8");
      const lines = createInterface({ input, crlfDelay: Number.POSITIVE_INFINITY });
      for await (const line of lines) {
        if (!line) {
          continue;
        }
        try {
          const entry: unknown = JSON.parse(line);
          if (isHistoryEntry(entry)) {
            entries.push(entry);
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
    return entries;
  }

  private async compactLocked(): Promise<void> {
    const retained = retainRecentHistory(await this.readRaw());
    const temp = `${this.file}.tmp`;
    const body = retained.map((entry) => `${JSON.stringify(entry)}\n`).join("");
    await writeFile(temp, body, { mode: 0o600 });
    await rename(temp, this.file);
  }
}
