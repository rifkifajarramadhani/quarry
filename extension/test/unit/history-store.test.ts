import { appendFile, mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, describe, expect, it, vi } from "vitest";

vi.mock("vscode", () => ({
  window: {
    showInformationMessage: vi.fn(),
    showQuickPick: vi.fn(),
  },
}));

import {
  type HistoryEntry,
  HistoryStore,
  retainRecentHistory,
} from "../../src/query/history-store";

function makeEntry(profileId: string, index: number): HistoryEntry {
  return {
    timestamp: new Date(1_700_000_000_000 + index * 1000).toISOString(),
    profileId,
    profileLabel: profileId,
    sql: `SELECT ${index}`,
    elapsedMs: 5,
    rowCount: 1,
  };
}

describe("HistoryStore", () => {
  const dirs: string[] = [];

  afterEach(async () => {
    for (const dir of dirs.splice(0)) {
      await rm(dir, { recursive: true, force: true });
    }
  });

  it("caps retained entries per connection so one busy profile cannot evict another", () => {
    const entries: HistoryEntry[] = [makeEntry("pg-prod", 1)];
    for (let i = 0; i < 600; i += 1) {
      entries.push(makeEntry("sqlite-local", i));
    }
    const kept = retainRecentHistory(entries);
    expect(kept.filter((entry) => entry.profileId === "pg-prod")).toHaveLength(1);
    expect(kept.filter((entry) => entry.profileId === "sqlite-local")).toHaveLength(500);
    expect(kept.at(-1)?.sql).toBe("SELECT 599");
  });

  it("appends, ignores corrupt lines, filters by profile, and clears cleanly", async () => {
    const dir = await mkdtemp(join(tmpdir(), "quarry-history-"));
    dirs.push(dir);
    const store = new HistoryStore(dir);

    await store.append(makeEntry("p1", 1));
    await appendFile(join(dir, "history.jsonl"), "{corrupt-truncated-json\n", "utf8");
    await store.append(makeEntry("p2", 2));

    expect(await store.readAll()).toHaveLength(2);
    expect(await store.readAll("p1")).toHaveLength(1);

    await store.clear();
    expect(await store.readAll()).toEqual([]);
  });
});
