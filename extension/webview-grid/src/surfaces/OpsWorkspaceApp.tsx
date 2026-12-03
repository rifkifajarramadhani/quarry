import { useEffect, useMemo, useState } from "react";
import type {
  ExportFormat,
  ExportOptions,
  ImportColumnMapping,
  ImportFormat,
} from "../../../src/protocol/generated";
import type { HistoryEntry, SavedQuery } from "../../../src/query/history-store";
import type {
  OpsBackupContext,
  OpsExportContext,
  OpsHistoryContext,
  OpsHostToWebview,
  OpsImportContext,
  OpsInitContext,
  OpsJobState,
  OpsProfileRef,
  OpsWebviewToHost,
} from "../../../src/shared/ops-messages";
import {
  Badge,
  Banner,
  Button,
  Checkbox,
  Field,
  Section,
  SelectInput,
  SqlPreviewBlock,
  Tabs,
  TextInput,
} from "../ui/primitives";
import { createWebviewBridge } from "../ui/vscode-bridge";
import "./ops.css";

interface NoticeState {
  tone: "info" | "success" | "warning" | "error";
  message: string;
}

export function OpsWorkspaceApp() {
  const bridge = useMemo(() => createWebviewBridge<unknown, OpsWebviewToHost>(), []);
  const [context, setContext] = useState<OpsInitContext | null>(null);
  const [notice, setNotice] = useState<NoticeState | null>(null);
  const [job, setJob] = useState<OpsJobState | null>(null);

  // Import preview state
  const [importPreview, setImportPreview] = useState<{
    sourcePath: string;
    headers: string[];
    rows: Array<Array<string | null>>;
  } | null>(null);

  // Backup / Restore picked paths
  const [backupTargetPath, setBackupTargetPath] = useState("");
  const [restoreSourcePath, setRestoreSourcePath] = useState("");

  // History / Saved Queries live data
  const [historyData, setHistoryData] = useState<{
    profiles: OpsProfileRef[];
    history: HistoryEntry[];
    savedQueries: SavedQuery[];
  } | null>(null);

  useEffect(() => {
    const onMessage = (event: MessageEvent<OpsHostToWebview>) => {
      const msg = event.data;
      if (!msg || typeof msg !== "object" || typeof msg.type !== "string") {
        return;
      }
      switch (msg.type) {
        case "init":
          setContext(msg.context);
          setNotice(null);
          if (msg.context.mode === "history") {
            setHistoryData({
              profiles: msg.context.profiles,
              history: msg.context.history,
              savedQueries: msg.context.savedQueries,
            });
          }
          break;
        case "notice":
          setNotice({ tone: msg.tone, message: msg.message });
          break;
        case "exportDone":
          setNotice({
            tone: "success",
            message: `Exported ${msg.rowsWritten.toLocaleString()} rows to ${msg.targetPath}.`,
          });
          break;
        case "importPreview":
          setNotice(null);
          setImportPreview({
            sourcePath: msg.sourcePath,
            headers: msg.headers,
            rows: msg.rows,
          });
          break;
        case "backupTargetPicked":
          setBackupTargetPath(msg.path);
          break;
        case "restoreSourcePicked":
          setRestoreSourcePath(msg.path);
          break;
        case "jobUpdate":
          setJob(msg.job);
          break;
        case "historyData":
          setHistoryData({
            profiles: msg.profiles,
            history: msg.history,
            savedQueries: msg.savedQueries,
          });
          break;
      }
    };
    window.addEventListener("message", onMessage);
    bridge.post({ type: "ready" });
    return () => window.removeEventListener("message", onMessage);
  }, [bridge]);

  if (!context) {
    return (
      <div className="q-surface">
        <div className="ops-empty">Loading workspace…</div>
      </div>
    );
  }

  return (
    <div className="q-surface">
      {context.mode === "export" ? (
        <ExportView context={context} notice={notice} send={(m) => bridge.post(m)} />
      ) : null}
      {context.mode === "import" ? (
        <ImportView
          context={context}
          notice={notice}
          preview={importPreview}
          job={job}
          send={(m) => bridge.post(m)}
        />
      ) : null}
      {context.mode === "backup" ? (
        <BackupView
          context={context}
          notice={notice}
          targetPath={backupTargetPath}
          setTargetPath={setBackupTargetPath}
          sourcePath={restoreSourcePath}
          setSourcePath={setRestoreSourcePath}
          job={job}
          send={(m) => bridge.post(m)}
        />
      ) : null}
      {context.mode === "history" && historyData ? (
        <HistoryView
          initialTab={context.initialTab}
          profiles={historyData.profiles}
          history={historyData.history}
          savedQueries={historyData.savedQueries}
          notice={notice}
          send={(m) => bridge.post(m)}
        />
      ) : null}
    </div>
  );
}

