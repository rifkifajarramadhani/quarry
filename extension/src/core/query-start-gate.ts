import type { QueryEventParams } from "../protocol/generated";

type Listener<T> = (value: T) => void;
type Subscribe = (listener: Listener<QueryEventParams>) => { dispose(): void };

/** Bounds events held for queries whose start request has not resolved. */
const MAX_HELD_QUERIES = 64;

function isTerminal(event: QueryEventParams): boolean {
  return event.kind === "finished" || event.kind === "failed";
}

/**
 * Routes `db/queryEvent` notifications to the surface that started a query.
 *
 * A query's first events can arrive before its start request resolves, so
 * while any start is in flight the gate holds events for unclaimed queries
 * and replays them when the starter claims its query ID. The gate never
 * disposes results itself: the results panel stays the janitor for events
 * nobody claims, and buffers ambiguous ones while {@link isPending} is true.
 */
export class QueryStartGate {
  private active = 0;
  private readonly routes = new Map<string, Listener<QueryEventParams>>();
  private readonly held = new Map<string, QueryEventParams[]>();
  private readonly settledListeners = new Set<() => void>();
  private readonly subscription: { dispose(): void };

  constructor(subscribe: Subscribe) {
    this.subscription = subscribe((event) => this.dispatch(event));
  }

  /** Whether a query start request is in flight on any surface. */
  get isPending(): boolean {
    return this.active > 0;
  }

  /** Whether a surface currently routes events for `queryId`. */
  owns(queryId: string): boolean {
    return this.routes.has(queryId);
  }

  /**
   * Sends a request that starts a query and routes its events to the handler
   * `accept` returns. Events that arrived early are replayed before this
   * resolves. When `accept` returns no handler, the query is left unrouted.
   */
  async start<T extends { queryId: string }>(
    request: () => Promise<T>,
    accept: (result: T) => Listener<QueryEventParams> | undefined,
  ): Promise<T> {
    this.active += 1;
    try {
      const result = await request();
      const handler = accept(result);
      const early = this.held.get(result.queryId) ?? [];
      this.held.delete(result.queryId);
      if (handler) {
        this.routes.set(result.queryId, handler);
        for (const event of early) {
          this.dispatch(event);
        }
      }
      return result;
    } finally {
      this.active -= 1;
      if (this.active === 0) {
        this.held.clear();
        for (const listener of [...this.settledListeners]) {
          listener();
        }
      }
    }
  }

  /** Replaces the handler of a routed query, for example to drain it. */
  reroute(queryId: string, handler: Listener<QueryEventParams>): void {
    if (this.routes.has(queryId)) {
      this.routes.set(queryId, handler);
    }
  }

  /** Stops routing a query's events. */
  release(queryId: string): void {
    this.routes.delete(queryId);
  }

  /** Forgets every route and held event, for example after a core restart. */
  reset(): void {
    this.routes.clear();
    this.held.clear();
  }

  /** Fires when the last in-flight start settles. */
  onDidSettle(listener: () => void): { dispose(): void } {
    this.settledListeners.add(listener);
    return { dispose: () => this.settledListeners.delete(listener) };
  }

  dispose(): void {
    this.subscription.dispose();
    this.reset();
    this.settledListeners.clear();
  }

  private dispatch(event: QueryEventParams): void {
    const route = this.routes.get(event.queryId);
    if (route) {
      if (isTerminal(event)) {
        // Other listeners of this same event (the results panel's janitor)
        // must still see the query as owned, so release it afterwards.
        queueMicrotask(() => {
          if (this.routes.get(event.queryId) === route) {
            this.routes.delete(event.queryId);
          }
        });
      }
      route(event);
      return;
    }
    if (this.active === 0) {
      return;
    }
    const list = this.held.get(event.queryId);
    if (list) {
      list.push(event);
    } else if (this.held.size < MAX_HELD_QUERIES) {
      this.held.set(event.queryId, [event]);
    }
  }
}
