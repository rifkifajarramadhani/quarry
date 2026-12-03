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

  it("persists saved queries with pinning sort order, updates, and deletion", async () => {
    const dir = await mkdtemp(join(tmpdir(), "quarry-saved-"));
    dirs.push(dir);
    const store = new HistoryStore(dir);

    const q1 = await store.saveQuery({
      name: "First query",
      sql: "SELECT 1",
      profileId: "p1",
      profileLabel: "Local DB",
    });
    const q2 = await store.saveQuery({
      name: "Second query",
      sql: "SELECT 2",
      pinned: true,
    });

    const initial = await store.listSavedQueries();
    expect(initial.map((q) => q.id)).toEqual([q2.id, q1.id]);

    const updated = await store.saveQuery({
      id: q1.id,
      name: "First query (renamed)",
      sql: "SELECT 10",
    });
    expect(updated.name).toBe("First query (renamed)");

    const toggled = await store.togglePinned(q2.id);
    expect(toggled.find((q) => q.id === q2.id)?.pinned).toBe(false);

    const remaining = await store.deleteSavedQuery(q2.id);
    expect(remaining).toHaveLength(1);
    expect(remaining[0]?.id).toBe(q1.id);
  });
});