function JobProgressCard({
  job,
  onCancel,
}: {
  job: OpsJobState;
  onCancel: (jobId: string) => void;
}) {
  const pct =
    job.total && job.total > 0
      ? Math.min(100, Math.round((job.completed / job.total) * 100))
      : null;
  return (
    <div className="ops-progress-card" role="status" aria-live="polite">
      <div className="q-row" style={{ justifyContent: "space-between" }}>
        <strong>
          {job.status === "running"
            ? "Job in progress"
            : job.status === "finished"
              ? "Job completed"
              : job.status === "cancelled"
                ? "Job cancelled"
                : "Job failed"}
        </strong>
        {job.status === "running" ? (
          <Button variant="danger" size="sm" onClick={() => onCancel(job.jobId)}>
            Cancel Job
          </Button>
        ) : null}
      </div>
      {job.status === "running" ? (
        <div className="ops-progress-track">
          <div
            className={`ops-progress-fill${pct === null ? " indeterminate" : ""}`}
            style={pct !== null ? { width: `${pct}%` } : undefined}
          />
        </div>
      ) : null}
      <div className="ops-subtitle">
        {job.message ??
          (job.total
            ? `${job.completed.toLocaleString()} / ${job.total.toLocaleString()} ${job.unit}`
            : `${job.completed.toLocaleString()} ${job.unit}`)}
      </div>
      {job.status === "failed" && job.errorMessage ? (
        <Banner tone="error">{job.errorMessage}</Banner>
      ) : null}
      {job.status === "finished" && job.targetPath ? (
        <div className="ops-subtitle">Saved to: {job.targetPath}</div>
      ) : null}
    </div>
  );
}

function ExportView({
  context,
  notice,
  send,
}: {
  context: OpsExportContext;
  notice: NoticeState | null;
  send: (msg: OpsWebviewToHost) => void;
}) {
  const [format, setFormat] = useState<ExportFormat>("csv");
  const [csvDelimiter, setCsvDelimiter] = useState(",");
  const [csvIncludeHeader, setCsvIncludeHeader] = useState(true);
  const [csvQuoteAll, setCsvQuoteAll] = useState(false);
  const [jsonNdjson, setJsonNdjson] = useState(false);
  const [sqlTableName, setSqlTableName] = useState(context.defaultTableName || "result");
  const [sqlBatchSize, setSqlBatchSize] = useState("1");

  const handleExport = () => {
    const batchNum = Math.max(1, Math.min(2000, Number.parseInt(sqlBatchSize, 10) || 1));
    const options: ExportOptions =
      format === "csv"
        ? {
            csvDelimiter: csvDelimiter || ",",
            csvIncludeHeader,
            csvQuoteAll,
          }
        : format === "json"
          ? { jsonNdjson }
          : {
              sqlTableName: sqlTableName.trim() || "result",
              sqlBatchSize: batchNum,
            };
    send({ type: "runExport", format, options });
  };

  return (
    <>
      <header className="ops-header">
        <div className="ops-title-group">
          <h1 className="ops-title">Export Result</h1>
          <Badge>{context.rowCount.toLocaleString()} rows</Badge>
          <Badge>{context.columns.length} cols</Badge>
        </div>
        <Button variant="primary" onClick={handleExport}>
          Choose File &amp; Export…
        </Button>
      </header>
      <main className="ops-main">
        {notice ? <Banner tone={notice.tone}>{notice.message}</Banner> : null}

        <Tabs<ExportFormat>
          ariaLabel="Export format"
          active={format}
          onSelect={setFormat}
          items={[
            { id: "csv", label: "CSV" },
            { id: "json", label: "JSON / NDJSON" },
            { id: "sql", label: "SQL INSERT" },
          ]}
        />

        {format === "csv" ? (
          <Section title="CSV Options">
            <div className="q-grid-2">
              <Field
                label="Delimiter"
                htmlFor="export-csv-delimiter"
                hint="Comma, semicolon, pipe, or \\t"
              >
                <SelectInput
                  id="export-csv-delimiter"
                  value={csvDelimiter}
                  onChange={(e) => setCsvDelimiter(e.target.value)}
                >
                  <option value=",">Comma (,)</option>
                  <option value=";">Semicolon (;)</option>
                  <option value="\t">Tab (TSV)</option>
                  <option value="|">Pipe (|)</option>
                </SelectInput>
              </Field>
              <div className="q-stack" style={{ justifyContent: "center" }}>
                <Checkbox
                  id="export-csv-header"
                  checked={csvIncludeHeader}
                  onChange={setCsvIncludeHeader}
                  label="Include column header row"
                />
                <Checkbox
                  id="export-csv-quote"
                  checked={csvQuoteAll}
                  onChange={setCsvQuoteAll}
                  label="Quote all fields"
                />
              </div>
            </div>
          </Section>
        ) : null}

        {format === "json" ? (
          <Section title="JSON Options">
            <Checkbox
              id="export-json-ndjson"
              checked={jsonNdjson}
              onChange={setJsonNdjson}
              label="Newline-delimited JSON objects (NDJSON — one JSON object per line)"
            />
            <span className="ops-subtitle">
              Integers outside JavaScript&apos;s safe range and exact decimals are preserved as
              strings.
            </span>
          </Section>
        ) : null}

        {format === "sql" ? (
          <Section title="SQL INSERT Options">
            <div className="q-grid-2">
              <Field label="Target Table Name" htmlFor="export-sql-table">
                <TextInput
                  id="export-sql-table"
                  value={sqlTableName}
                  onChange={(e) => setSqlTableName(e.target.value)}
                  placeholder="public.orders"
                />
              </Field>
              <Field label="Rows per INSERT Statement" htmlFor="export-sql-batch" hint="1 to 2000">
                <TextInput
                  id="export-sql-batch"
                  type="number"
                  min={1}
                  max={2000}
                  value={sqlBatchSize}
                  onChange={(e) => setSqlBatchSize(e.target.value)}
                />
              </Field>
            </div>
          </Section>
        ) : null}

        <Section title="Export Streaming">
          <span className="ops-subtitle">
            Rows stream directly from Quarry&apos;s Rust core to disk without passing result
            payloads through the webview.
          </span>
        </Section>
      </main>
    </>
  );
}

