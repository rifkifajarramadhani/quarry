import { useCallback, useEffect, useReducer, useRef } from "react";
import { parseHostToWebview, type QueryViewState } from "../../src/shared/webview-messages";
import { formatCell, formatCount, formatDuration } from "./format";
import {
  initialViewState,
  isCurrentPage,
  type Page,
  type PageTarget,
  reduceView,
} from "./results-state";
import { postToHost } from "./vscode-api";

export function App() {
  const [state, dispatch] = useReducer(reduceView, initialViewState);
  const latestRequest = useRef(0);
  const inFlight = useRef<(PageTarget & { requestId: number }) | null>(null);

  const fetchPage = useCallback((resultId: string, offset: number, limit: number) => {
    latestRequest.current += 1;
    const request = { requestId: latestRequest.current, resultId, offset };
    inFlight.current = request;
    postToHost({ type: "fetchRows", ...request, limit });
  }, []);

  useEffect(() => {
    const onMessage = (event: MessageEvent<unknown>) => {
      const message = parseHostToWebview(event.data);
      if (!message) {
        return;
      }
      switch (message.type) {
        case "query":
          dispatch({ type: "query", query: message.state });
          return;
        case "rows":
        case "rowsError": {
          const request = inFlight.current;
          if (!request || request.requestId !== message.requestId) {
            return;
          }
          inFlight.current = null;
          if (message.type === "rows") {
            dispatch({ type: "page", page: message });
          } else {
            dispatch({ type: "pageError", target: request, message: message.message });
          }
          return;
        }
      }
    };
    window.addEventListener("message", onMessage);
    postToHost({ type: "ready" });
    return () => window.removeEventListener("message", onMessage);
  }, []);

  // Fetch rows as they arrive (until a page is full) and once more when the
  // query finishes, then whenever the user changes page.
  const { query, page, offset } = state;
  const visiblePage = page && isCurrentPage(page, query?.resultId, offset) ? page : null;
  useEffect(() => {
    if (!query?.resultId) {
      return;
    }
    const pageFull = visiblePage !== null && visiblePage.rows.length >= query.pageSize;
    const stale =
      visiblePage === null ||
      (query.status === "finished" && !visiblePage.complete) ||
      (query.status === "running" && !pageFull && query.rowCount > visiblePage.totalKnown);
    const pending = inFlight.current;
    if (stale && (!pending || !isCurrentPage(pending, query.resultId, offset))) {
      fetchPage(query.resultId, offset, query.pageSize);
    }
  }, [query, visiblePage, offset, fetchPage]);

  if (!query) {
    return (
      <div className="empty">
        Run a statement with <kbd>Ctrl</kbd>+<kbd>Enter</kbd> to see results here.
      </div>
    );
  }

  return (
    <div className="results">
      <Header
        query={query}
        onCancel={() => postToHost({ type: "cancel", queryId: query.queryId })}
      />
      {query.error && <ErrorBox error={query.error} />}
      {state.pageError && <div className="notice">Could not load rows: {state.pageError}</div>}
      {query.resultId && (
        <>
          <Pager
            offset={offset}
            pageSize={query.pageSize}
            total={page?.totalKnown ?? query.rowCount}
            onGoto={(next) => dispatch({ type: "goto", offset: next })}
          />
          <Table query={query} page={visiblePage} />
        </>
      )}
    </div>
  );
}

function Header({ query, onCancel }: { query: QueryViewState; onCancel: () => void }) {
  let summary: string;
  switch (query.status) {
    case "running":
      summary = `Running… ${formatCount(query.rowCount)} rows`;
      break;
    case "finished":
      summary =
        query.rowsAffected !== null
          ? `${formatCount(query.rowsAffected)} rows affected in ${formatDuration(query.elapsedMs)}`
          : `${formatCount(query.rowCount)} rows in ${formatDuration(query.elapsedMs)}`;
      break;
    case "failed":
      summary = `Failed after ${formatDuration(query.elapsedMs)}`;
      break;
    case "lost":
      summary = "Result discarded";
      break;
  }
  return (
    <div className="header">
      <span className={`status status-${query.status}`}>{summary}</span>
      {query.truncated && (
        <span className="badge" title="The row cap stopped the read">
          Showing first {formatCount(query.rowCount)} rows
        </span>
      )}
      <code className="statement" title={query.statement}>
        {query.statement}
      </code>
      {query.status === "running" && (
        <button type="button" onClick={onCancel}>
          Cancel
        </button>
      )}
    </div>
  );
}

function ErrorBox({ error }: { error: NonNullable<QueryViewState["error"]> }) {
  return (
    <div className="error" role="alert">
      <strong>{error.code}</strong> {error.message}
      {error.position !== null && (
        <span className="position"> (at character {error.position})</span>
      )}
    </div>
  );
}

function Pager(props: {
  offset: number;
  pageSize: number;
  total: number;
  onGoto: (offset: number) => void;
}) {
  const { offset, pageSize, total, onGoto } = props;
  const last = Math.min(offset + pageSize, total);
  return (
    <div className="pager">
      <button
        type="button"
        disabled={offset === 0}
        onClick={() => onGoto(Math.max(0, offset - pageSize))}
      >
        ‹ Prev
      </button>
      <span>
        {total === 0
          ? "No rows"
          : `Rows ${formatCount(offset + 1)}–${formatCount(last)} of ${formatCount(total)}`}
      </span>
      <button
        type="button"
        disabled={offset + pageSize >= total}
        onClick={() => onGoto(offset + pageSize)}
      >
        Next ›
      </button>
    </div>
  );
}

function Table({ query, page }: { query: QueryViewState; page: Page | null }) {
  const rows = page?.rows ?? [];
  const firstRow = page?.offset ?? 0;
  return (
    <div className="table-wrap">
      <table>
        <thead>
          <tr>
            <th className="rownum">#</th>
            {query.columns.map((column, i) => (
              // Column names can repeat, so the index is part of the key.
              // biome-ignore lint/suspicious/noArrayIndexKey: positional columns have no other identity
              <th key={`${i}:${column.name}`} title={column.typeName ?? undefined}>
                {column.name}
              </th>
            ))}
          </tr>
        </thead>
        <tbody>
          {rows.map((row, r) => (
            // biome-ignore lint/suspicious/noArrayIndexKey: rows are positional within a page
            <tr key={firstRow + r}>
              <td className="rownum">{firstRow + r + 1}</td>
              {row.map((cell, c) => {
                const formatted = formatCell(cell);
                return (
                  // biome-ignore lint/suspicious/noArrayIndexKey: cells are positional
                  <td key={c} className={`cell cell-${formatted.kind}`}>
                    {formatted.text}
                  </td>
                );
              })}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}
