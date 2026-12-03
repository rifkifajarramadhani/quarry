import DataEditor, {
  CompactSelection,
  type GridCell,
  GridCellKind,
  type GridColumn,
  type GridSelection,
  type Item,
  type Rectangle,
  type SizedGridColumn,
  type Theme,
} from "@glideapps/glide-data-grid";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type {
  Cell,
  Column,
  FilterOperator,
  TableFilter,
  TableSort,
} from "../../../src/protocol/generated";
import {
  type CellDetailPayload,
  type PersistedTableViewState,
  parseTableViewHostToWebview,
  type TableQueryState,
  type TableViewInit,
  type TableViewWebviewToHost,
} from "../../../src/shared/table-view-messages";
import { formatCell, formatCount, formatDuration, isNumericTypeName } from "../format";
import { Badge, Banner, Button, SelectInput, SqlPreviewBlock, TextInput } from "../ui/primitives";
import { createWebviewBridge } from "../ui/vscode-bridge";
import "./table-view.css";

const MAX_PAGES = 20;
const LOADING_CELL: GridCell = { kind: GridCellKind.Loading, allowOverlay: false };
const LIMIT_OPTIONS = [100, 200, 500, 1000, 5000] as const;

const OPERATORS: readonly { value: FilterOperator; label: string; needsValue: boolean }[] = [
  { value: "eq", label: "=", needsValue: true },
  { value: "neq", label: "!=", needsValue: true },
  { value: "lt", label: "<", needsValue: true },
  { value: "lte", label: "<=", needsValue: true },
  { value: "gt", label: ">", needsValue: true },
  { value: "gte", label: ">=", needsValue: true },
  { value: "like", label: "LIKE", needsValue: true },
  { value: "ilike", label: "ILIKE", needsValue: true },
  { value: "in", label: "IN", needsValue: true },
  { value: "isNull", label: "IS NULL", needsValue: false },
  { value: "isNotNull", label: "IS NOT NULL", needsValue: false },
];

interface Page {
  rows: Cell[][];
  totalKnown: number;
  complete: boolean;
}

const bridge = createWebviewBridge<PersistedTableViewState, TableViewWebviewToHost>();
let nextReqId = 1;

function gridTheme(): Partial<Theme> {
  const css = getComputedStyle(document.body);
  const token = (name: string, fallback: string) =>
    css.getPropertyValue(`--vscode-${name}`).trim() || fallback;
  return {
    bgCell: token("editor-background", "#1e1e1e"),
    bgCellMedium: token("editor-background", "#1e1e1e"),
    bgHeader: token("sideBarSectionHeader-background", "#252526"),
    bgHeaderHovered: token("list-hoverBackground", "#2a2d2e"),
    bgHeaderHasFocus: token("list-inactiveSelectionBackground", "#37373d"),
    textDark: token("foreground", "#cccccc"),
    textLight: token("descriptionForeground", "#a6a6a6"),
    textHeader: token("foreground", "#cccccc"),
    textMedium: token("descriptionForeground", "#a6a6a6"),
    borderColor: token("contrastBorder", token("panel-border", "#454545")),
    accentColor: token("focusBorder", "#007fd4"),
    accentFg: token("button-foreground", "#ffffff"),
    accentLight: token("editor-selectionBackground", "#264f78"),
    fontFamily: token("editor-font-family", "monospace"),
    baseFontStyle: `${token("editor-font-size", "13px")} ${token("editor-font-family", "monospace")}`,
  };
}

function cellToPlainText(value: Cell): string {
  if (value === null) return "NULL";
  if (typeof value === "object") {
    return "preview" in value ? value.preview : value.previewHex;
  }
  return String(value);
}