function ImportView({
  context,
  notice,
  preview,
  job,
  send,
}: {
  context: OpsImportContext;
  notice: NoticeState | null;
  preview: {
    sourcePath: string;
    headers: string[];
    rows: Array<Array<string | null>>;
  } | null;
  job: OpsJobState | null;
  send: (msg: OpsWebviewToHost) => void;
}) {
  const [format, setFormat] = useState<ImportFormat>("csv");
  const [delimiter, setDelimiter] = useState(",");
  const [hasHeader, setHasHeader] = useState(true);
  const [batchSize, setBatchSize] = useState("500");
  const [mapping, setMapping] = useState<Record<string, string>>({});

  // Auto-match source headers to target columns case-insensitively whenever a new preview arrives.
  useEffect(() => {
    if (!preview) {
      return;
    }
    const targetByLower = new Map(context.columns.map((c) => [c.name.toLowerCase(), c.name]));
    const next: Record<string, string> = {};
    for (const header of preview.headers) {
      const exact = targetByLower.get(header.trim().toLowerCase());
      if (exact) {
        next[header] = exact;
      }
    }
    setMapping(next);
  }, [preview, context.columns]);

  const mappedPairs: ImportColumnMapping[] = useMemo(() => {
    if (!preview) {
      return [];
    }
    const pairs: ImportColumnMapping[] = [];
    for (const header of preview.headers) {
      const target = mapping[header];
      if (target) {
        pairs.push({ sourceColumn: header, targetColumn: target });
      }
    }
    return pairs;
  }, [preview, mapping]);

  const running = job?.status === "running";

  const handleStart = () => {
    if (!preview || mappedPairs.length === 0) {
      return;
    }
    const parsedBatch = Math.max(1, Math.min(2000, Number.parseInt(batchSize, 10) || 500));
    send({
      type: "startImport",
      sourcePath: preview.sourcePath,
      format,
      mapping: mappedPairs,
      options: {
        ...(format === "csv" ? { delimiter: delimiter || ",", hasHeader } : {}),
        batchSize: parsedBatch,
      },
    });
  };

  return (
    <>
      <header className="ops-header">
        <div className="ops-title-group">
          <h1 className="ops-title">Import Data into {context.tableName}</h1>
          <Badge>{context.driver.toUpperCase()}</Badge>
          <span className="ops-subtitle">{context.profileLabel}</span>
        </div>
        <Button
          variant="primary"
          disabled={running || context.readOnly || !preview || mappedPairs.length === 0}
          onClick={handleStart}
        >
          Start Import ({mappedPairs.length} {mappedPairs.length === 1 ? "column" : "columns"})
        </Button>
      </header>
      <main className="ops-main">
        {context.readOnly ? (
          <Banner tone="warning">
            This connection is marked read-only. Disable read-only mode to import rows.
          </Banner>
        ) : null}
        {notice ? <Banner tone={notice.tone}>{notice.message}</Banner> : null}
        {job ? (
          <JobProgressCard job={job} onCancel={(jobId) => send({ type: "cancelJob", jobId })} />
        ) : null}

        <Section title="1. Source File">
          <div className="q-grid-3">
            <Field label="Format" htmlFor="import-format">
              <SelectInput
                id="import-format"
                value={format}
                disabled={running}
                onChange={(e) => setFormat(e.target.value as ImportFormat)}
              >
                <option value="csv">CSV</option>
                <option value="json">JSON / NDJSON</option>
              </SelectInput>
            </Field>
            {format === "csv" ? (
              <Field label="CSV Delimiter" htmlFor="import-delimiter">
                <SelectInput
                  id="import-delimiter"
                  value={delimiter}
                  disabled={running}
                  onChange={(e) => {
                    const nextDelim = e.target.value;
                    setDelimiter(nextDelim);
                    if (preview) {
                      send({
                        type: "previewImport",
                        sourcePath: preview.sourcePath,
                        format,
                        delimiter: nextDelim,
                        hasHeader,
                      });
                    }
                  }}
                >
                  <option value=",">Comma (,)</option>
                  <option value=";">Semicolon (;)</option>
                  <option value="\t">Tab</option>
                  <option value="|">Pipe (|)</option>
                </SelectInput>
              </Field>
            ) : (
              <div />
            )}
            <Field label="Batch Size" htmlFor="import-batch" hint="Transactional batch (1–2000)">
              <TextInput
                id="import-batch"
                type="number"
                min={1}
                max={2000}
                disabled={running}
                value={batchSize}
                onChange={(e) => setBatchSize(e.target.value)}
              />
            </Field>
          </div>

          <div className="ops-path-row">
            <TextInput
              aria-label="Import source file"
              readOnly
              value={preview?.sourcePath ?? ""}
              placeholder="Choose a CSV or JSON file to preview and map columns…"
            />
            <Button
              disabled={running}
              onClick={() =>
                send({
                  type: "pickImportFile",
                  format,
                  ...(format === "csv" ? { delimiter, hasHeader } : {}),
                })
              }
            >
              Browse File…
            </Button>
          </div>
          {format === "csv" ? (
            <Checkbox
              id="import-has-header"
              checked={hasHeader}
              disabled={running}
              onChange={(checked) => {
                setHasHeader(checked);
                if (preview) {
                  send({
                    type: "previewImport",
                    sourcePath: preview.sourcePath,
                    format,
                    delimiter,
                    hasHeader: checked,
                  });
                }
              }}
              label="First row contains column headers"
            />
          ) : null}
        </Section>

        {preview ? (
          <>
            <Section title="2. Column Mapping">
              <div className="ops-table-wrap">
                <table className="ops-table">
                  <thead>
                    <tr>
                      <th>Source Column</th>
                      <th>Sample Value</th>
                      <th>Target Table Column</th>
                    </tr>
                  </thead>
                  <tbody>
                    {preview.headers.map((header, colIdx) => {
                      const sample = preview.rows[0]?.[colIdx];
                      return (
                        <tr key={header}>
                          <td>
                            <strong>{header}</strong>
                          </td>
                          <td className={sample === null || sample === undefined ? "ops-null" : ""}>
                            {sample === null || sample === undefined ? "NULL" : sample}
                          </td>
                          <td>
                            <SelectInput
                              aria-label={`Target column for ${header}`}
                              value={mapping[header] ?? ""}
                              disabled={running}
                              onChange={(e) =>
                                setMapping((prev) => ({ ...prev, [header]: e.target.value }))
                              }
                            >
                              <option value="">— Skip column —</option>
                              {context.columns.map((col) => (
                                <option key={col.name} value={col.name}>
                                  {col.name} ({col.dataType}
                                  {col.nullable ? "" : ", NOT NULL"})
                                </option>
                              ))}
                            </SelectInput>
                          </td>
                        </tr>
                      );
                    })}
                  </tbody>
                </table>
              </div>
            </Section>

            <Section title={`3. Data Preview (first ${preview.rows.length} rows)`}>
              <div className="ops-table-wrap">
                <table className="ops-table">
                  <thead>
                    <tr>
                      {preview.headers.map((header) => (
                        <th key={header}>{header}</th>
                      ))}
                    </tr>
                  </thead>
                  <tbody>
                    {preview.rows.map((row, rowNum) => {
                      const rowKey = `${rowNum}-${row.slice(0, 3).join("|")}`;
                      return (
                        <tr key={rowKey}>
                          {preview.headers.map((header, colIdx) => {
                            const val = row[colIdx];
                            return (
                              <td
                                key={`${rowKey}:${header}`}
                                className={val === null || val === undefined ? "ops-null" : ""}
                              >
                                {val === null || val === undefined ? "NULL" : val}
                              </td>
                            );
                          })}
                        </tr>
                      );
                    })}
                  </tbody>
                </table>
              </div>
            </Section>
          </>
        ) : null}
      </main>
    </>
  );
}

