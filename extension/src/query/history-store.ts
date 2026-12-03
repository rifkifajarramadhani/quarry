import { randomUUID } from "node:crypto";
import { createReadStream } from "node:fs";
import { appendFile, mkdir, readFile, rename, rm, writeFile } from "node:fs/promises";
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
  status?: "success" | "error";
}

export interface SavedQuery {
  id: string;
  name: string;
  sql: string;
  profileId?: string;
  profileLabel?: string;
  pinned: boolean;
  createdAt: string;
  updatedAt: string;
}

export interface SaveQueryInput {
  id?: string;
  name: string;
  sql: string;
  profileId?: string;
  profileLabel?: string;
  pinned?: boolean;
}

function isSavedQuery(value: unknown): value is SavedQuery {
  if (typeof value !== "object" || value === null) {
    return false;
  }
  const q = value as Partial<SavedQuery>;
  return (
    typeof q.id === "string" &&
    typeof q.name === "string" &&
    typeof q.sql === "string" &&
    typeof q.pinned === "boolean" &&
    typeof q.createdAt === "string" &&
    typeof q.updatedAt === "string" &&
    (q.profileId === undefined || typeof q.profileId === "string") &&
    (q.profileLabel === undefined || typeof q.profileLabel === "string")
  );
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
  private readonly savedFile: string;
  private writing = Promise.resolve();
  private savedWriting = Promise.resolve();
  private appendsSinceCompact = 0;

  constructor(private readonly directory: string) {
    this.file = join(directory, "history.jsonl");
    this.savedFile = join(directory, "saved-queries.json");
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

  async listSavedQueries(): Promise<SavedQuery[]> {
    await this.savedWriting;
    return sortSavedQueries(await this.readSavedRaw());
  }

  saveQuery(input: SaveQueryInput): Promise<SavedQuery> {
    const trimmedName = input.name.trim() || statementPreview(input.sql);
    const boundedSql =
      input.sql.length > MAX_SQL_LENGTH ? input.sql.slice(0, MAX_SQL_LENGTH) : input.sql;
    const operation = this.savedWriting.then(async () => {
      const existing = await this.readSavedRaw();
      const now = new Date().toISOString();
      const index = input.id ? existing.findIndex((q) => q.id === input.id) : -1;
      let saved: SavedQuery;
      if (index >= 0) {
        const current = existing[index];
        if (!current) {
          throw new Error("Saved query disappeared");
        }
        saved = {
          ...current,
          name: trimmedName,
          sql: boundedSql,
          ...(input.profileId !== undefined ? { profileId: input.profileId } : {}),
          ...(input.profileLabel !== undefined ? { profileLabel: input.profileLabel } : {}),
          pinned: input.pinned ?? current.pinned,
          updatedAt: now,
        };
        existing[index] = saved;
      } else {
        saved = {
          id: input.id ?? randomUUID(),
          name: trimmedName,
          sql: boundedSql,
          ...(input.profileId !== undefined ? { profileId: input.profileId } : {}),
          ...(input.profileLabel !== undefined ? { profileLabel: input.profileLabel } : {}),
          pinned: input.pinned ?? false,
          createdAt: now,
          updatedAt: now,
        };
        existing.push(saved);
      }
      await this.writeSavedLocked(existing);
      return saved;
    });
    this.savedWriting = operation.then(
      () => undefined,
      () => undefined,
    );
    return operation;
  }

  togglePinned(id: string): Promise<SavedQuery[]> {
    const operation = this.savedWriting.then(async () => {
      const existing = await this.readSavedRaw();
      const now = new Date().toISOString();
      const updated = existing.map((q) =>
        q.id === id ? { ...q, pinned: !q.pinned, updatedAt: now } : q,
      );
      await this.writeSavedLocked(updated);
      return sortSavedQueries(updated);
    });
    this.savedWriting = operation.then(
      () => undefined,
      () => undefined,
    );
    return operation;
  }

  deleteSavedQuery(id: string): Promise<SavedQuery[]> {
    const operation = this.savedWriting.then(async () => {
      const existing = await this.readSavedRaw();
      const filtered = existing.filter((q) => q.id !== id);
      await this.writeSavedLocked(filtered);
      return sortSavedQueries(filtered);
    });
    this.savedWriting = operation.then(
      () => undefined,
      () => undefined,
    );
    return operation;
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

  private async readSavedRaw(): Promise<SavedQuery[]> {
    try {
      const text = await readFile(this.savedFile, "utf8");
      const parsed: unknown = JSON.parse(text);
      if (!Array.isArray(parsed)) {
        return [];
      }
      return parsed.filter(isSavedQuery);
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code === "ENOENT") {
        return [];
      }
      return [];
    }
  }

  private async writeSavedLocked(queries: SavedQuery[]): Promise<void> {
    await mkdir(this.directory, { recursive: true, mode: 0o700 });
    const temp = `${this.savedFile}.tmp`;
    await writeFile(temp, `${JSON.stringify(queries, null, 2)}\n`, { mode: 0o600 });
    await rename(temp, this.savedFile);
  }
}

function sortSavedQueries(queries: SavedQuery[]): SavedQuery[] {
  return [...queries].sort((a, b) => {
    if (a.pinned !== b.pinned) {
      return a.pinned ? -1 : 1;
    }
    return b.updatedAt.localeCompare(a.updatedAt);
  });
}
