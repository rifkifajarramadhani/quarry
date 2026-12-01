import DataEditor, {
  CompactSelection,
  type DataEditorRef,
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
import type { Cell } from "../../src/protocol/generated";
import { parseHostToWebview, type ResultTab } from "../../src/shared/webview-messages";
import { formatCell, isNumericTypeName } from "./format";
import { type GridPosition, gridState, postToHost, saveGridState } from "./vscode-api";

const MAX_PAGES = 20;
const MAX_PENDING = 8;
/** Cap clipboard selection materialization so Ctrl+A on 1M rows never freezes the webview. */
const MAX_COPY_CELLS = 50_000;
const PARTIAL_REFETCH_MS = 250;
const PERSIST_DEBOUNCE_MS = 200;

const LOADING: GridCell = { kind: GridCellKind.Loading, allowOverlay: false };
const EMPTY_COPY: GridCell = {
  kind: GridCellKind.Text,
  data: "",
  displayData: "",
  copyData: "",
  allowOverlay: false,
  readonly: true,
};

interface Page {
  rows: Cell[][];
  totalKnown: number;
  complete: boolean;
  fetchedAt: number;
  cells?: (GridCell | undefined)[][] | undefined;
}
let nextRequest = 0;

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

function asGridCell(
  value: Cell,
  columnNumeric: boolean | undefined,
  nullOverride: Partial<Theme> | undefined,
): GridCell {
  const display = formatCell(value, columnNumeric);
  const data =
    value === null
      ? "NULL"
      : typeof value === "object"
        ? "preview" in value
          ? value.preview
          : value.previewHex
        : String(value);
  return {
    kind: GridCellKind.Text,
    data,
    displayData: display.text,
    // Copy full in-memory data rather than the 1,000-char truncated display text.
    copyData: data,
    allowOverlay: false,
    readonly: true,
    contentAlign: display.kind === "number" ? "right" : "left",
    ...(display.kind === "null" && nullOverride ? { themeOverride: nullOverride } : {}),
  };
}

export function ResultGrid({ result, pageSize }: { result: ResultTab; pageSize: number }) {
  const { resultId, rowCount, complete } = result;
  const grid = useRef<DataEditorRef | null>(null);
  const pages = useRef(new Map<number, Page>());
  const pending = useRef(new Map<number, number>());
  const [pageVersion, bumpPageVersion] = useState(0);
  const [fetchTick, bumpFetch] = useState(0);
  const [error, setError] = useState<string>();
  const [theme, setTheme] = useState(gridTheme);
  const [selection, setSelection] = useState<GridSelection>(() => ({
    columns: CompactSelection.empty(),
    rows: CompactSelection.empty(),
  }));
  const selected = selection.current?.cell;
  const selectedColumn = selected?.[0] ?? selection.columns.first();
  const [initial] = useState<GridPosition>(
    () => gridState().positions?.[resultId] ?? { column: 0, row: 0, widths: {} },
  );
  const [widths, setWidths] = useState(initial.widths);
  const widthsRef = useRef(widths);
  widthsRef.current = widths;
  const [visible, setVisible] = useState({ y: initial.row, height: 1 });
  const visibleRef = useRef(visible);
  visibleRef.current = visible;
  const restored = useRef(false);
  const position = useRef({ column: initial.column, row: initial.row });
  const persistTimer = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);

  const numericCols = useMemo(
    () => result.columns.map((column) => isNumericTypeName(column.typeName)),
    [result.columns],
  );
  const numericColsRef = useRef(numericCols);
  numericColsRef.current = numericCols;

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
  const nullOverrideRef = useRef(nullOverride);
  nullOverrideRef.current = nullOverride;

  // Invalidate cached GridCell wrappers when theme changes so NULL color/font refresh.
  useEffect(() => {
    void nullOverride;
    for (const page of pages.current.values()) {
      page.cells = undefined;
    }
    bumpPageVersion((version) => version + 1);
  }, [nullOverride]);

  const flushPersist = useCallback(
    (savedWidths: Record<number, number>) => {
      const states = Object.entries(gridState().positions ?? {}).filter(([id]) => id !== resultId);
      const next = Object.fromEntries(states.slice(-(MAX_PAGES - 1)));
      next[resultId] = { ...position.current, widths: savedWidths };
      saveGridState({ positions: next });
    },
    [resultId],
  );

  const schedulePersist = useCallback(
    (savedWidths: Record<number, number>) => {
      if (persistTimer.current !== undefined) {
        clearTimeout(persistTimer.current);
      }
      persistTimer.current = setTimeout(() => {
        persistTimer.current = undefined;
        flushPersist(savedWidths);
      }, PERSIST_DEBOUNCE_MS);
    },
    [flushPersist],
  );

  useEffect(
    () => () => {
      if (persistTimer.current !== undefined) {
        clearTimeout(persistTimer.current);
        flushPersist(widthsRef.current);
      }
    },
    [flushPersist],
  );

  // Sync canvas theme across light/dark/HC switches AND same-kind theme switches.
  useEffect(() => {
    const refreshTheme = () => setTheme(gridTheme());
    const observer = new MutationObserver(refreshTheme);
    for (const target of [document.body, document.documentElement]) {
      observer.observe(target, {
        attributes: true,
        attributeFilter: ["class", "style", "data-vscode-theme-id", "data-vscode-theme-kind"],
      });
    }
    if (document.head) {
      observer.observe(document.head, { childList: true, subtree: true, characterData: true });
    }
    return () => observer.disconnect();
  }, []);

  // Neutralize Glide's unescaped text/html clipboard payload so database values
  // containing HTML markup can never inject active HTML into paste targets.
  useEffect(() => {
    const stripHtml = (event: ClipboardEvent) => {
      if (!event.clipboardData) {
        return;
      }
      const plain = event.clipboardData.getData("text/plain");
      if (plain && event.clipboardData.types.includes("text/html")) {
        event.clipboardData.setData("text/html", "");
      }
    };
    window.addEventListener("copy", stripHtml);
    return () => window.removeEventListener("copy", stripHtml);
  }, []);

  const colCountRef = useRef(result.columns.length);
  colCountRef.current = result.columns.length;
  const rowCountRef = useRef(rowCount);
  rowCountRef.current = rowCount;
  const pageSizeRef = useRef(pageSize);
  pageSizeRef.current = pageSize;

  useEffect(() => {
    const onMessage = (event: MessageEvent<unknown>) => {
      const message = parseHostToWebview(event.data);
      if (!message || (message.type !== "rows" && message.type !== "rowsError")) {
        return;
      }
      const offset = pending.current.get(message.requestId);
      if (offset === undefined) {
        return;
      }
      pending.current.delete(message.requestId);
      if (message.type === "rowsError") {
        setError(message.message);
        bumpFetch((tick) => tick + 1);
        return;
      }
      if (message.resultId === resultId && message.offset === offset) {
        pages.current.delete(offset);
        pages.current.set(offset, {
          rows: message.rows,
          totalKnown: message.totalKnown,
          complete: message.complete,
          fetchedAt: Date.now(),
        });
        // Keep at least visible pages + 4 in cache to prevent fetch-evict livelock.
        const maxCache = Math.max(
          MAX_PAGES,
          Math.ceil(visibleRef.current.height / Math.max(1, pageSizeRef.current)) + 4,
        );
        while (pages.current.size > maxCache) {
          const oldest = pages.current.keys().next().value;
          if (oldest === undefined) {
            break;
          }
          pages.current.delete(oldest);
        }
        // Imperatively damage only the visible cells in the newly arrived page.
        const editor = grid.current;
        if (editor && message.rows.length > 0) {
          const visStart = Math.max(offset, visibleRef.current.y);
          const visEnd = Math.min(
            offset + message.rows.length,
            visibleRef.current.y + visibleRef.current.height + 2,
          );
          const damage: { cell: Item }[] = [];
          const colCount = colCountRef.current;
          for (let r = visStart; r < visEnd; r += 1) {
            for (let c = 0; c < colCount; c += 1) {
              damage.push({ cell: [c, r] });
            }
          }
          if (damage.length > 0) {
            editor.updateCells(damage);
          }
        }
        bumpPageVersion((version) => version + 1);
      }
      bumpFetch((tick) => tick + 1);
    };
    window.addEventListener("message", onMessage);
    return () => window.removeEventListener("message", onMessage);
  }, [resultId]);

  useEffect(() => {
    void fetchTick;
    if (rowCount === 0 || error) {
      return;
    }
    const end = Math.min(rowCount, visible.y + visible.height);
    // Include one lookahead page so continuous scrolling does not flash LOADING.
    const prefetchEnd = Math.min(rowCount, end + pageSize);
    const outstanding = new Set(pending.current.values());
    const now = Date.now();
    for (
      let offset = Math.floor(visible.y / pageSize) * pageSize;
      offset < prefetchEnd && pending.current.size < MAX_PENDING;
      offset += pageSize
    ) {
      const page = pages.current.get(offset);
      const needed = Math.min(pageSize, rowCount - offset);
      if (page) {
        const satisfied =
          page.complete ||
          page.rows.length >= needed ||
          (!complete && rowCount < offset + pageSize && now - page.fetchedAt < PARTIAL_REFETCH_MS);
        if (satisfied) {
          pages.current.delete(offset);
          pages.current.set(offset, page);
          continue;
        }
      }
      if (!outstanding.has(offset)) {
        const requestId = ++nextRequest;
        pending.current.set(requestId, offset);
        postToHost({ type: "fetchRows", requestId, resultId, offset, limit: pageSize });
      }
    }
  }, [resultId, pageSize, rowCount, complete, visible, error, fetchTick]);

  const restoreScroll = useCallback(() => {
    if (restored.current || !grid.current) {
      return;
    }
    const rows = rowCountRef.current;
    if (rows === 0) {
      return;
    }
    if (initial.row > 0 || initial.column > 0) {
      grid.current.scrollTo(
        initial.column,
        Math.min(initial.row, Math.max(0, rows - 1)),
        "both",
        0,
        0,
        { hAlign: "start", vAlign: "start" },
      );
    }
    restored.current = true;
  }, [initial]);

  useEffect(() => {
    if (restored.current || (rowCount === 0 && !complete)) {
      return;
    }
    if (initial.row === 0 && initial.column === 0) {
      restored.current = true;
    }
  }, [initial, rowCount, complete]);

  const columns = useMemo<SizedGridColumn[]>(
    () =>
      result.columns.map((column, index) => ({
        id: String(index),
        title: column.name,
        width: widths[index] ?? Math.max(100, Math.min(260, column.name.length * 10 + 48)),
      })),
    [result.columns, widths],
  );

  const getCellContent = useCallback(
    ([column, row]: Item): GridCell => {
      void pageVersion;
      const size = pageSizeRef.current;
      const offset = Math.floor(row / size) * size;
      const page = pages.current.get(offset);
      if (!page) {
        return LOADING;
      }
      const rowIdx = row - offset;
      const rowValues = page.rows[rowIdx];
      const value = rowValues?.[column];
      if (value === undefined) {
        return LOADING;
      }
      if (!page.cells) {
        page.cells = [];
      }
      let cachedRow = page.cells[rowIdx];
      if (!cachedRow) {
        cachedRow = [];
        page.cells[rowIdx] = cachedRow;
      }
      let cell = cachedRow[column];
      if (!cell) {
        cell = asGridCell(value, numericColsRef.current[column], nullOverrideRef.current);
        cachedRow[column] = cell;
      }
      return cell;
    },
    [pageVersion],
  );

  const getCellsForSelection = useCallback(
    (range: Rectangle): readonly (readonly GridCell[])[] => {
      const totalCells = range.width * range.height;
      const maxRows =
        totalCells > MAX_COPY_CELLS
          ? Math.max(1, Math.floor(MAX_COPY_CELLS / Math.max(1, range.width)))
          : range.height;
      const rows: GridCell[][] = [];
      for (let dy = 0; dy < maxRows; dy += 1) {
        const row: GridCell[] = [];
        const r = range.y + dy;
        for (let dx = 0; dx < range.width; dx += 1) {
          const cell = getCellContent([range.x + dx, r]);
          row.push(cell.kind === GridCellKind.Loading ? EMPTY_COPY : cell);
        }
        rows.push(row);
      }
      return rows;
    },
    [getCellContent],
  );

  const inspect = useCallback(
    ([column, row]: Item): void => {
      postToHost({ type: "inspect", resultId, row, column });
    },
    [resultId],
  );

  const applyWidth = useCallback(
    (index: number, size: number, persistNow: boolean): void => {
      const clamped = Math.max(50, Math.min(500, Math.round(size)));
      setWidths((prev) => {
        if (prev[index] === clamped) {
          return prev;
        }
        const next = { ...prev, [index]: clamped };
        if (persistNow) {
          flushPersist(next);
        }
        return next;
      });
    },
    [flushPersist],
  );

  const onColumnResize = useCallback(
    (_column: GridColumn, size: number, index: number) => {
      applyWidth(index, size, false);
    },
    [applyWidth],
  );

  const onColumnResizeEnd = useCallback(
    (_column: GridColumn, size: number, index: number) => {
      applyWidth(index, size, true);
    },
    [applyWidth],
  );

  const onVisible = useCallback(
    (region: Rectangle): void => {
      // Once Glide measures the real viewport height, apply saved scroll position
      // before accepting y=0 as the visible region.
      if (!restored.current && (initial.row > 0 || initial.column > 0)) {
        if (region.height > 1 && rowCountRef.current > 0) {
          requestAnimationFrame(() => restoreScroll());
        }
        if (region.y === 0) {
          return;
        }
      }
      const height = Math.max(1, region.height);
      setVisible((previous) =>
        previous.y === region.y && previous.height === height ? previous : { y: region.y, height },
      );
      if (
        restored.current &&
        (position.current.column !== region.x || position.current.row !== region.y)
      ) {
        position.current = { column: region.x, row: region.y };
        schedulePersist(widthsRef.current);
      }
    },
    [initial.column, initial.row, restoreScroll, schedulePersist],
  );

  const currentColWidth =
    selectedColumn !== undefined
      ? (widths[selectedColumn] ?? columns[selectedColumn]?.width ?? 160)
      : 160;

  return (
    <>
      <div className="grid-actions">
        <button type="button" disabled={!selected} onClick={() => selected && inspect(selected)}>
          Inspect cell
        </button>
        <button
          type="button"
          aria-label="Narrow selected column"
          disabled={selectedColumn === undefined}
          onClick={() =>
            selectedColumn !== undefined && applyWidth(selectedColumn, currentColWidth - 20, true)
          }
        >
          −
        </button>
        <button
          type="button"
          aria-label="Widen selected column"
          disabled={selectedColumn === undefined}
          onClick={() =>
            selectedColumn !== undefined && applyWidth(selectedColumn, currentColWidth + 20, true)
          }
        >
          +
        </button>
        {error && (
          <span role="alert">
            Could not load rows.{" "}
            <button type="button" onClick={() => setError(undefined)}>
              Retry
            </button>
          </span>
        )}
      </div>
      <div className="grid-wrap">
        <DataEditor
          ref={grid}
          width="100%"
          height="100%"
          columns={columns}
          rows={rowCount}
          rowMarkers="number"
          getCellContent={getCellContent}
          getCellsForSelection={getCellsForSelection}
          onCellActivated={inspect}
          gridSelection={selection}
          onGridSelectionChange={setSelection}
          onVisibleRegionChanged={onVisible}
          onColumnResize={onColumnResize}
          onColumnResizeEnd={onColumnResizeEnd}
          theme={theme}
        />
      </div>
    </>
  );
}