function csvEscape(value: string): string {
  if (!/[",\r\n]/.test(value)) return value;
  return `"${value.replaceAll('"', '""')}"`;
}

function prettyJsonIfValid(text: string): { formatted: string; isJson: boolean } {
  if (!/^[\s]*[{[]/.test(text) || text.length > 512 * 1024) {
    return { formatted: text, isJson: false };
  }
  try {
    return { formatted: JSON.stringify(JSON.parse(text), null, 2), isJson: true };
  } catch {
    return { formatted: text, isJson: false };
  }
}

export function TableDataViewApp() {
  const restored = useMemo(() => bridge.getState(), []);
  const [init, setInit] = useState<TableViewInit | null>(null);
  const [query, setQuery] = useState<TableQueryState | null>(null);
  const [filters, setFilters] = useState<TableFilter[]>(() => restored?.filters ?? []);
  const [rawWhere, setRawWhere] = useState(() => restored?.rawWhere ?? "");
  const [sort, setSort] = useState<TableSort[]>(() => restored?.sort ?? []);
  const [limit, setLimit] = useState(() => restored?.limit ?? 200);
  const [offset, setOffset] = useState(() => restored?.offset ?? 0);
  const [widths, setWidths] = useState<Record<number, number>>(() => restored?.widths ?? {});
  const [inspectorOpen, setInspectorOpen] = useState(() => restored?.inspectorOpen ?? false);
  const [sqlPreviewOpen, setSqlPreviewOpen] = useState(false);

  // Filter builder draft inputs
  const [draftCol, setDraftCol] = useState("");
  const [draftOp, setDraftOp] = useState<FilterOperator>("eq");
  const [draftVal, setDraftVal] = useState("");

  // Grid state & bounded 20-page LRU cache
  const pagesRef = useRef(new Map<number, Page>());
  const pendingRef = useRef(new Map<number, number>());
  const [pageVersion, bumpPageVersion] = useState(0);
  const [rowsError, setRowsError] = useState<string | null>(null);
  const [theme, setTheme] = useState(gridTheme);
  const [selection, setSelection] = useState<GridSelection>(() => ({
    columns: CompactSelection.empty(),
    rows: CompactSelection.empty(),
  }));
  const [cellDetail, setCellDetail] = useState<CellDetailPayload | null>(null);
  const [cellError, setCellError] = useState<string | null>(null);
  const [copiedNotice, setCopiedNotice] = useState<string | null>(null);

  const pageSize = init?.pageSize ?? 200;
  const activeResultId = query?.resultId ?? null;
  const columns: Column[] = query?.columns ?? [];
  const totalRows = query?.rowCount ?? 0;

  const triggerBrowse = useCallback(
    (next: {
      filters?: TableFilter[];
      rawWhere?: string;
      sort?: TableSort[];
      limit?: number;
      offset?: number;
    }) => {
      const f = next.filters ?? filters;
      const w = next.rawWhere ?? rawWhere;
      const s = next.sort ?? sort;
      const l = next.limit ?? limit;
      const o = next.offset ?? offset;
      pagesRef.current.clear();
      pendingRef.current.clear();
      setRowsError(null);
      setCellDetail(null);
      bumpPageVersion((v) => v + 1);
      bridge.post({ type: "browse", filters: f, rawWhere: w, sort: s, limit: l, offset: o });
    },
    [filters, rawWhere, sort, limit, offset],
  );

  // Watch VS Code theme class changes.
  useEffect(() => {
    const observer = new MutationObserver(() => setTheme(gridTheme()));
    observer.observe(document.body, { attributes: true, attributeFilter: ["class", "style"] });
    return () => observer.disconnect();
  }, []);

  // Persist non-secret UI state.
  useEffect(() => {
    if (!init) return;
    bridge.setState({ filters, rawWhere, sort, limit, offset, widths, inspectorOpen });
  }, [init, filters, rawWhere, sort, limit, offset, widths, inspectorOpen]);

  // Listen to host messages.
  const initLoadedRef = useRef(false);
  useEffect(() => {
    const onMessage = (event: MessageEvent<unknown>) => {
      const msg = parseTableViewHostToWebview(event.data);
      if (!msg) return;
      switch (msg.type) {
        case "init":
          setInit(msg.payload);
          if (!initLoadedRef.current) {
            initLoadedRef.current = true;
            bridge.post({
              type: "browse",
              filters,
              rawWhere,
              sort,
              limit: restored?.limit ?? msg.payload.pageSize,
              offset,
            });
          }
          return;
        case "query":
          setQuery((prev) => {
            if (prev?.resultId !== msg.state.resultId) {
              pagesRef.current.clear();
              pendingRef.current.clear();
            }
            return msg.state;
          });
          if (msg.state.columns.length > 0) {
            setDraftCol((prev) => prev || msg.state.columns[0]?.name || "");
          }
          bumpPageVersion((v) => v + 1);
          return;
        case "rows": {
          if (msg.resultId !== activeResultId && activeResultId !== null) {
            return;
          }
          const pageIndex = Math.floor(msg.offset / pageSize);
          if (pendingRef.current.get(pageIndex) === msg.requestId) {
            pendingRef.current.delete(pageIndex);
          }
          const cache = pagesRef.current;
          cache.delete(pageIndex);
          cache.set(pageIndex, {
            rows: msg.rows,
            totalKnown: msg.totalKnown,
            complete: msg.complete,
          });
          while (cache.size > MAX_PAGES) {
            const oldest = cache.keys().next().value;
            if (oldest !== undefined) cache.delete(oldest);
          }
          setRowsError(null);
          bumpPageVersion((v) => v + 1);
          return;
        }
        case "rowsError":
          setRowsError(msg.message);
          return;
        case "cellDetail":
          setCellDetail(msg.detail);
          setCellError(null);
          return;
        case "cellError":
          setCellError(msg.message);
          return;
      }
    };
    window.addEventListener("message", onMessage);
    bridge.post({ type: "ready" });
    return () => window.removeEventListener("message", onMessage);
  }, [activeResultId, filters, offset, pageSize, rawWhere, restored?.limit, sort]);

  const requestPage = useCallback(
    (pageIndex: number) => {
      if (!activeResultId || pageIndex < 0) return;
      if (pagesRef.current.has(pageIndex) || pendingRef.current.has(pageIndex)) return;
      const reqId = nextReqId++;
      pendingRef.current.set(pageIndex, reqId);
      bridge.post({
        type: "fetchRows",
        requestId: reqId,
        resultId: activeResultId,
        offset: pageIndex * pageSize,
        limit: pageSize,
      });
    },
    [activeResultId, pageSize],
  );

  // Trigger initial page fetch when resultId appears.
  useEffect(() => {
    if (activeResultId && totalRows > 0 && !pagesRef.current.has(0)) {
      requestPage(0);
    }
  }, [activeResultId, totalRows, requestPage]);

  const numericCols = useMemo(
    () => columns.map((col) => isNumericTypeName(col.typeName)),
    [columns],
  );

  const nullOverride = useMemo<Partial<Theme> | undefined>(
    () =>
      theme.textLight
        ? {
            textDark: theme.textLight,
            baseFontStyle: `italic ${theme.baseFontStyle ?? "13px monospace"}`,
          }
        : undefined,
    [theme.textLight, theme.baseFontStyle],
  );

  const gridColumns = useMemo<GridColumn[]>(
    () =>
      columns.map((col, idx) => {
        const sortEntry = sort.find((s) => s.column === col.name);
        const arrow = sortEntry ? (sortEntry.descending ? " ↓" : " ↑") : "";
        const pk = col.isPrimaryKey ? " 🔑" : "";
        return {
          id: String(idx),
          title: `${col.name}${pk}${arrow}`,
          width: widths[idx] ?? 150,
        };
      }),
    [columns, sort, widths],
  );

  const getCellContent = useCallback(
    ([col, row]: Item): GridCell => {
      void pageVersion;
      const pageIndex = Math.floor(row / pageSize);
      const page = pagesRef.current.get(pageIndex);
      if (!page) {
        return LOADING_CELL;
      }
      const value = page.rows[row - pageIndex * pageSize]?.[col];
      if (value === undefined) {
        return LOADING_CELL;
      }
      const display = formatCell(value, numericCols[col]);
      const data = cellToPlainText(value);
      return {
        kind: GridCellKind.Text,
        data,
        displayData: display.text,
        copyData: data,
        allowOverlay: false,
        readonly: true,
        contentAlign: display.kind === "number" ? "right" : "left",
        ...(display.kind === "null" && nullOverride ? { themeOverride: nullOverride } : {}),
      };
    },
    [numericCols, nullOverride, pageSize, pageVersion],
  );

  const onVisibleRegionChanged = useCallback(
    (range: Rectangle) => {
      if (!activeResultId) return;
      const firstPage = Math.floor(range.y / pageSize);
      const lastPage = Math.floor((range.y + range.height) / pageSize);
      for (let p = firstPage; p <= lastPage; p += 1) {
        requestPage(p);
      }
    },
    [activeResultId, pageSize, requestPage],
  );

  const onHeaderClicked = useCallback(
    (colIndex: number) => {
      const col = columns[colIndex];
      if (!col) return;
      const existing = sort.find((s) => s.column === col.name);
      let nextSort: TableSort[];
      if (!existing) {
        nextSort = [{ column: col.name, descending: false }];
      } else if (!existing.descending) {
        nextSort = [{ column: col.name, descending: true }];
      } else {
        nextSort = [];
      }
      setSort(nextSort);
      setOffset(0);
      triggerBrowse({ sort: nextSort, offset: 0 });
    },
    [columns, sort, triggerBrowse],
  );

  const onColumnResize = useCallback((_col: GridColumn, newSize: number, colIndex: number) => {
    setWidths((prev) => ({ ...prev, [colIndex]: Math.max(60, Math.round(newSize)) }));
  }, []);

  const selectedCell = selection.current?.cell;
  useEffect(() => {
    if (!inspectorOpen || !selectedCell || !activeResultId) return;
    const [col, row] = selectedCell;
    bridge.post({ type: "fetchCell", resultId: activeResultId, row, column: col });
  }, [inspectorOpen, selectedCell, activeResultId]);

  const addFilter = () => {
    const col = draftCol || columns[0]?.name;
    if (!col) return;
    const opInfo = OPERATORS.find((o) => o.value === draftOp);
    if (opInfo?.needsValue && !draftVal.trim()) return;
    const next: TableFilter[] = [
      ...filters,
      {
        column: col,
        operator: draftOp,
        ...(opInfo?.needsValue ? { value: draftVal } : {}),
      },
    ];
    setFilters(next);
    setDraftVal("");
    setOffset(0);
    triggerBrowse({ filters: next, offset: 0 });
  };

  const removeFilter = (index: number) => {
    const next = filters.filter((_, i) => i !== index);
    setFilters(next);
    setOffset(0);
    triggerBrowse({ filters: next, offset: 0 });
  };

  const clearAllFilters = () => {
    setFilters([]);
    setRawWhere("");
    setSort([]);
    setOffset(0);
    triggerBrowse({ filters: [], rawWhere: "", sort: [], offset: 0 });
  };

  const copyText = async (label: string, text: string) => {
    try {
      await navigator.clipboard.writeText(text);
      setCopiedNotice(`Copied ${label}`);
      setTimeout(() => setCopiedNotice(null), 2000);
    } catch {
      setCopiedNotice("Clipboard unavailable");
    }
  };

  const getSelectedRowCells = (): Cell[] | undefined => {
    if (!selectedCell) return undefined;
    const [, row] = selectedCell;
    const pageIndex = Math.floor(row / pageSize);
    return pagesRef.current.get(pageIndex)?.rows[row - pageIndex * pageSize];
  };

  const copyRowAsJson = () => {
    const row = getSelectedRowCells();
    if (!row) return;
    const obj: Record<string, unknown> = {};
    columns.forEach((col, i) => {
      const val = row[i];
      obj[col.name] = val === undefined ? null : val;
    });
    void copyText("row as JSON", JSON.stringify(obj, null, 2));
  };

  const copyRowAsCsv = () => {
    const row = getSelectedRowCells();
    if (!row) return;
    const line = row.map((cell) => csvEscape(cell === null ? "" : cellToPlainText(cell))).join(",");
    void copyText("row as CSV", line);
  };

  const activeOpNeedsValue = OPERATORS.find((o) => o.value === draftOp)?.needsValue ?? true;

  return (
    <div className="tv-root">
      <div className="tv-toolbar">
        <div className="q-row">
          <strong>{init?.title ?? "Table"}</strong>
          {init ? <Badge tone={init.environment}>{init.environment}</Badge> : null}
          {init?.isView ? <Badge>View</Badge> : null}
          {init?.readOnly ? <Badge>Read-only</Badge> : null}
          {query?.status === "running" ? (
            <span className="q-muted">Loading… {formatCount(query.rowCount)} rows</span>
          ) : query?.status === "finished" ? (
            <span className="q-muted">
              {formatCount(query.rowCount)} rows in {formatDuration(query.elapsedMs)}
            </span>
          ) : null}
        </div>
        <div className="q-row">
          {query?.status === "running" ? (
            <Button
              size="sm"
              variant="danger"
              onClick={() => bridge.post({ type: "cancel", queryId: query.queryId })}
            >
              Cancel
            </Button>
          ) : null}
          <Button size="sm" onClick={() => triggerBrowse({})}>
            Refresh
          </Button>
          <Button
            size="sm"
            variant={sqlPreviewOpen ? "primary" : "secondary"}
            onClick={() => setSqlPreviewOpen((open) => !open)}
          >
            SQL
          </Button>
          <Button
            size="sm"
            disabled={!activeResultId || query?.status !== "finished"}
            onClick={() => {
              if (activeResultId) {
                bridge.post({ type: "exportResult", resultId: activeResultId });
              }
            }}
          >
            Export…
          </Button>
          <Button
            size="sm"
            variant={inspectorOpen ? "primary" : "secondary"}
            onClick={() => setInspectorOpen((open) => !open)}
          >
            Inspector
          </Button>
        </div>
      </div>

      <div className="tv-filter-bar">
        <div className="q-row">
          <SelectInput
            aria-label="Filter column"
            className="tv-compact-input"
            value={draftCol}
            onChange={(e) => setDraftCol(e.target.value)}
          >
            {columns.length === 0 ? <option value="">Column…</option> : null}
            {columns.map((c) => (
              <option key={c.name} value={c.name}>
                {c.name}
              </option>
            ))}
          </SelectInput>
          <SelectInput
            aria-label="Filter operator"
            className="tv-compact-input"
            value={draftOp}
            onChange={(e) => setDraftOp(e.target.value as FilterOperator)}
          >
            {OPERATORS.map((op) => (
              <option key={op.value} value={op.value}>
                {op.label}
              </option>
            ))}
          </SelectInput>
          {activeOpNeedsValue ? (
            <TextInput
              aria-label="Filter value"
              className="tv-compact-input"
              placeholder={draftOp === "in" ? "val1, val2" : "Value…"}
              value={draftVal}
              onChange={(e) => setDraftVal(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === "Enter") {
                  e.preventDefault();
                  addFilter();
                }
              }}
            />
          ) : null}
          <Button size="sm" onClick={addFilter}>
            + Filter
          </Button>
          <TextInput
            aria-label="Raw WHERE clause"
            className="tv-compact-input"
            style={{ flex: 1, minWidth: 160 }}
            placeholder="Optional raw WHERE clause (e.g. amount > 100)"
            value={rawWhere}
            onChange={(e) => setRawWhere(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter") {
                e.preventDefault();
                setOffset(0);
                triggerBrowse({ rawWhere, offset: 0 });
              }
            }}
          />
          <Button
            size="sm"
            variant="primary"
            onClick={() => {
              setOffset(0);
              triggerBrowse({ offset: 0 });
            }}
          >
            Apply
          </Button>
          {filters.length > 0 || rawWhere.trim() || sort.length > 0 ? (
            <Button size="sm" variant="ghost" onClick={clearAllFilters}>
              Clear
            </Button>
          ) : null}
        </div>

        {filters.length > 0 || sort.length > 0 ? (
          <div className="tv-chips">
            {filters.map((f, i) => (
              <span key={`${f.column}:${f.operator}:${f.value ?? ""}`} className="tv-chip">
                {f.column} {OPERATORS.find((o) => o.value === f.operator)?.label ?? f.operator}
                {f.value !== undefined ? ` ${f.value}` : ""}
                <button
                  type="button"
                  aria-label={`Remove filter ${f.column}`}
                  onClick={() => removeFilter(i)}
                >
                  ×
                </button>
              </span>
            ))}
            {sort.map((s) => (
              <span key={s.column} className="tv-chip">
                ORDER BY {s.column} {s.descending ? "DESC" : "ASC"}
              </span>
            ))}
          </div>
        ) : null}
      </div>

      {sqlPreviewOpen && query?.sql ? (
        <div className="tv-sql-popover">
          <div className="q-row" style={{ justifyContent: "space-between" }}>
            <strong className="q-label">Generated SQL (Rust)</strong>
            <Button
              size="sm"
              onClick={() => bridge.post({ type: "openSqlInEditor", sql: query.sql })}
            >
              Open SQL in Editor
            </Button>
          </div>
          <SqlPreviewBlock sql={query.sql} />
        </div>
      ) : null}

      {query?.error ? (
        <div style={{ padding: "6px 10px" }}>
          <Banner tone="error" title={query.error.code}>
            {query.error.message}
          </Banner>
        </div>
      ) : null}
      {rowsError ? (
        <div style={{ padding: "6px 10px" }}>
          <Banner tone="error">{rowsError}</Banner>
        </div>
      ) : null}

      <div className="tv-workspace">
        <div className="tv-grid-pane">
          {gridColumns.length > 0 ? (
            <DataEditor
              width="100%"
              height="100%"
              theme={theme}
              columns={gridColumns}
              rows={totalRows}
              getCellContent={getCellContent}
              onVisibleRegionChanged={onVisibleRegionChanged}
              onHeaderClicked={onHeaderClicked}
              onColumnResize={onColumnResize as (c: GridColumn, n: number, i: number) => void}
              gridSelection={selection}
              onGridSelectionChange={setSelection}
              smoothScrollX
              smoothScrollY
              rowMarkers="number"
              columnSelect="none"
            />
          ) : (
            <div className="q-body q-muted">
              {query?.status === "running" ? "Loading table rows…" : "No columns returned."}
            </div>
          )}
        </div>

        {inspectorOpen ? (
          <aside className="tv-inspector" aria-label="Cell detail inspector">
            <div className="tv-inspector-header">
              <strong>Cell Inspector</strong>
              <Button size="sm" variant="ghost" onClick={() => setInspectorOpen(false)}>
                ×
              </Button>
            </div>
            <div className="tv-inspector-body">
              {!selectedCell ? (
                <span className="q-muted">
                  Select any cell in the grid to inspect its full value.
                </span>
              ) : cellError ? (
                <Banner tone="error">{cellError}</Banner>
              ) : cellDetail ? (
                <>
                  <div className="q-row" style={{ justifyContent: "space-between" }}>
                    <strong>{cellDetail.columnName}</strong>
                    <Badge>{cellDetail.typeName ?? "unknown"}</Badge>
                  </div>
                  <div className="q-hint">
                    Row {cellDetail.row + 1} · {cellDetail.cell.binary ? "Binary" : "Text"} ·{" "}
                    {formatCount(cellDetail.cell.len)} bytes
                    {cellDetail.cell.truncated ? " (truncated)" : ""}
                  </div>
                  <div className="q-row">
                    <Button
                      size="sm"
                      onClick={() => void copyText("cell", cellDetail.cell.text ?? "NULL")}
                    >
                      Copy Cell
                    </Button>
                    <Button size="sm" onClick={copyRowAsJson}>
                      Copy Row JSON
                    </Button>
                    <Button size="sm" onClick={copyRowAsCsv}>
                      Copy Row CSV
                    </Button>
                  </div>
                  {copiedNotice ? <span className="q-hint">{copiedNotice}</span> : null}
                  {(() => {
                    const raw = cellDetail.cell.text;
                    if (raw === null) {
                      return <pre className="q-code">NULL</pre>;
                    }
                    const { formatted, isJson } = cellDetail.cell.binary
                      ? { formatted: raw, isJson: false }
                      : prettyJsonIfValid(raw);
                    return (
                      <>
                        {isJson ? <Badge>Formatted JSON</Badge> : null}
                        <pre className="q-code">{formatted}</pre>
                      </>
                    );
                  })()}
                </>
              ) : (
                <span className="q-muted">Loading cell…</span>
              )}
            </div>
          </aside>
        ) : null}
      </div>

      <footer className="tv-status-bar">
        <div className="q-row">
          <span>{init?.profileLabel}</span>
          {query?.truncated ? <Badge>Row cap reached</Badge> : null}
        </div>
        <div className="q-row">
          <label className="q-row" htmlFor="tv-limit">
            <span>Limit</span>
            <SelectInput
              id="tv-limit"
              className="tv-compact-input"
              value={String(limit)}
              onChange={(e) => {
                const nextLimit = Number(e.target.value);
                setLimit(nextLimit);
                setOffset(0);
                triggerBrowse({ limit: nextLimit, offset: 0 });
              }}
            >
              {LIMIT_OPTIONS.map((n) => (
                <option key={n} value={String(n)}>
                  {n}
                </option>
              ))}
            </SelectInput>
          </label>
          <Button
            size="sm"
            disabled={offset === 0}
            onClick={() => {
              const nextOffset = Math.max(0, offset - limit);
              setOffset(nextOffset);
              triggerBrowse({ offset: nextOffset });
            }}
          >
            Prev
          </Button>
          <span>Offset {formatCount(offset)}</span>
          <Button
            size="sm"
            disabled={totalRows < limit}
            onClick={() => {
              const nextOffset = offset + limit;
              setOffset(nextOffset);
              triggerBrowse({ offset: nextOffset });
            }}
          >
            Next
          </Button>
        </div>
      </footer>
    </div>
  );
}

// Keep SizedGridColumn type referenced cleanly for strict unused-import checks.
export type _TableViewGridColumn = SizedGridColumn;
