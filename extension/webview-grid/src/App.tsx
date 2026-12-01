import { useEffect, useState } from "react";
import { parseHostToWebview, type QueryViewState } from "../../src/shared/webview-messages";
import { formatCount, formatDuration } from "./format";
import { ResultGrid } from "./ResultGrid";
import { gridState, postToHost, saveGridState } from "./vscode-api";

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

  if (!query) {
    return (
      <div className="empty">
        Run a statement with <kbd>Ctrl</kbd>+<kbd>Enter</kbd> to see results here.
      </div>
    );
  }

  const tabs = query.results ?? [];
  const selected = selection.queryId === query.queryId ? selection.tab : undefined;
  const result =
    selected === "messages"
      ? undefined
      : (tabs.find((tab) => tab.resultId === selected) ?? tabs.at(-1));
  const active = result?.resultId ?? "messages";
  const choose = (tab: string) => {
    const next = { queryId: query.queryId, tab };
    setSelection(next);
    saveGridState(next);
    if (tab !== "messages") {
      postToHost({ type: "selectResult", resultId: tab });
    }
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
      <nav className="result-tabs" aria-label="Query results">
        {tabs.map((tab) => (
          <button
            key={tab.resultId}
            type="button"
            aria-pressed={active === tab.resultId}
            onClick={() => choose(tab.resultId)}
          >
            Result {tab.statementIndex + 1}
          </button>
        ))}
        <button
          type="button"
          aria-pressed={active === "messages"}
          onClick={() => choose("messages")}
        >
          Messages
        </button>
      </nav>
      {result ? (
        <ResultGrid key={result.resultId} result={result} pageSize={query.pageSize} />
      ) : (
        <div className="query-messages">
          {query.messages?.length ? query.messages.join("\n") : "No messages."}
        </div>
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
