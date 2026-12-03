import DataEditor, {
  CompactSelection,
  type EditableGridCell,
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
  ColumnValuePair,
  EditValue,
  FilterOperator,
  PlanTableEditsResult,
  TableEdit,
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
import {
  Badge,
  Banner,
  Button,
  Modal,
  SelectInput,
  SqlPreviewBlock,
  TextInput,
} from "../ui/primitives";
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

interface StagedInsertRow {
  id: number;
  values: Record<string, EditValue>;
}

const bridge = createWebviewBridge<PersistedTableViewState, TableViewWebviewToHost>();
let nextReqId = 1;
let nextInsertId = 1;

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

function editValueToDisplay(value: EditValue): { text: string; isNull: boolean } {
  switch (value.kind) {
    case "null":
      return { text: "NULL", isNull: true };
    case "bool":
      return { text: value.value ? "true" : "false", isNull: false };
    case "int":
    case "decimal":
    case "text":
    case "json":
      return { text: value.value, isNull: false };
    case "float":
      return { text: String(value.value), isNull: false };
    case "bytesHex":
      return { text: `0x${value.value}`, isNull: false };
  }
}

function rawCellToEditValue(cell: Cell, typeName: string | null): EditValue {
  if (cell === null) return { kind: "null" };
  if (typeof cell === "boolean") return { kind: "bool", value: cell };
  if (typeof cell === "number") {
    return Number.isInteger(cell)
      ? { kind: "int", value: String(cell) }
      : { kind: "float", value: cell };
  }
  if (typeof cell === "object") {
    if ("preview" in cell) return { kind: "text", value: cell.preview };
    return { kind: "bytesHex", value: cell.previewHex };
  }
  return typedStringToEditValue(cell, typeName);
}

function typedStringToEditValue(text: string, typeName: string | null): EditValue {
  const lower = (typeName ?? "").toLowerCase();
  if (/bool/.test(lower)) {
    const trimmed = text.trim().toLowerCase();
    if (trimmed === "true" || trimmed === "t" || trimmed === "1") {
      return { kind: "bool", value: true };
    }
    if (trimmed === "false" || trimmed === "f" || trimmed === "0") {
      return { kind: "bool", value: false };
    }
  }
  if (/(int|serial)/.test(lower) && /^-?\d+$/.test(text.trim())) {
    return { kind: "int", value: text.trim() };
  }
  if (/(dec|num|money)/.test(lower) && /^-?\d+(\.\d+)?$/.test(text.trim())) {
    return { kind: "decimal", value: text.trim() };
  }
  if (/(float|double|real)/.test(lower)) {
    const parsed = Number(text.trim());
    if (text.trim() !== "" && Number.isFinite(parsed)) {
      return { kind: "float", value: parsed };
    }
  }
  if (/json/.test(lower)) {
    return { kind: "json", value: text };
  }
  return { kind: "text", value: text };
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

  // Staged inline edits (Milestone 3.3)
  const [stagedUpdates, setStagedUpdates] = useState<Record<number, Record<string, EditValue>>>({});
  const [stagedDeletes, setStagedDeletes] = useState<Set<number>>(() => new Set());
  const [stagedInserts, setStagedInserts] = useState<StagedInsertRow[]>([]);
  const [reviewModalOpen, setReviewModalOpen] = useState(false);
  const [editPlan, setEditPlan] = useState<PlanTableEditsResult | null>(null);
  const [editError, setEditError] = useState<string | null>(null);
  const [applyingEdits, setApplyingEdits] = useState(false);
  const [editToast, setEditToast] = useState<string | null>(null);

  const pageSize = init?.pageSize ?? 200;
  const activeResultId = query?.resultId ?? null;
  const columns: Column[] = query?.columns ?? [];
  const totalServerRows = query?.rowCount ?? 0;
  const totalDisplayRows = totalServerRows + stagedInserts.length;
  const pkColumns = useMemo(() => columns.filter((c) => c.isPrimaryKey === true), [columns]);
  const canEdit = Boolean(init && !init.readOnly && !init.isView && pkColumns.length > 0);

  const stagedCount = Object.keys(stagedUpdates).length + stagedDeletes.size + stagedInserts.length;

  const clearStagedEdits = useCallback(() => {
    setStagedUpdates({});
    setStagedDeletes(new Set());
    setStagedInserts([]);
    setEditPlan(null);
    setEditError(null);
    setReviewModalOpen(false);
  }, []);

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
      clearStagedEdits();
      bumpPageVersion((v) => v + 1);
      bridge.post({ type: "browse", filters: f, rawWhere: w, sort: s, limit: l, offset: o });
    },
    [filters, rawWhere, sort, limit, offset, clearStagedEdits],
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
        case "editPlan":
          setEditPlan(msg.plan);
          setEditError(null);
          setReviewModalOpen(true);
          return;
        case "editApplied":
          setApplyingEdits(false);
          clearStagedEdits();
          setEditToast(
            `Applied ${msg.result.inserted} inserts, ${msg.result.updated} updates, ${msg.result.deleted} deletes in ${formatDuration(msg.result.elapsedMs)}.`,
          );
          triggerBrowse({});
          return;
        case "editError":
          setApplyingEdits(false);
          setEditError(`${msg.code}: ${msg.message}`);
          setReviewModalOpen(true);
          return;
      }
    };
    window.addEventListener("message", onMessage);
    bridge.post({ type: "ready" });
    return () => window.removeEventListener("message", onMessage);
  }, [
    activeResultId,
    clearStagedEdits,
    filters,
    offset,
    pageSize,
    rawWhere,
    restored?.limit,
    sort,
    triggerBrowse,
  ]);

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

  useEffect(() => {
    if (activeResultId && totalServerRows > 0 && !pagesRef.current.has(0)) {
      requestPage(0);
    }
  }, [activeResultId, totalServerRows, requestPage]);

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

  const dirtyTheme = useMemo<Partial<Theme>>(() => ({ bgCell: "rgba(210, 153, 34, 0.22)" }), []);
  const insertTheme = useMemo<Partial<Theme>>(() => ({ bgCell: "rgba(56, 138, 52, 0.22)" }), []);
  const deleteTheme = useMemo<Partial<Theme>>(() => ({ bgCell: "rgba(241, 76, 76, 0.22)" }), []);

  const gridColumns = useMemo<GridColumn[]>(
    () =>
      columns.map((col, idx) => {
        const sortEntry = sort.find((s) => s.column === col.name);
        const arrow = sortEntry ? (sortEntry.descending ? " ↓" : " ↑") : "";
        const pk = col.isPrimaryKey ? " [PK]" : "";
        return {
          id: String(idx),
          title: `${col.name}${pk}${arrow}`,
          width: widths[idx] ?? 150,
        };
      }),
    [columns, sort, widths],
  );

  const getServerRow = useCallback(
    (row: number): Cell[] | undefined => {
      const pageIndex = Math.floor(row / pageSize);
      return pagesRef.current.get(pageIndex)?.rows[row - pageIndex * pageSize];
    },
    [pageSize],
  );

  const getCellContent = useCallback(
    ([col, row]: Item): GridCell => {
      void pageVersion;
      const column = columns[col];
      if (!column) return LOADING_CELL;

      // Staged newly inserted row
      if (row >= totalServerRows) {
        const insertRow = stagedInserts[row - totalServerRows];
        const stagedVal = insertRow?.values[column.name] ?? { kind: "null" };
        const rendered = editValueToDisplay(stagedVal);
        return {
          kind: GridCellKind.Text,
          data: rendered.isNull ? "" : rendered.text,
          displayData: rendered.text,
          copyData: rendered.text,
          allowOverlay: canEdit,
          readonly: !canEdit,
          themeOverride: rendered.isNull
            ? { ...insertTheme, ...(nullOverride ?? {}) }
            : insertTheme,
        };
      }

      const serverRow = getServerRow(row);
      if (!serverRow) {
        return LOADING_CELL;
      }
      const isDeleted = stagedDeletes.has(row);
      const stagedVal = stagedUpdates[row]?.[column.name];
      if (stagedVal !== undefined) {
        const rendered = editValueToDisplay(stagedVal);
        return {
          kind: GridCellKind.Text,
          data: rendered.isNull ? "" : rendered.text,
          displayData: rendered.text,
          copyData: rendered.text,
          allowOverlay: canEdit && !isDeleted,
          readonly: !canEdit || isDeleted,
          contentAlign: numericCols[col] ? "right" : "left",
          themeOverride: isDeleted
            ? deleteTheme
            : rendered.isNull
              ? { ...dirtyTheme, ...(nullOverride ?? {}) }
              : dirtyTheme,
        };
      }

      const value = serverRow[col];
      if (value === undefined) return LOADING_CELL;
      const display = formatCell(value, numericCols[col]);
      const data = cellToPlainText(value);
      return {
        kind: GridCellKind.Text,
        data: value === null ? "" : data,
        displayData: display.text,
        copyData: data,
        allowOverlay: canEdit && !isDeleted,
        readonly: !canEdit || isDeleted,
        contentAlign: display.kind === "number" ? "right" : "left",
        ...(isDeleted
          ? { themeOverride: deleteTheme }
          : display.kind === "null" && nullOverride
            ? { themeOverride: nullOverride }
            : {}),
      };
    },
    [
      canEdit,
      columns,
      deleteTheme,
      dirtyTheme,
      getServerRow,
      insertTheme,
      nullOverride,
      numericCols,
      pageVersion,
      stagedDeletes,
      stagedInserts,
      stagedUpdates,
      totalServerRows,
    ],
  );

  const stageCellEdit = useCallback(
    (colIndex: number, rowIndex: number, nextValue: EditValue) => {
      const column = columns[colIndex];
      if (!column || !canEdit) return;
      setEditToast(null);
      if (rowIndex >= totalServerRows) {
        const insertIdx = rowIndex - totalServerRows;
        setStagedInserts((prev) =>
          prev.map((row, idx) =>
            idx === insertIdx
              ? { ...row, values: { ...row.values, [column.name]: nextValue } }
              : row,
          ),
        );
        return;
      }
      setStagedUpdates((prev) => ({
        ...prev,
        [rowIndex]: { ...(prev[rowIndex] ?? {}), [column.name]: nextValue },
      }));
    },
    [canEdit, columns, totalServerRows],
  );

  const onCellEdited = useCallback(
    ([col, row]: Item, newValue: EditableGridCell) => {
      if (newValue.kind !== GridCellKind.Text) return;
      const column = columns[col];
      if (!column) return;
      stageCellEdit(col, row, typedStringToEditValue(newValue.data, column.typeName));
    },
    [columns, stageCellEdit],
  );

  const onVisibleRegionChanged = useCallback(
    (range: Rectangle) => {
      if (!activeResultId) return;
      const cappedEnd = Math.min(range.y + range.height, Math.max(0, totalServerRows - 1));
      const firstPage = Math.floor(range.y / pageSize);
      const lastPage = Math.floor(cappedEnd / pageSize);
      for (let p = firstPage; p <= lastPage; p += 1) {
        requestPage(p);
      }
    },
    [activeResultId, pageSize, requestPage, totalServerRows],
  );

  const onHeaderClicked = useCallback(
    (colIndex: number) => {
      const col = columns[colIndex];
      if (!col) return;
      const existing = sort.find((s) => s.column === col.name);
      const nextSort: TableSort[] = !existing
        ? [{ column: col.name, descending: false }]
        : !existing.descending
          ? [{ column: col.name, descending: true }]
          : [];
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
    if (row >= totalServerRows) {
      setCellDetail(null);
      return;
    }
    bridge.post({ type: "fetchCell", resultId: activeResultId, row, column: col });
  }, [inspectorOpen, selectedCell, activeResultId, totalServerRows]);

  const buildTableEdits = useCallback((): TableEdit[] => {
    const edits: TableEdit[] = [];
    const pkIndices = pkColumns
      .map((pk) => ({ pk, index: columns.findIndex((c) => c.name === pk.name) }))
      .filter((entry) => entry.index >= 0);

    const pkForRow = (rowIndex: number): ColumnValuePair[] => {
      const row = getServerRow(rowIndex);
      if (!row) return [];
      return pkIndices.map(({ pk, index }) => ({
        column: pk.name,
        value: rawCellToEditValue(row[index] ?? null, pk.typeName),
      }));
    };

    for (const [rowStr, changesMap] of Object.entries(stagedUpdates)) {
      const rowIndex = Number(rowStr);
      if (stagedDeletes.has(rowIndex)) continue;
      const changes: ColumnValuePair[] = Object.entries(changesMap).map(([column, value]) => ({
        column,
        value,
      }));
      if (changes.length === 0) continue;
      edits.push({ kind: "update", primaryKey: pkForRow(rowIndex), changes });
    }
    for (const insertRow of stagedInserts) {
      const values: ColumnValuePair[] = Object.entries(insertRow.values).map(([column, value]) => ({
        column,
        value,
      }));
      if (values.length > 0) {
        edits.push({ kind: "insert", values });
      }
    }
    for (const rowIndex of stagedDeletes) {
      edits.push({ kind: "delete", primaryKey: pkForRow(rowIndex) });
    }
    return edits;
  }, [columns, getServerRow, pkColumns, stagedDeletes, stagedInserts, stagedUpdates]);

  const handleAddRow = () => {
    if (!canEdit) return;
    const values: Record<string, EditValue> = {};
    for (const col of columns) {
      values[col.name] = { kind: "null" };
    }
    setStagedInserts((prev) => [...prev, { id: nextInsertId++, values }]);
  };

  const handleDuplicateRow = () => {
    if (!canEdit || !selectedCell) return;
    const [, rowIndex] = selectedCell;
    const values: Record<string, EditValue> = {};
    if (rowIndex >= totalServerRows) {
      const source = stagedInserts[rowIndex - totalServerRows];
      if (!source) return;
      Object.assign(values, source.values);
    } else {
      const serverRow = getServerRow(rowIndex);
      if (!serverRow) return;
      columns.forEach((col, i) => {
        const override = stagedUpdates[rowIndex]?.[col.name];
        values[col.name] = override ?? rawCellToEditValue(serverRow[i] ?? null, col.typeName);
      });
    }
    setStagedInserts((prev) => [...prev, { id: nextInsertId++, values }]);
  };

  const handleDeleteRow = () => {
    if (!canEdit || !selectedCell) return;
    const [, rowIndex] = selectedCell;
    if (rowIndex >= totalServerRows) {
      const idx = rowIndex - totalServerRows;
      setStagedInserts((prev) => prev.filter((_, i) => i !== idx));
      return;
    }
    setStagedDeletes((prev) => {
      const next = new Set(prev);
      if (next.has(rowIndex)) {
        next.delete(rowIndex);
      } else {
        next.add(rowIndex);
      }
      return next;
    });
  };

  const handleSetNull = () => {
    if (!canEdit || !selectedCell) return;
    const [col, row] = selectedCell;
    stageCellEdit(col, row, { kind: "null" });
  };

  const handleReviewEdits = () => {
    const edits = buildTableEdits();
    if (edits.length === 0) return;
    setEditError(null);
    bridge.post({ type: "planEdits", edits });
  };

  const handleApplyEdits = () => {
    const edits = buildTableEdits();
    if (edits.length === 0) return;
    setApplyingEdits(true);
    setEditError(null);
    bridge.post({ type: "applyEdits", edits });
  };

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

  const copyRowAsJson = () => {
    if (!selectedCell) return;
    const row = getServerRow(selectedCell[1]);
    if (!row) return;
    const obj: Record<string, unknown> = {};
    columns.forEach((col, i) => {
      const val = row[i];
      obj[col.name] = val === undefined ? null : val;
    });
    void copyText("row as JSON", JSON.stringify(obj, null, 2));
  };

  const copyRowAsCsv = () => {
    if (!selectedCell) return;
    const row = getServerRow(selectedCell[1]);
    if (!row) return;
    const line = row.map((cell) => csvEscape(cell === null ? "" : cellToPlainText(cell))).join(",");
    void copyText("row as CSV", line);
  };

  const activeOpNeedsValue = OPERATORS.find((o) => o.value === draftOp)?.needsValue ?? true;
  const noPkBanner = Boolean(
    init &&
      !init.isView &&
      !init.readOnly &&
      query?.status === "finished" &&
      columns.length > 0 &&
      pkColumns.length === 0,
  );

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
          {canEdit ? (
            <>
              <Button size="sm" onClick={handleAddRow}>
                + Add Row
              </Button>
              <Button size="sm" disabled={!selectedCell} onClick={handleDuplicateRow}>
                Duplicate Row
              </Button>
              <Button size="sm" disabled={!selectedCell} onClick={handleSetNull}>
                Set NULL
              </Button>
              <Button size="sm" variant="danger" disabled={!selectedCell} onClick={handleDeleteRow}>
                Delete Row
              </Button>
              {stagedCount > 0 ? (
                <>
                  <Button size="sm" variant="ghost" onClick={clearStagedEdits}>
                    Discard ({stagedCount})
                  </Button>
                  <Button size="sm" variant="primary" onClick={handleReviewEdits}>
                    Review SQL &amp; Apply ({stagedCount})
                  </Button>
                </>
              ) : null}
            </>
          ) : null}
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

      {noPkBanner ? (
        <div style={{ padding: "6px 10px" }}>
          <Banner tone="info">
            Read-only: this table has no explicit primary key, so inline editing is disabled.
          </Banner>
        </div>
      ) : null}
      {editToast ? (
        <div style={{ padding: "6px 10px" }}>
          <Banner tone="success">{editToast}</Banner>
        </div>
      ) : null}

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
              rows={totalDisplayRows}
              getCellContent={getCellContent}
              onCellEdited={onCellEdited}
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

      {reviewModalOpen ? (
        <Modal
          title="Review SQL & Apply Changes"
          onClose={() => {
            if (!applyingEdits) setReviewModalOpen(false);
          }}
          footer={
            <>
              <Button
                variant="ghost"
                disabled={applyingEdits}
                onClick={() => setReviewModalOpen(false)}
              >
                Cancel
              </Button>
              <Button
                variant="primary"
                disabled={applyingEdits || !editPlan}
                onClick={handleApplyEdits}
              >
                {applyingEdits ? "Applying…" : "Apply Changes"}
              </Button>
            </>
          }
        >
          {editPlan ? (
            <>
              <div className="q-row">
                <Badge>{editPlan.summary.inserts} inserts</Badge>
                <Badge>{editPlan.summary.updates} updates</Badge>
                <Badge>{editPlan.summary.deletes} deletes</Badge>
              </div>
              {editPlan.destructive || init?.environment === "production" ? (
                <Banner tone="warning">
                  {editPlan.destructive
                    ? "This batch deletes rows. All statements run inside a single transaction and roll back completely if any statement fails."
                    : "You are modifying a production profile. Review the generated SQL carefully before applying."}
                </Banner>
              ) : null}
              <SqlPreviewBlock sql={editPlan.statements.join("\n")} />
            </>
          ) : null}
          {editError ? <Banner tone="error">{editError}</Banner> : null}
        </Modal>
      ) : null}

      <footer className="tv-status-bar">
        <div className="q-row">
          <span>{init?.profileLabel}</span>
          {canEdit ? <span className="q-muted">Double-click a cell to edit</span> : null}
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
            disabled={totalServerRows < limit}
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

export type _TableViewGridColumn = SizedGridColumn;
