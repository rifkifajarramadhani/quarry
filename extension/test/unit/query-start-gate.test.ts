import { describe, expect, it } from "vitest";
import { QueryStartGate } from "../../src/core/query-start-gate";
import type { QueryEventParams } from "../../src/protocol/generated";

function harness() {
  let emit: (event: QueryEventParams) => void = () => {};
  const gate = new QueryStartGate((listener) => {
    emit = listener;
    return { dispose: () => {} };
  });
  return { gate, emit: (event: QueryEventParams) => emit(event) };
}

const columns = (queryId: string): QueryEventParams => ({
  queryId,
  kind: "columns",
  resultId: `${queryId}-r`,
  columns: [],
  statementIndex: 0,
});

const finished = (queryId: string): QueryEventParams => ({
  queryId,
  kind: "finished",
  resultId: `${queryId}-r`,
  rowCount: 1,
  rowsAffected: null,
  elapsedMs: 1,
  truncated: false,
});

describe("query start gate", () => {
  it("replays events that arrive before the start request resolves", async () => {
    const { gate, emit } = harness();
    const seen: string[] = [];
    let resolve: (value: { queryId: string }) => void = () => {};
    const started = gate.start(
      () =>
        new Promise<{ queryId: string }>((r) => {
          resolve = r;
        }),
      () => (event) => seen.push(`${event.queryId}:${event.kind}`),
    );
    expect(gate.isPending).toBe(true);
    emit(columns("q1"));
    emit(finished("q1"));
    emit(columns("other"));
    resolve({ queryId: "q1" });
    await started;
    expect(seen).toEqual(["q1:columns", "q1:finished"]);
    expect(gate.isPending).toBe(false);
    // The terminal event released the route.
    await Promise.resolve();
    expect(gate.owns("q1")).toBe(false);
  });

  it("routes live events until a terminal event and notifies when starts settle", async () => {
    const { gate, emit } = harness();
    const seen: string[] = [];
    let settled = 0;
    gate.onDidSettle(() => {
      settled += 1;
    });
    await gate.start(
      async () => ({ queryId: "q2" }),
      () => (event) => seen.push(event.kind),
    );
    expect(settled).toBe(1);
    expect(gate.owns("q2")).toBe(true);
    emit(columns("q2"));
    gate.reroute("q2", (event) => seen.push(`drain:${event.kind}`));
    emit(finished("q2"));
    // Still owned while the terminal event reaches other listeners.
    expect(gate.owns("q2")).toBe(true);
    await Promise.resolve();
    expect(gate.owns("q2")).toBe(false);
    emit(columns("q2"));
    expect(seen).toEqual(["columns", "drain:finished"]);
  });

  it("drops held events when a start fails or is declined", async () => {
    const { gate, emit } = harness();
    const seen: string[] = [];
    await expect(
      gate.start(
        async () => {
          emit(columns("q3"));
          throw new Error("rejected");
        },
        () => (event) => seen.push(event.kind),
      ),
    ).rejects.toThrow("rejected");
    await gate.start(
      async () => {
        emit(columns("q4"));
        return { queryId: "q4" };
      },
      () => undefined,
    );
    expect(gate.owns("q4")).toBe(false);
    expect(seen).toEqual([]);
  });
});
