import { useEffect, useRef, useState } from "react";
import type {
  AlterTableOp,
  DdlColumnSpec,
  DdlForeignKeySpec,
  DdlIndexSpec,
  DdlOperation,
  PlanTableDdlResult,
} from "../../../src/protocol/generated";
import {
  type DesignerInitPayload,
  type DesignerWebviewToHost,
  type ObjectOpKind,
  parseDesignerHostToWebview,
} from "../../../src/shared/table-designer-messages";
import {
  Badge,
  Banner,
  Button,
  Checkbox,
  Field,
  Section,
  SqlPreviewBlock,
  type TabItem,
  Tabs,
  TextInput,
} from "../ui/primitives";
import { createWebviewBridge } from "../ui/vscode-bridge";

type DesignerTab = "columns" | "indexes" | "foreignKeys" | "preview";

interface EditableColumn extends DdlColumnSpec {
  id: number;
  originalName?: string;
}

interface EditableIndex extends DdlIndexSpec {
  id: number;
  columnsText: string;
  isExisting?: boolean;
}

interface EditableFk extends DdlForeignKeySpec {
  id: number;
  columnsText: string;
  refColumnsText: string;
  isExisting?: boolean;
}

const bridge = createWebviewBridge<Record<string, never>, DesignerWebviewToHost>();
let nextId = 1;

