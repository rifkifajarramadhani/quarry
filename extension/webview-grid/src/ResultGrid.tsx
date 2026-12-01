import DataEditor, {
  CompactSelection,
  type DataEditorRef,
  type GridCell,
  GridCellKind,
  type GridColumn,
  type GridSelection,
  type Item,
  type Rectangle,
  type Theme,
} from "@glideapps/glide-data-grid";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { Cell } from "../../src/protocol/generated";
import { parseHostToWebview, type ResultTab } from "../../src/shared/webview-messages";
import { formatCell } from "./format";
import { type GridPosition, gridState, postToHost, saveGridState } from "./vscode-api";

const MAX_PAGES = 20;
const MAX_PENDING = 8;
const LOADING: GridCell = { kind: GridCellKind.Loading, allowOverlay: false };
interface Page {
  rows: Cell[][];
  totalKnown: number;
  complete: boolean;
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
    accentLight: token("editor-selectionBackground", "#264f78"),
    fontFamily: token("editor-font-family", "monospace"),
  };
}

function asGridCell(value: Cell, dim: string | undefined): GridCell {
  const display = formatCell(value);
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
    allowOverlay: false,
    readonly: true,
    contentAlign: display.kind === "number" ? "right" : "left",
    ...(display.kind === "null" && dim ? { themeOverride: { textDark: dim } } : {}),
  };
}

export function ResultGrid({ result, pageSize }: { result: ResultTab; pageSize: number }) {
  const { resultId, rowCount, complete } = result;
  const grid = useRef<DataEditorRef | null>(null);
  const pages = useRef(new Map<number, Page>());
  const pending = useRef(new Map<number, number>());
  const [revision, update] = useState(0);
  const [error, setError] = useState<string>();
  const [theme, setTheme] = useState(gridTheme);
  const [selection, setSelection] = useState<GridSelection>(() => ({
    columns: CompactSelection.empty(),
    rows: CompactSelection.empty(),
  }));
  const selected = selection.current?.cell;
  const [initial] = useState<GridPosition>(
    () => gridState().positions?.[resultId] ?? { column: 0, row: 0, widths: {} },
  );
  const [widths, setWidths] = useState(initial.widths);
  const [visible, setVisible] = useState({ y: initial.row, height: 1 });
  const restored = useRef(false);
  const position = useRef({ column: initial.column, row: initial.row });

  const persist = useCallback(
    (savedWidths: Record<number, number>) => {
      const states = Object.entries(gridState().positions ?? {}).filter(([id]) => id !== resultId);
      const next = Object.fromEntries(states.slice(-(MAX_PAGES - 1)));
      next[resultId] = { ...position.current, widths: savedWidths };
      saveGridState({ positions: next });
    },
    [resultId],
  );

  useEffect(() => {
    const observer = new MutationObserver(() => setTheme(gridTheme()));
    for (const target of [document.body, document.documentElement]) {
      observer.observe(target, { attributes: true, attributeFilter: ["class", "style"] });
    }
    return () => observer.disconnect();
  }, []);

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
      } else if (message.resultId === resultId && message.offset === offset) {
        pages.current.delete(offset);
        pages.current.set(offset, message);
        if (pages.current.size > MAX_PAGES) {
          const oldest = pages.current.keys().next().value;
          if (oldest !== undefined) {
            pages.current.delete(oldest);
          }
        }
      }
      update((version) => version + 1);
    };
    window.addEventListener("message", onMessage);
    return () => window.removeEventListener("message", onMessage);
  }, [resultId]);

  useEffect(() => {
    // Each page response frees a pending slot for the visible region.
    void revision;
    if (rowCount === 0 || error) {
      return;
    }
    const end = Math.min(rowCount, visible.y + visible.height);
    const outstanding = new Set(pending.current.values());
    for (
      let offset = Math.floor(visible.y / pageSize) * pageSize;
      offset < end && pending.current.size < MAX_PENDING;
      offset += pageSize
    ) {
      const page = pages.current.get(offset);
      const needed = Math.min(pageSize, rowCount - offset);
      if (page && (page.rows.length >= needed || page.complete)) {
        pages.current.delete(offset);
        pages.current.set(offset, page);
        continue;
      }
      if (!outstanding.has(offset)) {
        const requestId = ++nextRequest;
        pending.current.set(requestId, offset);
        postToHost({ type: "fetchRows", requestId, resultId, offset, limit: pageSize });
      }
    }
  }, [resultId, pageSize, rowCount, visible, error, revision]);

  useEffect(() => {
    if (restored.current || (rowCount === 0 && !complete)) {
      return;
    }
    const frame = requestAnimationFrame(() => {
      grid.current?.scrollTo(
        initial.column,
        Math.min(initial.row, Math.max(0, rowCount - 1)),
        "both",
        0,
        0,
        { hAlign: "start", vAlign: "start" },
      );
      restored.current = true;
    });
    return () => cancelAnimationFrame(frame);
  }, [initial, rowCount, complete]);

  const columns = useMemo<GridColumn[]>(
    () =>
      result.columns.map((column, index) => ({
        id: String(index),
        title: column.name,
        width: widths[index] ?? 160,
      })),
    [result.columns, widths],
  );

  const content = useMemo(() => {
    // A new getter invalidates the canvas after a fetched page is installed.
    void revision;
    return ([column, row]: Item): GridCell => {
      const offset = Math.floor(row / pageSize) * pageSize;
      const value = pages.current.get(offset)?.rows[row - offset]?.[column];
      return value === undefined ? LOADING : asGridCell(value, theme.textLight);
    };
  }, [pageSize, revision, theme.textLight]);

  function inspect([column, row]: Item): void {
    postToHost({ type: "inspect", resultId, row, column });
  }

  function resizeColumn(index: number, size: number): void {
    const next = { ...widths, [index]: Math.max(50, Math.min(500, size)) };
    setWidths(next);
    persist(next);
  }

  const onVisible = useCallback(
    (region: Rectangle): void => {
      const height = Math.max(1, region.height);
      setVisible((previous) =>
        previous.y === region.y && previous.height === height ? previous : { y: region.y, height },
      );
      if (
        restored.current &&
        (position.current.column !== region.x || position.current.row !== region.y)
      ) {
        position.current = { column: region.x, row: region.y };
        persist(widths);
      }
    },
    [persist, widths],
  );

  return (
    <>
      <div className="grid-actions">
        <button type="button" disabled={!selected} onClick={() => selected && inspect(selected)}>
          Inspect cell
        </button>
        <button
          type="button"
          aria-label="Narrow selected column"
          disabled={!selected}
          onClick={() => selected && resizeColumn(selected[0], (widths[selected[0]] ?? 160) - 20)}
        >
          −
        </button>
        <button
          type="button"
          aria-label="Widen selected column"
          disabled={!selected}
          onClick={() => selected && resizeColumn(selected[0], (widths[selected[0]] ?? 160) + 20)}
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
          getCellContent={content}
          getCellsForSelection
          onCellActivated={inspect}
          gridSelection={selection}
          onGridSelectionChange={setSelection}
          onVisibleRegionChanged={onVisible}
          onColumnResize={(_, size, index) => resizeColumn(index, size)}
          theme={theme}
        />
      </div>
    </>
  );
}
