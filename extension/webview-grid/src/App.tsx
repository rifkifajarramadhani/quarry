import { useEffect, useState } from "react";
import { parseHostToWebview, type QueryViewState } from "../../src/shared/webview-messages";
import { formatCount, formatDuration } from "./format";
import { ResultGrid } from "./ResultGrid";
import { gridState, postToHost, saveGridState } from "./vscode-api";

const IS_MAC = typeof navigator !== "undefined" && /mac/i.test(navigator.platform);

export function App() {
  const [query, setQuery] = useState<QueryViewState | null>(null);
  const [selection, setSelection] = useState(() => {
    const { queryId, tab } = gridState();
    return { queryId, tab };
  });

  useEffect(() => {
    const onMessage = (event: MessageEvent<unknown>) => {
      const message = parseHostToWebview(event.data);
      if (message?.type === "query") {
        setQuery(message.state);
      }
    };
    window.addEventListener("message", onMessage);
    postToHost({ type: "ready" });
    return () => window.removeEventListener("message", onMessage);
  }, []);

  const tabs = query?.results ?? [];
  const selected = query && selection.queryId === query.queryId ? selection.tab : undefined;
  const result =
    selected === "messages"
      ? undefined
      : (tabs.find((tab) => tab.resultId === selected) ?? tabs[0]);
  const active = result?.resultId ?? "messages";

  // Keep host export target synced with the visible tab after panel reveal or query change.
  useEffect(() => {
    if (!query) {
      return;
    }
    postToHost({ type: "selectResult", resultId: result?.resultId ?? null });
  }, [query, result?.resultId]);

  if (!query) {
    return (
      <div className="empty">
        Run a statement with <kbd>{IS_MAC ? "Cmd" : "Ctrl"}</kbd>+<kbd>Enter</kbd> to see results
        here.
      </div>
    );
  }

  const choose = (tab: string) => {
    const next = { queryId: query.queryId, tab };
    setSelection(next);
    saveGridState(next);
    postToHost({ type: "selectResult", resultId: tab === "messages" ? null : tab });
  };

  return (
    <div className="results">
      <Header
        query={
          result
            ? {
                ...query,
                rowsAffected: null,
                rowCount: result.rowCount,
                truncated: result.truncated,
              }
            : query
        }
        onCancel={() => postToHost({ type: "cancel", queryId: query.queryId })}
      />
      {query.error && <ErrorBox error={query.error} />}
      <div className="result-tabs" role="tablist" aria-label="Query results">
        {tabs.map((tab) => (
          <button
            key={tab.resultId}
            type="button"
            role="tab"
            aria-selected={active === tab.resultId}
            onClick={() => choose(tab.resultId)}
          >
            Result {tab.statementIndex + 1}
          </button>
        ))}
        <button
          type="button"
          role="tab"
          aria-selected={active === "messages"}
          onClick={() => choose("messages")}
        >
          Messages
        </button>
      </div>
      {result ? (
        <ResultGrid key={result.resultId} result={result} pageSize={query.pageSize} />
      ) : query.messages?.length ? (
        <div className="query-messages">{query.messages.join("\n")}</div>
      ) : !query.error ? (
        <div className="query-messages">No messages.</div>
      ) : null}
    </div>
  );
}

function rowWord(count: number): string {
  return count === 1 ? "row" : "rows";
}

function Header({ query, onCancel }: { query: QueryViewState; onCancel: () => void }) {
  let summary: string;
  switch (query.status) {
    case "running":
      summary = `Running… ${formatCount(query.rowCount)} ${rowWord(query.rowCount)}`;
      break;
    case "finished":
      summary =
        query.rowsAffected !== null
          ? `${formatCount(query.rowsAffected)} ${rowWord(query.rowsAffected)} affected in ${formatDuration(query.elapsedMs)}`
          : `${formatCount(query.rowCount)} ${rowWord(query.rowCount)} in ${formatDuration(query.elapsedMs)}`;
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
      <strong>
        {error.code}
        {error.sqlstate ? ` (${error.sqlstate})` : ""}
      </strong>{" "}
      {error.message}
      {error.position !== null && (
        <span className="position"> (at character {error.position})</span>
      )}
    </div>
  );
}