function BackupView({
  context,
  notice,
  targetPath,
  setTargetPath,
  sourcePath,
  setSourcePath,
  job,
  send,
}: {
  context: OpsBackupContext;
  notice: NoticeState | null;
  targetPath: string;
  setTargetPath: (v: string) => void;
  sourcePath: string;
  setSourcePath: (v: string) => void;
  job: OpsJobState | null;
  send: (msg: OpsWebviewToHost) => void;
}) {
  const running = job?.status === "running";
  const engineMethodLabel =
    context.driver === "sqlite"
      ? "SQLite Online Backup API (WAL-safe)"
      : context.driver === "postgres"
        ? "PostgreSQL Logical Archive (pg_dump / pg_restore)"
        : "Not supported for this engine";

  return (
    <>
      <header className="ops-header">
        <div className="ops-title-group">
          <h1 className="ops-title">Backup &amp; Restore: {context.profileLabel}</h1>
          <Badge>{context.driver.toUpperCase()}</Badge>
          {context.readOnly ? <Badge tone="production">Read-Only</Badge> : null}
        </div>
        <span className="ops-subtitle">{engineMethodLabel}</span>
      </header>
      <main className="ops-main">
        {notice ? <Banner tone={notice.tone}>{notice.message}</Banner> : null}
        {context.largeDbWarning ? <Banner tone="warning">{context.largeDbWarning}</Banner> : null}
        {job ? (
          <JobProgressCard job={job} onCancel={(jobId) => send({ type: "cancelJob", jobId })} />
        ) : null}

        <Section title="Source Connection">
          <div className="ops-subtitle">
            {context.sourceSummary}
            {context.sourceSizeBytes !== undefined
              ? ` (${(context.sourceSizeBytes / (1024 * 1024)).toFixed(2)} MiB)`
              : ""}
          </div>
        </Section>

        {context.supportsBackup ? (
          <Section title="Create Backup">
            <span className="ops-subtitle">
              {context.driver === "sqlite"
                ? "Copies pages on a dedicated thread using a separate read-only connection and publishes atomically without overwriting existing files."
                : "Runs pg_dump -Fc using an ephemeral 0600 PGPASSFILE and atomic publish (requires pg_dump on PATH)."}
            </span>
            <Field label="Destination File" htmlFor="backup-target-path">
              <div className="ops-path-row">
                <TextInput
                  id="backup-target-path"
                  value={targetPath}
                  disabled={running}
                  onChange={(e) => setTargetPath(e.target.value)}
                  placeholder="Choose a new file path for the backup…"
                />
                <Button disabled={running} onClick={() => send({ type: "pickBackupTarget" })}>
                  Choose Destination…
                </Button>
              </div>
            </Field>
            <div className="q-row">
              <Button
                variant="primary"
                disabled={running || targetPath.trim().length === 0}
                onClick={() => send({ type: "startBackup", targetPath: targetPath.trim() })}
              >
                Start Backup
              </Button>
            </div>
          </Section>
        ) : (
          <Banner tone="info">
            {context.restoreNote ?? "Backup is not supported for this database engine."}
          </Banner>
        )}

        {context.supportsRestore ? (
          <Section title="Restore Archive">
            {context.readOnly ? (
              <Banner tone="warning">
                This profile is marked read-only. Restore is disabled to prevent accidental writes.
              </Banner>
            ) : (
              <Banner tone="warning">
                Restore executes pg_restore --single-transaction --exit-on-error against this
                database. Always verify the target connection first.
              </Banner>
            )}
            <Field label="Backup Archive File" htmlFor="restore-source-path">
              <div className="ops-path-row">
                <TextInput
                  id="restore-source-path"
                  value={sourcePath}
                  disabled={running || context.readOnly}
                  onChange={(e) => setSourcePath(e.target.value)}
                  placeholder="Choose a PostgreSQL custom-format (.dump) archive…"
                />
                <Button
                  disabled={running || context.readOnly}
                  onClick={() => send({ type: "pickRestoreSource" })}
                >
                  Browse Archive…
                </Button>
              </div>
            </Field>
            <div className="q-row">
              <Button
                variant="danger"
                disabled={running || context.readOnly || sourcePath.trim().length === 0}
                onClick={() => send({ type: "startRestore", sourcePath: sourcePath.trim() })}
              >
                Restore Database…
              </Button>
            </div>
          </Section>
        ) : context.supportsBackup && context.restoreNote ? (
          <Section title="Restore Guidance">
            <span className="ops-subtitle">{context.restoreNote}</span>
          </Section>
        ) : null}
      </main>
    </>
  );
}