export function TableDesignerApp() {
  const [init, setInit] = useState<DesignerInitPayload | null>(null);
  const [activeTab, setActiveTab] = useState<DesignerTab>("columns");
  const [schemaName, setSchemaName] = useState("");
  const [tableName, setTableName] = useState("");
  const [columns, setColumns] = useState<EditableColumn[]>([]);
  const [droppedColumns, setDroppedColumns] = useState<string[]>([]);
  const [indexes, setIndexes] = useState<EditableIndex[]>([]);
  const [droppedIndexes, setDroppedIndexes] = useState<string[]>([]);
  const [foreignKeys, setForeignKeys] = useState<EditableFk[]>([]);
  const [droppedFks, setDroppedFks] = useState<string[]>([]);

  // Object Op form state
  const [objectNameInput, setObjectNameInput] = useState("");
  const [ifExists, setIfExists] = useState(true);

  // Plan & Apply state
  const [plan, setPlan] = useState<PlanTableDdlResult | null>(null);
  const [planError, setPlanError] = useState<string | null>(null);
  const [applying, setApplying] = useState(false);
  const [applyFeedback, setApplyFeedback] = useState<{
    tone: "success" | "error";
    text: string;
  } | null>(null);
  const nextReq = useRef(1);
  const latestReq = useRef(0);

  useEffect(() => {
    const onMessage = (event: MessageEvent<unknown>) => {
      const msg = parseDesignerHostToWebview(event.data);
      if (!msg) return;
      switch (msg.type) {
        case "init": {
          setInit(msg.payload);
          const mode = msg.payload.mode;
          if (mode.kind === "createTable") {
            setSchemaName(mode.schema ?? "");
            setTableName("");
            const defaultType = msg.payload.driver === "sqlite" ? "INTEGER" : "BIGINT";
            setColumns([
              {
                id: nextId++,
                name: "id",
                dataType: defaultType,
                nullable: false,
                primaryKey: true,
                autoIncrement: true,
              },
            ]);
          } else if (mode.kind === "alterTable") {
            setSchemaName(mode.existing.schema ?? "");
            setTableName(mode.existing.table);
            setColumns(
              mode.existing.columns.map((c) => ({
                id: nextId++,
                originalName: c.name,
                name: c.name,
                dataType: c.dataType,
                nullable: c.nullable,
                ...(c.defaultValue !== null ? { defaultValue: c.defaultValue } : {}),
                primaryKey: c.isPrimaryKey,
                autoIncrement: c.isAutoIncrement,
              })),
            );
            setIndexes(
              mode.existing.indexes
                .filter((i) => !i.primary)
                .map((i) => ({
                  id: nextId++,
                  name: i.name,
                  columns: i.columns,
                  columnsText: i.columns.join(", "),
                  unique: i.unique,
                  isExisting: true,
                })),
            );
            setForeignKeys(
              mode.existing.foreignKeys.map((fk) => ({
                id: nextId++,
                name: fk.name,
                columns: fk.columns,
                columnsText: fk.columns.join(", "),
                referencedTable: fk.referencedTable,
                referencedColumns: fk.referencedColumns,
                refColumnsText: fk.referencedColumns.join(", "),
                ...(fk.onUpdate ? { onUpdate: fk.onUpdate } : {}),
                ...(fk.onDelete ? { onDelete: fk.onDelete } : {}),
                isExisting: true,
              })),
            );
          } else if (mode.kind === "objectOp") {
            setObjectNameInput(
              mode.opKind === "renameTable" ? `${mode.path.at(-1) ?? ""}_new` : "",
            );
          }
          return;
        }
        case "ddlPlan":
          if (msg.requestId === latestReq.current) {
            setPlan(msg.plan);
            setPlanError(null);
          }
          return;
        case "ddlPlanError":
          if (msg.requestId === latestReq.current) {
            setPlan(null);
            setPlanError(msg.message);
          }
          return;
        case "applied":
          setApplying(false);
          setApplyFeedback({
            tone: "success",
            text: `Applied ${msg.statementsCount} DDL ${msg.statementsCount === 1 ? "statement" : "statements"}.`,
          });
          return;
        case "applyError":
          setApplying(false);
          setApplyFeedback({ tone: "error", text: `${msg.code}: ${msg.message}` });
          return;
      }
    };
    window.addEventListener("message", onMessage);
    bridge.post({ type: "ready" });
    return () => window.removeEventListener("message", onMessage);
  }, []);

  const buildOperation = (): DdlOperation | null => {
    if (!init) return null;
    const mode = init.mode;
    if (mode.kind === "createTable") {
      const splitList = (s: string) =>
        s
          .split(",")
          .map((x) => x.trim())
          .filter(Boolean);
      return {
        kind: "createTable",
        ...(schemaName.trim() ? { schema: schemaName.trim() } : {}),
        name: tableName.trim(),
        columns: columns.map(({ id: _id, originalName: _orig, ...col }) => col),
        primaryKey: columns.filter((c) => c.primaryKey).map((c) => c.name),
        indexes: indexes.map((i) => ({
          name: i.name,
          columns: splitList(i.columnsText),
          unique: i.unique,
        })),
        foreignKeys: foreignKeys.map((fk) => ({
          name: fk.name,
          columns: splitList(fk.columnsText),
          referencedTable: fk.referencedTable,
          referencedColumns: splitList(fk.refColumnsText),
          ...(fk.onUpdate ? { onUpdate: fk.onUpdate } : {}),
          ...(fk.onDelete ? { onDelete: fk.onDelete } : {}),
        })),
      };
    }
    if (mode.kind === "alterTable") {
      const splitList = (s: string) =>
        s
          .split(",")
          .map((x) => x.trim())
          .filter(Boolean);
      const changes: AlterTableOp[] = [];
      for (const dropped of droppedColumns) {
        changes.push({ kind: "dropColumn", name: dropped });
      }
      for (const col of columns) {
        if (!col.originalName) {
          const { id: _id, originalName: _orig, ...spec } = col;
          changes.push({ kind: "addColumn", column: spec });
        } else {
          const orig = mode.existing.columns.find((c) => c.name === col.originalName);
          if (col.name !== col.originalName) {
            changes.push({ kind: "renameColumn", from: col.originalName, to: col.name });
          }
          if (
            orig &&
            (orig.dataType !== col.dataType ||
              orig.nullable !== col.nullable ||
              (orig.defaultValue ?? "") !== (col.defaultValue ?? ""))
          ) {
            changes.push({
              kind: "alterColumn",
              name: col.name,
              dataType: col.dataType,
              nullable: col.nullable,
              ...(col.defaultValue ? { defaultValue: col.defaultValue } : {}),
            });
          }
        }
      }
      for (const dropped of droppedIndexes) {
        changes.push({ kind: "dropIndex", name: dropped });
      }
      for (const idx of indexes) {
        if (!idx.isExisting) {
          changes.push({
            kind: "addIndex",
            index: { name: idx.name, columns: splitList(idx.columnsText), unique: idx.unique },
          });
        }
      }
      for (const dropped of droppedFks) {
        changes.push({ kind: "dropForeignKey", name: dropped });
      }
      for (const fk of foreignKeys) {
        if (!fk.isExisting) {
          changes.push({
            kind: "addForeignKey",
            foreignKey: {
              name: fk.name,
              columns: splitList(fk.columnsText),
              referencedTable: fk.referencedTable,
              referencedColumns: splitList(fk.refColumnsText),
              ...(fk.onUpdate ? { onUpdate: fk.onUpdate } : {}),
              ...(fk.onDelete ? { onDelete: fk.onDelete } : {}),
            },
          });
        }
      }
      return { kind: "alterTable", path: mode.path, changes };
    }
    const opKind: ObjectOpKind = mode.opKind;
    switch (opKind) {
      case "createDatabase":
        return { kind: "createDatabase", name: objectNameInput.trim() };
      case "createSchema":
        return { kind: "createSchema", name: objectNameInput.trim() };
      case "renameTable":
        return { kind: "renameTable", path: mode.path, newName: objectNameInput.trim() };
      case "truncateTable":
        return { kind: "truncateTable", path: mode.path };
      case "dropTable":
        return { kind: "dropTable", path: mode.path, ifExists };
      case "dropView":
        return { kind: "dropView", path: mode.path, ifExists };
    }
  };

  const requestPreview = () => {
    const operation = buildOperation();
    if (!operation) return;
    const requestId = nextReq.current++;
    latestReq.current = requestId;
    setApplyFeedback(null);
    bridge.post({ type: "planDdl", requestId, operation });
  };

  const handleApply = () => {
    const operation = buildOperation();
    if (!operation || init?.readOnly) return;
    setApplying(true);
    setApplyFeedback(null);
    bridge.post({ type: "applyDdl", operation });
  };

  if (!init) {
    return (
      <div className="q-surface">
        <div className="q-body q-muted">Loading designer…</div>
      </div>
    );
  }

  // Lightweight Object Operation modal/form surface
  if (init.mode.kind === "objectOp") {
    const { opKind, path } = init.mode;
    const needsName =
      opKind === "createDatabase" || opKind === "createSchema" || opKind === "renameTable";
    const isDrop = opKind === "dropTable" || opKind === "dropView";
    return (
      <div className="q-surface">
        <header className="q-header">
          <div>
            <h1 className="q-header-title">{opKind}</h1>
            <p className="q-header-subtitle">
              {init.profileLabel} · {path.join(".") || init.driver}
            </p>
          </div>
          <div className="q-row">
            <Badge tone={init.environment}>{init.environment}</Badge>
            {init.readOnly ? <Badge>Read-only</Badge> : null}
          </div>
        </header>
        <main className="q-body">
          <div className="q-container">
            <Section title="Parameters">
              {needsName ? (
                <Field
                  label={
                    opKind === "createDatabase"
                      ? "Database Name"
                      : opKind === "createSchema"
                        ? "Schema Name"
                        : "New Table Name"
                  }
                  htmlFor="op-name"
                >
                  <TextInput
                    id="op-name"
                    value={objectNameInput}
                    onChange={(e) => setObjectNameInput(e.target.value)}
                  />
                </Field>
              ) : null}
              {isDrop ? (
                <Checkbox
                  id="op-if-exists"
                  checked={ifExists}
                  onChange={setIfExists}
                  label="Include IF EXISTS"
                />
              ) : null}
              <div className="q-row">
                <Button onClick={requestPreview}>Preview SQL</Button>
              </div>
            </Section>

            {planError ? <Banner tone="error">{planError}</Banner> : null}
            {plan ? (
              <Section
                title="SQL Preview (Rust)"
                actions={
                  <Button
                    size="sm"
                    onClick={() =>
                      bridge.post({ type: "openSqlInEditor", sql: plan.statements.join("\n") })
                    }
                  >
                    Open in Editor
                  </Button>
                }
              >
                {plan.warnings.map((w) => (
                  <Banner key={w} tone="warning">
                    {w}
                  </Banner>
                ))}
                <SqlPreviewBlock sql={plan.statements.join("\n")} />
              </Section>
            ) : null}
            {applyFeedback ? <Banner tone={applyFeedback.tone}>{applyFeedback.text}</Banner> : null}
          </div>
        </main>
        <footer className="q-footer">
          <Button variant="ghost" onClick={() => bridge.post({ type: "close" })}>
            Close
          </Button>
          <Button
            variant={plan?.destructive ? "danger" : "primary"}
            disabled={applying || init.readOnly || !plan}
            onClick={handleApply}
          >
            {applying ? "Applying…" : "Apply SQL"}
          </Button>
        </footer>
      </div>
    );
  }

  const isCreate = init.mode.kind === "createTable";
  const tabs: TabItem<DesignerTab>[] = [
    { id: "columns", label: "Columns", badge: columns.length },
    { id: "indexes", label: "Indexes", badge: indexes.length },
    { id: "foreignKeys", label: "Foreign Keys", badge: foreignKeys.length },
    { id: "preview", label: "SQL Preview" },
  ];

  return (
    <div className="q-surface">
      <header className="q-header">
        <div>
          <h1 className="q-header-title">
            {isCreate ? "Create Table" : `Design Table: ${tableName}`}
          </h1>
          <p className="q-header-subtitle">
            {init.profileLabel} ({init.driver})
          </p>
        </div>
        <div className="q-row">
          <Badge tone={init.environment}>{init.environment}</Badge>
          {init.readOnly ? <Badge>Read-only</Badge> : null}
        </div>
      </header>

      <main className="q-body">
        <div className="q-container">
          <Section title="Table Identity">
            <div className="q-grid-2">
              <Field label="Table Name" htmlFor="td-table-name">
                <TextInput
                  id="td-table-name"
                  value={tableName}
                  disabled={!isCreate}
                  placeholder="e.g. orders"
                  onChange={(e) => setTableName(e.target.value)}
                />
              </Field>
              <Field label="Schema / Database (optional)" htmlFor="td-schema-name">
                <TextInput
                  id="td-schema-name"
                  value={schemaName}
                  disabled={!isCreate}
                  placeholder={init.driver === "postgres" ? "public" : ""}
                  onChange={(e) => setSchemaName(e.target.value)}
                />
              </Field>
            </div>
          </Section>

          <Tabs
            items={tabs}
            active={activeTab}
            onSelect={(tab) => {
              setActiveTab(tab);
              if (tab === "preview") {
                requestPreview();
              }
            }}
            ariaLabel="Table designer sections"
          />

          {activeTab === "columns" ? (
            <Section
              title="Columns"
              actions={
                <Button
                  size="sm"
                  onClick={() =>
                    setColumns((prev) => [
                      ...prev,
                      {
                        id: nextId++,
                        name: `col_${prev.length + 1}`,
                        dataType: init.driver === "mysql" ? "VARCHAR(255)" : "TEXT",
                        nullable: true,
                        primaryKey: false,
                        autoIncrement: false,
                      },
                    ])
                  }
                >
                  + Add Column
                </Button>
              }
            >
              <table className="q-table">
                <thead>
                  <tr>
                    <th>Name</th>
                    <th>Data Type</th>
                    <th>Nullable</th>
                    <th>PK</th>
                    <th>Auto</th>
                    <th>Default</th>
                    <th />
                  </tr>
                </thead>
                <tbody>
                  {columns.map((col) => (
                    <tr key={col.id}>
                      <td>
                        <TextInput
                          aria-label={`Column name ${col.id}`}
                          value={col.name}
                          onChange={(e) =>
                            setColumns((prev) =>
                              prev.map((c) =>
                                c.id === col.id ? { ...c, name: e.target.value } : c,
                              ),
                            )
                          }
                        />
                      </td>
                      <td>
                        <TextInput
                          aria-label={`Column type ${col.id}`}
                          value={col.dataType}
                          onChange={(e) =>
                            setColumns((prev) =>
                              prev.map((c) =>
                                c.id === col.id ? { ...c, dataType: e.target.value } : c,
                              ),
                            )
                          }
                        />
                      </td>
                      <td>
                        <input
                          type="checkbox"
                          aria-label={`Nullable ${col.name}`}
                          checked={col.nullable}
                          onChange={(e) =>
                            setColumns((prev) =>
                              prev.map((c) =>
                                c.id === col.id ? { ...c, nullable: e.target.checked } : c,
                              ),
                            )
                          }
                        />
                      </td>
                      <td>
                        <input
                          type="checkbox"
                          aria-label={`Primary key ${col.name}`}
                          checked={col.primaryKey}
                          disabled={!isCreate}
                          onChange={(e) =>
                            setColumns((prev) =>
                              prev.map((c) =>
                                c.id === col.id ? { ...c, primaryKey: e.target.checked } : c,
                              ),
                            )
                          }
                        />
                      </td>
                      <td>
                        <input
                          type="checkbox"
                          aria-label={`Auto increment ${col.name}`}
                          checked={col.autoIncrement}
                          disabled={!isCreate}
                          onChange={(e) =>
                            setColumns((prev) =>
                              prev.map((c) =>
                                c.id === col.id ? { ...c, autoIncrement: e.target.checked } : c,
                              ),
                            )
                          }
                        />
                      </td>
                      <td>
                        <TextInput
                          aria-label={`Default ${col.name}`}
                          value={col.defaultValue ?? ""}
                          placeholder="None"
                          onChange={(e) =>
                            setColumns((prev) =>
                              prev.map((c) => {
                                if (c.id !== col.id) return c;
                                const next = { ...c };
                                if (e.target.value) {
                                  next.defaultValue = e.target.value;
                                } else {
                                  delete next.defaultValue;
                                }
                                return next;
                              }),
                            )
                          }
                        />
                      </td>
                      <td>
                        <Button
                          size="sm"
                          variant="danger"
                          onClick={() => {
                            if (col.originalName) {
                              setDroppedColumns((prev) => [...prev, col.originalName as string]);
                            }
                            setColumns((prev) => prev.filter((c) => c.id !== col.id));
                          }}
                        >
                          Remove
                        </Button>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </Section>
          ) : null}

          {activeTab === "indexes" ? (
            <Section
              title="Indexes"
              actions={
                <Button
                  size="sm"
                  onClick={() =>
                    setIndexes((prev) => [
                      ...prev,
                      {
                        id: nextId++,
                        name: `idx_${tableName || "table"}_${prev.length + 1}`,
                        columns: [],
                        columnsText: columns[0]?.name ?? "",
                        unique: false,
                      },
                    ])
                  }
                >
                  + Add Index
                </Button>
              }
            >
              <table className="q-table">
                <thead>
                  <tr>
                    <th>Index Name</th>
                    <th>Columns (comma-separated)</th>
                    <th>Unique</th>
                    <th />
                  </tr>
                </thead>
                <tbody>
                  {indexes.map((idx) => (
                    <tr key={idx.id}>
                      <td>
                        <TextInput
                          aria-label={`Index name ${idx.id}`}
                          value={idx.name}
                          disabled={Boolean(idx.isExisting)}
                          onChange={(e) =>
                            setIndexes((prev) =>
                              prev.map((i) =>
                                i.id === idx.id ? { ...i, name: e.target.value } : i,
                              ),
                            )
                          }
                        />
                      </td>
                      <td>
                        <TextInput
                          aria-label={`Index columns ${idx.id}`}
                          value={idx.columnsText}
                          disabled={Boolean(idx.isExisting)}
                          onChange={(e) =>
                            setIndexes((prev) =>
                              prev.map((i) =>
                                i.id === idx.id ? { ...i, columnsText: e.target.value } : i,
                              ),
                            )
                          }
                        />
                      </td>
                      <td>
                        <input
                          type="checkbox"
                          aria-label={`Unique index ${idx.name}`}
                          checked={idx.unique}
                          disabled={Boolean(idx.isExisting)}
                          onChange={(e) =>
                            setIndexes((prev) =>
                              prev.map((i) =>
                                i.id === idx.id ? { ...i, unique: e.target.checked } : i,
                              ),
                            )
                          }
                        />
                      </td>
                      <td>
                        <Button
                          size="sm"
                          variant="danger"
                          onClick={() => {
                            if (idx.isExisting) {
                              setDroppedIndexes((prev) => [...prev, idx.name]);
                            }
                            setIndexes((prev) => prev.filter((i) => i.id !== idx.id));
                          }}
                        >
                          Drop
                        </Button>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </Section>
          ) : null}

          {activeTab === "foreignKeys" ? (
            <Section
              title="Foreign Keys"
              actions={
                <Button
                  size="sm"
                  onClick={() =>
                    setForeignKeys((prev) => [
                      ...prev,
                      {
                        id: nextId++,
                        name: `fk_${tableName || "table"}_${prev.length + 1}`,
                        columns: [],
                        columnsText: "",
                        referencedTable: "",
                        referencedColumns: [],
                        refColumnsText: "id",
                      },
                    ])
                  }
                >
                  + Add Foreign Key
                </Button>
              }
            >
              <table className="q-table">
                <thead>
                  <tr>
                    <th>Name</th>
                    <th>Columns</th>
                    <th>References Table</th>
                    <th>Ref Columns</th>
                    <th>ON DELETE</th>
                    <th />
                  </tr>
                </thead>
                <tbody>
                  {foreignKeys.map((fk) => (
                    <tr key={fk.id}>
                      <td>
                        <TextInput
                          value={fk.name}
                          disabled={Boolean(fk.isExisting)}
                          onChange={(e) =>
                            setForeignKeys((prev) =>
                              prev.map((f) =>
                                f.id === fk.id ? { ...f, name: e.target.value } : f,
                              ),
                            )
                          }
                        />
                      </td>
                      <td>
                        <TextInput
                          value={fk.columnsText}
                          disabled={Boolean(fk.isExisting)}
                          placeholder="user_id"
                          onChange={(e) =>
                            setForeignKeys((prev) =>
                              prev.map((f) =>
                                f.id === fk.id ? { ...f, columnsText: e.target.value } : f,
                              ),
                            )
                          }
                        />
                      </td>
                      <td>
                        <TextInput
                          value={fk.referencedTable}
                          disabled={Boolean(fk.isExisting)}
                          placeholder="users"
                          onChange={(e) =>
                            setForeignKeys((prev) =>
                              prev.map((f) =>
                                f.id === fk.id ? { ...f, referencedTable: e.target.value } : f,
                              ),
                            )
                          }
                        />
                      </td>
                      <td>
                        <TextInput
                          value={fk.refColumnsText}
                          disabled={Boolean(fk.isExisting)}
                          placeholder="id"
                          onChange={(e) =>
                            setForeignKeys((prev) =>
                              prev.map((f) =>
                                f.id === fk.id ? { ...f, refColumnsText: e.target.value } : f,
                              ),
                            )
                          }
                        />
                      </td>
                      <td>
                        <TextInput
                          value={fk.onDelete ?? ""}
                          disabled={Boolean(fk.isExisting)}
                          placeholder="CASCADE"
                          onChange={(e) =>
                            setForeignKeys((prev) =>
                              prev.map((f) => {
                                if (f.id !== fk.id) return f;
                                const next = { ...f };
                                if (e.target.value) {
                                  next.onDelete = e.target.value;
                                } else {
                                  delete next.onDelete;
                                }
                                return next;
                              }),
                            )
                          }
                        />
                      </td>
                      <td>
                        <Button
                          size="sm"
                          variant="danger"
                          onClick={() => {
                            if (fk.isExisting) {
                              setDroppedFks((prev) => [...prev, fk.name]);
                            }
                            setForeignKeys((prev) => prev.filter((f) => f.id !== fk.id));
                          }}
                        >
                          Drop
                        </Button>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </Section>
          ) : null}

          {activeTab === "preview" ? (
            <Section
              title="SQL Preview (Rust)"
              actions={
                <div className="q-row">
                  <Button size="sm" onClick={requestPreview}>
                    Regenerate
                  </Button>
                  {plan ? (
                    <Button
                      size="sm"
                      onClick={() =>
                        bridge.post({ type: "openSqlInEditor", sql: plan.statements.join("\n") })
                      }
                    >
                      Open in Editor
                    </Button>
                  ) : null}
                </div>
              }
            >
              {planError ? <Banner tone="error">{planError}</Banner> : null}
              {plan?.warnings.map((w) => (
                <Banner key={w} tone="warning">
                  {w}
                </Banner>
              ))}
              {plan ? (
                <SqlPreviewBlock sql={plan.statements.join("\n")} />
              ) : !planError ? (
                <span className="q-muted">Click Preview SQL to generate dialect DDL.</span>
              ) : null}
            </Section>
          ) : null}

          {applyFeedback ? <Banner tone={applyFeedback.tone}>{applyFeedback.text}</Banner> : null}
        </div>
      </main>

      <footer className="q-footer">
        <Button
          onClick={() => {
            setActiveTab("preview");
            requestPreview();
          }}
        >
          Preview SQL
        </Button>
        <div className="q-row">
          <Button variant="ghost" onClick={() => bridge.post({ type: "close" })}>
            Close
          </Button>
          <Button
            variant={plan?.destructive ? "danger" : "primary"}
            disabled={applying || init.readOnly || !plan}
            onClick={handleApply}
          >
            {applying ? "Applying…" : "Apply DDL"}
          </Button>
        </div>
      </footer>
    </div>
  );
}