function HistoryView({
  initialTab,
  profiles,
  history,
  savedQueries,
  notice,
  send,
}: {
  initialTab: OpsHistoryContext["initialTab"];
  profiles: OpsProfileRef[];
  history: HistoryEntry[];
  savedQueries: SavedQuery[];
  notice: NoticeState | null;
  send: (msg: OpsWebviewToHost) => void;
}) {
  const [tab, setTab] = useState<"history" | "saved">(initialTab);
  const [search, setSearch] = useState("");
  const [profileFilter, setProfileFilter] = useState("");
  const [statusFilter, setStatusFilter] = useState<"all" | "success" | "error">("all");
  const [selectedHistoryKey, setSelectedHistoryKey] = useState<string | null>(null);
  const [selectedSavedId, setSelectedSavedId] = useState<string | null>(null);
  const [saveName, setSaveName] = useState("");
  const [editSql, setEditSql] = useState("");
  const [editProfileId, setEditProfileId] = useState("");

  const filteredHistory = useMemo(() => {
    const q = search.trim().toLowerCase();
    return history.filter((entry) => {
      if (profileFilter && entry.profileId !== profileFilter) {
        return false;
      }
      const entryStatus = entry.status ?? "success";
      if (statusFilter !== "all" && entryStatus !== statusFilter) {
        return false;
      }
      if (!q) {
        return true;
      }
      return entry.sql.toLowerCase().includes(q) || entry.profileLabel.toLowerCase().includes(q);
    });
  }, [history, search, profileFilter, statusFilter]);

  const filteredSaved = useMemo(() => {
    const q = search.trim().toLowerCase();
    return savedQueries.filter((item) => {
      if (profileFilter && item.profileId !== profileFilter) {
        return false;
      }
      if (!q) {
        return true;
      }
      return (
        item.name.toLowerCase().includes(q) ||
        item.sql.toLowerCase().includes(q) ||
        (item.profileLabel ?? "").toLowerCase().includes(q)
      );
    });
  }, [savedQueries, search, profileFilter]);

  const selectedHistory = useMemo(() => {
    if (filteredHistory.length === 0) {
      return null;
    }
    return (
      filteredHistory.find(
        (e) => `${e.timestamp}:${e.profileId}:${e.sql.slice(0, 32)}` === selectedHistoryKey,
      ) ??
      filteredHistory[0] ??
      null
    );
  }, [filteredHistory, selectedHistoryKey]);

  const selectedSaved = useMemo(() => {
    if (filteredSaved.length === 0) {
      return null;
    }
    return filteredSaved.find((q) => q.id === selectedSavedId) ?? filteredSaved[0] ?? null;
  }, [filteredSaved, selectedSavedId]);

  useEffect(() => {
    if (tab === "saved" && selectedSaved) {
      setSaveName(selectedSaved.name);
      setEditSql(selectedSaved.sql);
      setEditProfileId(selectedSaved.profileId ?? "");
    }
  }, [tab, selectedSaved]);

  return (
    <>
      <header className="ops-header">
        <div className="ops-title-group">
          <h1 className="ops-title">Query History &amp; Saved Queries</h1>
        </div>
        <div className="q-row">
          <Button size="sm" onClick={() => send({ type: "refreshHistory" })}>
            Refresh
          </Button>
          {tab === "history" ? (
            <Button
              size="sm"
              variant="danger"
              disabled={history.length === 0}
              onClick={() => send({ type: "clearHistory" })}
            >
              Clear History
            </Button>
          ) : (
            <Button
              size="sm"
              variant="primary"
              onClick={() => {
                setSelectedSavedId("__new__");
                setSaveName("Untitled Query");
                setEditSql("SELECT 1;");
                setEditProfileId(profiles[0]?.id ?? "");
              }}
            >
              New Saved Query
            </Button>
          )}
        </div>
      </header>
      <main className="ops-main">
        {notice ? <Banner tone={notice.tone}>{notice.message}</Banner> : null}

        <Tabs<"history" | "saved">
          ariaLabel="History and Saved Queries"
          active={tab}
          onSelect={setTab}
          items={[
            { id: "history", label: "Query History", badge: history.length },
            { id: "saved", label: "Saved Queries", badge: savedQueries.length },
          ]}
        />

        <div className="ops-history-toolbar">
          <TextInput
            aria-label="Search SQL or connection"
            value={search}
            onChange={(e) => setSearch(e.target.value)}
            placeholder="Search SQL, query name, or connection…"
          />
          <SelectInput
            aria-label="Filter by connection"
            value={profileFilter}
            onChange={(e) => setProfileFilter(e.target.value)}
          >
            <option value="">All connections</option>
            {profiles.map((p) => (
              <option key={p.id} value={p.id}>
                {p.label}
              </option>
            ))}
          </SelectInput>
          {tab === "history" ? (
            <SelectInput
              aria-label="Filter by status"
              value={statusFilter}
              onChange={(e) => setStatusFilter(e.target.value as "all" | "success" | "error")}
            >
              <option value="all">All statuses</option>
              <option value="success">Succeeded</option>
              <option value="error">Failed</option>
            </SelectInput>
          ) : null}
        </div>

        {tab === "history" ? (
          <div className="ops-history-split">
            <section className="ops-list" aria-label="Query history entries">
              {filteredHistory.length === 0 ? (
                <div className="ops-empty">No matching query history entries.</div>
              ) : (
                filteredHistory.map((entry) => {
                  const itemKey = `${entry.timestamp}:${entry.profileId}:${entry.sql.slice(0, 32)}`;
                  const isCurrent = selectedHistory === entry;
                  const status = entry.status ?? "success";
                  return (
                    <button
                      key={itemKey}
                      type="button"
                      className="ops-list-item"
                      aria-current={isCurrent ? "true" : undefined}
                      onClick={() => {
                        setSelectedHistoryKey(itemKey);
                        setSaveName("");
                      }}
                    >
                      <span className="ops-item-title">
                        {entry.sql.replace(/\s+/g, " ").trim()}
                      </span>
                      <span className="ops-item-meta">
                        <span>{entry.profileLabel}</span>
                        <span>{entry.elapsedMs} ms</span>
                        <span>{entry.rowCount} rows</span>
                        <span className={status === "error" ? "ops-status-err" : "ops-status-ok"}>
                          {status === "error" ? "Failed" : "OK"}
                        </span>
                      </span>
                    </button>
                  );
                })
              )}
            </section>

            <div className="ops-inspector">
              {selectedHistory ? (
                <>
                  <div className="q-row" style={{ justifyContent: "space-between" }}>
                    <strong>{selectedHistory.profileLabel}</strong>
                    <span className="ops-subtitle">
                      {new Date(selectedHistory.timestamp).toLocaleString()} ·{" "}
                      {selectedHistory.elapsedMs} ms · {selectedHistory.rowCount} rows
                    </span>
                  </div>
                  <SqlPreviewBlock sql={selectedHistory.sql} />
                  <div className="q-row">
                    <Button
                      variant="primary"
                      onClick={() =>
                        send({
                          type: "openSql",
                          sql: selectedHistory.sql,
                          profileId: selectedHistory.profileId,
                          run: true,
                        })
                      }
                    >
                      Run Query
                    </Button>
                    <Button
                      onClick={() =>
                        send({
                          type: "openSql",
                          sql: selectedHistory.sql,
                          profileId: selectedHistory.profileId,
                          run: false,
                        })
                      }
                    >
                      Open in Editor
                    </Button>
                  </div>
                  <Field label="Save as Reusable Query" htmlFor="history-save-name">
                    <div className="ops-path-row">
                      <TextInput
                        id="history-save-name"
                        value={saveName}
                        onChange={(e) => setSaveName(e.target.value)}
                        placeholder="Query name (e.g. Active customers)"
                      />
                      <Button
                        onClick={() => {
                          send({
                            type: "saveQuery",
                            name: saveName.trim() || selectedHistory.sql.slice(0, 40),
                            sql: selectedHistory.sql,
                            profileId: selectedHistory.profileId,
                            pinned: false,
                          });
                          setSaveName("");
                        }}
                      >
                        Save Query
                      </Button>
                    </div>
                  </Field>
                </>
              ) : (
                <div className="ops-empty">Select a history item to inspect or run it.</div>
              )}
            </div>
          </div>
        ) : (
          <div className="ops-history-split">
            <section className="ops-list" aria-label="Saved queries">
              {filteredSaved.length === 0 ? (
                <div className="ops-empty">
                  No saved queries yet. Save one from History or click New Saved Query.
                </div>
              ) : (
                filteredSaved.map((item) => {
                  const isCurrent = selectedSavedId !== "__new__" && selectedSaved?.id === item.id;
                  return (
                    <button
                      key={item.id}
                      type="button"
                      className="ops-list-item"
                      aria-current={isCurrent ? "true" : undefined}
                      onClick={() => setSelectedSavedId(item.id)}
                    >
                      <span className="ops-item-title">
                        {item.pinned ? "★ " : ""}
                        {item.name}
                      </span>
                      <span className="ops-item-meta">
                        <span>{item.profileLabel ?? "Any connection"}</span>
                        <span>{item.sql.replace(/\s+/g, " ").trim().slice(0, 60)}</span>
                      </span>
                    </button>
                  );
                })
              )}
            </section>

            <div className="ops-inspector">
              {selectedSaved || selectedSavedId === "__new__" ? (
                <>
                  <Field label="Query Name" htmlFor="saved-query-name">
                    <TextInput
                      id="saved-query-name"
                      value={saveName}
                      onChange={(e) => setSaveName(e.target.value)}
                    />
                  </Field>
                  <Field label="Connection" htmlFor="saved-query-profile">
                    <SelectInput
                      id="saved-query-profile"
                      value={editProfileId}
                      onChange={(e) => setEditProfileId(e.target.value)}
                    >
                      <option value="">Any connection</option>
                      {profiles.map((p) => (
                        <option key={p.id} value={p.id}>
                          {p.label}
                        </option>
                      ))}
                    </SelectInput>
                  </Field>
                  <Field label="SQL" htmlFor="saved-query-sql">
                    <textarea
                      id="saved-query-sql"
                      className="ops-textarea"
                      value={editSql}
                      onChange={(e) => setEditSql(e.target.value)}
                    />
                  </Field>
                  <div className="q-row" style={{ flexWrap: "wrap" }}>
                    <Button
                      variant="primary"
                      onClick={() =>
                        send({
                          type: "openSql",
                          sql: editSql,
                          ...(editProfileId ? { profileId: editProfileId } : {}),
                          run: true,
                        })
                      }
                    >
                      Run Query
                    </Button>
                    <Button
                      onClick={() =>
                        send({
                          type: "openSql",
                          sql: editSql,
                          ...(editProfileId ? { profileId: editProfileId } : {}),
                          run: false,
                        })
                      }
                    >
                      Open in Editor
                    </Button>
                    <Button
                      onClick={() => {
                        const isNew = selectedSavedId === "__new__" || !selectedSaved;
                        send({
                          type: "saveQuery",
                          ...(!isNew && selectedSaved ? { id: selectedSaved.id } : {}),
                          name: saveName.trim() || "Untitled Query",
                          sql: editSql,
                          ...(editProfileId ? { profileId: editProfileId } : {}),
                          ...(selectedSaved && !isNew ? { pinned: selectedSaved.pinned } : {}),
                        });
                        if (isNew) {
                          setSelectedSavedId(null);
                        }
                      }}
                    >
                      Save Changes
                    </Button>
                    {selectedSaved && selectedSavedId !== "__new__" ? (
                      <>
                        <Button
                          onClick={() => send({ type: "togglePinQuery", id: selectedSaved.id })}
                        >
                          {selectedSaved.pinned ? "Unpin" : "Pin"}
                        </Button>
                        <Button
                          variant="danger"
                          onClick={() => send({ type: "deleteSavedQuery", id: selectedSaved.id })}
                        >
                          Delete
                        </Button>
                      </>
                    ) : null}
                  </div>
                </>
              ) : (
                <div className="ops-empty">Select a saved query or create a new one.</div>
              )}
            </div>
          </div>
        )}
      </main>
    </>
  );
}
