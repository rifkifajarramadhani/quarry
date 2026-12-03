import { useEffect, useRef, useState } from "react";
import type { SshAuthentication, TlsMode } from "../../../src/protocol/generated";
import {
  type ConnectionDriver,
  type ConnectionEditorInit,
  type ConnectionEnvironment,
  type ConnectionFileField,
  type ConnectionFormDraft,
  type ConnectionWebviewToHost,
  createEmptyDraft,
  defaultPortForDriver,
  defaultTlsForHost,
  type PersistedConnectionEditorState,
  parseConnectionHostToWebview,
  parseConnectionUri,
  sanitizePersistedConnectionState,
  validateConnectionDraft,
} from "../../../src/shared/connection-messages";
import {
  Badge,
  Banner,
  Button,
  Checkbox,
  Field,
  Section,
  SelectInput,
  type TabItem,
  Tabs,
  TextInput,
} from "../ui/primitives";
import { createWebviewBridge } from "../ui/vscode-bridge";

type EditorTab = PersistedConnectionEditorState["activeTab"];

const bridge = createWebviewBridge<PersistedConnectionEditorState, ConnectionWebviewToHost>();

const ENGINE_TILES: readonly { driver: ConnectionDriver; title: string; subtitle: string }[] = [
  { driver: "postgres", title: "PostgreSQL", subtitle: "TCP / Unix socket · TLS · SSH" },
  { driver: "mysql", title: "MySQL / MariaDB", subtitle: "TCP · TLS · SSH" },
  { driver: "sqlite", title: "SQLite", subtitle: "Local or remote workspace file" },
];

const TLS_OPTIONS: readonly { value: TlsMode; label: string }[] = [
  { value: "verify-full", label: "verify-full (Verify CA & hostname)" },
  { value: "verify-ca", label: "verify-ca (Verify CA chain only)" },
  { value: "require", label: "require (Encrypt, skip verification)" },
  { value: "prefer", label: "prefer (Encrypt when offered)" },
  { value: "disable", label: "disable (Plaintext)" },
];

type TestStatus =
  | { state: "idle" }
  | { state: "testing"; requestId: number }
  | { state: "ok"; serverVersion: string; latencyMs: number; tlsActive: boolean }
  | { state: "error"; code: string; message: string };

export function ConnectionEditorApp() {
  const [init, setInit] = useState<ConnectionEditorInit | null>(null);
  const [draft, setDraft] = useState<ConnectionFormDraft>(() => createEmptyDraft("postgres"));
  const [activeTab, setActiveTab] = useState<EditorTab>("general");
  const [uriInput, setUriInput] = useState("");
  const [uriFeedback, setUriFeedback] = useState<{
    tone: "success" | "error";
    text: string;
  } | null>(null);
  // Secrets stay strictly in ephemeral React state — never written to vscode.setState.
  const [password, setPassword] = useState("");
  const [sshSecret, setSshSecret] = useState("");
  const [clearPassword, setClearPassword] = useState(false);
  const [clearSshSecret, setClearSshSecret] = useState(false);
  const [hasSavedPassword, setHasSavedPassword] = useState(false);
  const [hasSavedSshSecret, setHasSavedSshSecret] = useState(false);
  const [errors, setErrors] = useState<Record<string, string>>({});
  const [testStatus, setTestStatus] = useState<TestStatus>({ state: "idle" });
  const [saveBanner, setSaveBanner] = useState<{ tone: "success" | "error"; text: string } | null>(
    null,
  );
  const [saving, setSaving] = useState(false);
  const nextRequestId = useRef(1);
  const activeTestId = useRef<number | null>(null);

  useEffect(() => {
    const onMessage = (event: MessageEvent<unknown>) => {
      const msg = parseConnectionHostToWebview(event.data);
      if (!msg) {
        return;
      }
      switch (msg.type) {
        case "init": {
          const restored = bridge.getState();
          const sameTarget = restored && restored.profileId === msg.payload.draft.profileId;
          setInit(msg.payload);
          setDraft(sameTarget ? restored.draft : msg.payload.draft);
          setActiveTab(sameTarget ? restored.activeTab : "general");
          setHasSavedPassword(msg.payload.hasSavedPassword);
          setHasSavedSshSecret(msg.payload.hasSavedSshSecret);
          setPassword("");
          setSshSecret("");
          setClearPassword(false);
          setClearSshSecret(false);
          return;
        }
        case "filePicked":
          setDraft((prev) => {
            const next = { ...prev, [msg.field]: msg.path };
            if (msg.field === "sqlitePath" && !prev.label.trim()) {
              next.label = msg.path.split(/[/\\]/).filter(Boolean).pop() ?? msg.path;
            }
            return next;
          });
          setErrors((prev) => {
            const copy = { ...prev };
            delete copy[msg.field];
            return copy;
          });
          return;
        case "testResult":
          if (activeTestId.current !== msg.requestId) {
            return;
          }
          if (msg.ok) {
            setTestStatus({
              state: "ok",
              serverVersion: msg.serverVersion,
              latencyMs: msg.latencyMs,
              tlsActive: msg.tlsActive,
            });
          } else {
            setTestStatus({ state: "error", code: msg.code, message: msg.message });
          }
          return;
        case "saved":
          setSaving(false);
          // Strip typed secrets immediately after Save.
          setPassword("");
          setSshSecret("");
          setClearPassword(false);
          setClearSshSecret(false);
          setHasSavedPassword(msg.hasSavedPassword);
          setHasSavedSshSecret(msg.hasSavedSshSecret);
          setDraft((prev) => ({ ...prev, profileId: msg.profileId }));
          setInit((prev) => (prev ? { ...prev, mode: "edit" } : prev));
          setSaveBanner({ tone: "success", text: "Connection saved." });
          return;
        case "saveError":
          setSaving(false);
          setSaveBanner({ tone: "error", text: msg.message });
          return;
      }
    };
    window.addEventListener("message", onMessage);
    bridge.post({ type: "ready" });
    return () => window.removeEventListener("message", onMessage);
  }, []);

  // Persist non-secret draft state only (never password or sshSecret).
  useEffect(() => {
    if (!init) {
      return;
    }
    bridge.setState(
      sanitizePersistedConnectionState({
        ...(draft.profileId ? { profileId: draft.profileId } : {}),
        activeTab,
        draft,
      }),
    );
  }, [init, activeTab, draft]);

  const updateDraft = (patch: Partial<ConnectionFormDraft>) => {
    setDraft((prev) => ({ ...prev, ...patch }));
    setSaveBanner(null);
    setErrors((prev) => {
      const copy = { ...prev };
      for (const key of Object.keys(patch)) {
        delete copy[key];
      }
      return copy;
    });
  };

  const selectDriver = (driver: ConnectionDriver) => {
    if (init?.mode === "edit") {
      return;
    }
    const defaultPort = defaultPortForDriver(driver);
    updateDraft({
      driver,
      ...(driver !== "sqlite" ? { port: defaultPort } : {}),
    });
    if (driver === "sqlite" && (activeTab === "tls" || activeTab === "ssh")) {
      setActiveTab("general");
    }
  };

  const handleApplyUri = () => {
    const parsed = parseConnectionUri(uriInput);
    if (!parsed.ok) {
      setUriFeedback({ tone: "error", text: parsed.error });
      return;
    }
    // Clear the URI input immediately so embedded passwords do not stay visible in the box.
    setUriInput("");
    setDraft((prev) => {
      const nextDriver = init?.mode === "edit" ? prev.driver : (parsed.patch.driver ?? prev.driver);
      return {
        ...prev,
        ...parsed.patch,
        driver: nextDriver,
        label: prev.label.trim() ? prev.label : (parsed.patch.label ?? prev.label),
      };
    });
    if (parsed.password !== undefined) {
      setPassword(parsed.password);
      setClearPassword(false);
    }
    setErrors({});
    setUriFeedback({
      tone: "success",
      text:
        parsed.password !== undefined
          ? "Parsed URI into form fields (password loaded into memory only; never persisted in state)."
          : "Parsed URI into form fields.",
    });
  };

  const pickFile = (field: ConnectionFileField) => {
    bridge.post({ type: "pickFile", field });
  };

  const handleTest = () => {
    const nextErrors = validateConnectionDraft(draft);
    setErrors(nextErrors);
    if (Object.keys(nextErrors).length > 0) {
      return;
    }
    const requestId = nextRequestId.current++;
    activeTestId.current = requestId;
    setTestStatus({ state: "testing", requestId });
    bridge.post({
      type: "testConnection",
      requestId,
      draft,
      ...(password ? { password } : {}),
      ...(sshSecret ? { sshSecret } : {}),
      ...(clearPassword ? { clearPassword: true } : {}),
      ...(clearSshSecret ? { clearSshSecret: true } : {}),
    });
  };

  const handleSave = () => {
    const nextErrors = validateConnectionDraft(draft);
    setErrors(nextErrors);
    if (Object.keys(nextErrors).length > 0) {
      return;
    }
    setSaving(true);
    setSaveBanner(null);
    bridge.post({
      type: "saveConnection",
      draft,
      ...(password ? { password } : {}),
      ...(sshSecret ? { sshSecret } : {}),
      ...(clearPassword ? { clearPassword: true } : {}),
      ...(clearSshSecret ? { clearSshSecret: true } : {}),
    });
  };

  const tabs: TabItem<EditorTab>[] =
    draft.driver === "sqlite"
      ? [
          { id: "general", label: "General" },
          { id: "safety", label: "Safety & Environment" },
        ]
      : [
          { id: "general", label: "General" },
          { id: "tls", label: "TLS / SSL", badge: draft.tlsMode },
          { id: "ssh", label: "SSH Tunnel", badge: draft.sshEnabled ? "On" : undefined },
          { id: "safety", label: "Safety & Environment" },
        ];

  const isEdit = init?.mode === "edit";

  return (
    <div className="q-surface">
      <header className="q-header">
        <div>
          <h1 className="q-header-title">
            {isEdit ? `Edit Connection: ${draft.label || "Untitled"}` : "New Connection"}
          </h1>
          <p className="q-header-subtitle">
            Credentials are stored exclusively in VS Code SecretStorage and never persisted in form
            state.
          </p>
        </div>
        <div className="q-row">
          <Badge tone={draft.environment}>{draft.environment}</Badge>
          {draft.readOnly ? <Badge>Read-only</Badge> : null}
        </div>
      </header>

      <main className="q-body">
        <div className="q-container">
          <Section title="Database Engine">
            <fieldset className="q-grid-3 q-fieldset" aria-label="Database engine">
              {ENGINE_TILES.map((tile) => (
                <button
                  key={tile.driver}
                  type="button"
                  className="q-tile"
                  aria-pressed={draft.driver === tile.driver}
                  disabled={isEdit && draft.driver !== tile.driver}
                  onClick={() => selectDriver(tile.driver)}
                >
                  <strong>{tile.title}</strong>
                  <span className="q-tile-sub">{tile.subtitle}</span>
                </button>
              ))}
            </fieldset>
          </Section>

          <Section title="Quick Fill from Connection URI">
            <div className="q-input-group">
              <TextInput
                aria-label="Connection URI"
                placeholder="postgres://user:pass@host:5432/dbname?sslmode=verify-full  or  mysql://...  or  sqlite:///path/to.db"
                value={uriInput}
                onChange={(e) => setUriInput(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === "Enter") {
                    e.preventDefault();
                    handleApplyUri();
                  }
                }}
              />
              <Button onClick={handleApplyUri}>Parse URI</Button>
            </div>
            {uriFeedback ? (
              <Banner tone={uriFeedback.tone}>{uriFeedback.text}</Banner>
            ) : (
              <span className="q-hint">
                Supports postgres://, postgresql://, mysql://, and sqlite://. The URI box is cleared
                after parsing.
              </span>
            )}
          </Section>

          <Tabs
            items={tabs}
            active={activeTab}
            onSelect={setActiveTab}
            ariaLabel="Connection settings"
          />

          {activeTab === "general" ? (
            <Section title="General Settings">
              <div className="q-grid-2">
                <Field label="Connection Name" htmlFor="conn-label" error={errors["label"]}>
                  <TextInput
                    id="conn-label"
                    value={draft.label}
                    placeholder="e.g. Local Postgres"
                    onChange={(e) => updateDraft({ label: e.target.value })}
                  />
                </Field>
                <Field
                  label="Group / Folder (optional)"
                  htmlFor="conn-group"
                  hint="Organize connections into explorer folders."
                >
                  <TextInput
                    id="conn-group"
                    list="existing-groups"
                    value={draft.group}
                    placeholder="e.g. Analytics, Production"
                    onChange={(e) => updateDraft({ group: e.target.value })}
                  />
                  <datalist id="existing-groups">
                    {(init?.existingGroups ?? []).map((group) => (
                      <option key={group} value={group} />
                    ))}
                  </datalist>
                </Field>
              </div>

              {draft.driver === "sqlite" ? (
                <>
                  <Field
                    label="Database File Path"
                    htmlFor="sqlite-path"
                    error={errors["sqlitePath"]}
                    hint="Path on the workspace host running Quarry."
                  >
                    <div className="q-input-group">
                      <TextInput
                        id="sqlite-path"
                        value={draft.sqlitePath}
                        placeholder="/path/to/database.db"
                        onChange={(e) => updateDraft({ sqlitePath: e.target.value })}
                      />
                      <Button onClick={() => pickFile("sqlitePath")}>Browse…</Button>
                    </div>
                  </Field>
                  <Checkbox
                    id="sqlite-create"
                    checked={draft.createIfMissing}
                    onChange={(checked) => updateDraft({ createIfMissing: checked })}
                    label="Create database file if missing when testing"
                  />
                </>
              ) : (
                <>
                  <div className="q-grid-2">
                    <Field label="Host" htmlFor="conn-host" error={errors["host"]}>
                      <TextInput
                        id="conn-host"
                        value={draft.host}
                        placeholder="localhost or db.example.com"
                        onChange={(e) => {
                          const nextHost = e.target.value;
                          updateDraft({
                            host: nextHost,
                            ...(!isEdit ? { tlsMode: defaultTlsForHost(nextHost) } : {}),
                          });
                        }}
                      />
                    </Field>
                    <Field label="Port" htmlFor="conn-port" error={errors["port"]}>
                      <TextInput
                        id="conn-port"
                        type="number"
                        min={1}
                        max={65535}
                        value={String(draft.port)}
                        onChange={(e) => updateDraft({ port: Number(e.target.value) })}
                      />
                    </Field>
                  </div>
                  <div className="q-grid-2">
                    <Field label="User" htmlFor="conn-user" error={errors["user"]}>
                      <TextInput
                        id="conn-user"
                        value={draft.user}
                        placeholder={draft.driver === "postgres" ? "postgres" : "root"}
                        onChange={(e) => updateDraft({ user: e.target.value })}
                      />
                    </Field>
                    <Field label="Database (optional)" htmlFor="conn-db">
                      <TextInput
                        id="conn-db"
                        value={draft.database}
                        placeholder="Default database"
                        onChange={(e) => updateDraft({ database: e.target.value })}
                      />
                    </Field>
                  </div>
                  <Field
                    label="Password"
                    htmlFor="conn-password"
                    hint={
                      hasSavedPassword && !clearPassword
                        ? "A password is saved in SecretStorage. Leave blank to keep it."
                        : "Stored securely in VS Code SecretStorage."
                    }
                  >
                    <TextInput
                      id="conn-password"
                      type="password"
                      autoComplete="off"
                      value={password}
                      placeholder={
                        hasSavedPassword && !clearPassword
                          ? "•••••••• (saved — leave blank to keep)"
                          : "Optional password"
                      }
                      onChange={(e) => {
                        setPassword(e.target.value);
                        if (e.target.value) {
                          setClearPassword(false);
                        }
                      }}
                    />
                  </Field>
                  {hasSavedPassword ? (
                    <Checkbox
                      id="clear-password"
                      checked={clearPassword}
                      onChange={(checked) => {
                        setClearPassword(checked);
                        if (checked) {
                          setPassword("");
                        }
                      }}
                      label="Remove saved password from SecretStorage"
                    />
                  ) : null}
                </>
              )}
            </Section>
          ) : null}

          {activeTab === "tls" && draft.driver !== "sqlite" ? (
            <Section title="TLS / SSL Security">
              <Field label="TLS Mode" htmlFor="tls-mode">
                <SelectInput
                  id="tls-mode"
                  value={draft.tlsMode}
                  onChange={(e) => updateDraft({ tlsMode: e.target.value as TlsMode })}
                >
                  {TLS_OPTIONS.map((opt) => (
                    <option key={opt.value} value={opt.value}>
                      {opt.label}
                    </option>
                  ))}
                </SelectInput>
              </Field>
              {draft.tlsMode !== "disable" ? (
                <>
                  <Field
                    label="Custom CA Certificate File (optional)"
                    htmlFor="tls-ca"
                    hint="Replaces the OS trust store for this profile."
                  >
                    <div className="q-input-group">
                      <TextInput
                        id="tls-ca"
                        value={draft.caFile}
                        placeholder="/path/to/ca.pem"
                        onChange={(e) => updateDraft({ caFile: e.target.value })}
                      />
                      <Button onClick={() => pickFile("caFile")}>Browse…</Button>
                    </div>
                  </Field>
                  <div className="q-grid-2">
                    <Field label="Client Certificate File (mTLS)" htmlFor="tls-cert">
                      <div className="q-input-group">
                        <TextInput
                          id="tls-cert"
                          value={draft.clientCertFile}
                          placeholder="/path/to/client.crt"
                          onChange={(e) => updateDraft({ clientCertFile: e.target.value })}
                        />
                        <Button onClick={() => pickFile("clientCertFile")}>Browse…</Button>
                      </div>
                    </Field>
                    <Field
                      label="Client Private Key File (mTLS)"
                      htmlFor="tls-key"
                      error={errors["clientKeyFile"]}
                    >
                      <div className="q-input-group">
                        <TextInput
                          id="tls-key"
                          value={draft.clientKeyFile}
                          placeholder="/path/to/client.key"
                          onChange={(e) => updateDraft({ clientKeyFile: e.target.value })}
                        />
                        <Button onClick={() => pickFile("clientKeyFile")}>Browse…</Button>
                      </div>
                    </Field>
                  </div>
                </>
              ) : (
                <Banner tone="warning">
                  TLS is disabled. Traffic to this database will be unencrypted.
                </Banner>
              )}
            </Section>
          ) : null}

          {activeTab === "ssh" && draft.driver !== "sqlite" ? (
            <Section title="SSH Tunnel">
              <Checkbox
                id="ssh-enabled"
                checked={draft.sshEnabled}
                onChange={(checked) => updateDraft({ sshEnabled: checked })}
                label="Connect through an in-process SSH bastion tunnel"
              />
              {draft.sshEnabled ? (
                <>
                  <div className="q-grid-2">
                    <Field label="SSH Bastion Host" htmlFor="ssh-host" error={errors["sshHost"]}>
                      <TextInput
                        id="ssh-host"
                        value={draft.sshHost}
                        placeholder="bastion.example.com"
                        onChange={(e) => updateDraft({ sshHost: e.target.value })}
                      />
                    </Field>
                    <Field label="SSH Port" htmlFor="ssh-port" error={errors["sshPort"]}>
                      <TextInput
                        id="ssh-port"
                        type="number"
                        min={1}
                        max={65535}
                        value={String(draft.sshPort)}
                        onChange={(e) => updateDraft({ sshPort: Number(e.target.value) })}
                      />
                    </Field>
                  </div>
                  <div className="q-grid-2">
                    <Field label="SSH User" htmlFor="ssh-user" error={errors["sshUser"]}>
                      <TextInput
                        id="ssh-user"
                        value={draft.sshUser}
                        placeholder="ubuntu"
                        onChange={(e) => updateDraft({ sshUser: e.target.value })}
                      />
                    </Field>
                    <Field label="SSH Authentication" htmlFor="ssh-auth">
                      <SelectInput
                        id="ssh-auth"
                        value={draft.sshAuth}
                        onChange={(e) =>
                          updateDraft({ sshAuth: e.target.value as SshAuthentication })
                        }
                      >
                        <option value="agent">SSH Agent</option>
                        <option value="privateKey">Private Key</option>
                        <option value="password">Password</option>
                      </SelectInput>
                    </Field>
                  </div>
                  {draft.sshAuth === "privateKey" ? (
                    <Field
                      label="Private Key File"
                      htmlFor="ssh-key-path"
                      error={errors["sshPrivateKeyPath"]}
                    >
                      <div className="q-input-group">
                        <TextInput
                          id="ssh-key-path"
                          value={draft.sshPrivateKeyPath}
                          placeholder="/home/user/.ssh/id_ed25519"
                          onChange={(e) => updateDraft({ sshPrivateKeyPath: e.target.value })}
                        />
                        <Button onClick={() => pickFile("sshPrivateKeyPath")}>Browse…</Button>
                      </div>
                    </Field>
                  ) : null}
                  {draft.sshAuth !== "agent" ? (
                    <>
                      <Field
                        label={
                          draft.sshAuth === "password"
                            ? "SSH Password"
                            : "Private Key Passphrase (optional)"
                        }
                        htmlFor="ssh-secret"
                        hint={
                          hasSavedSshSecret && !clearSshSecret
                            ? "An SSH credential is saved in SecretStorage. Leave blank to keep it."
                            : "Stored securely in VS Code SecretStorage."
                        }
                      >
                        <TextInput
                          id="ssh-secret"
                          type="password"
                          autoComplete="off"
                          value={sshSecret}
                          placeholder={
                            hasSavedSshSecret && !clearSshSecret
                              ? "•••••••• (saved — leave blank to keep)"
                              : draft.sshAuth === "password"
                                ? "SSH password"
                                : "Optional passphrase"
                          }
                          onChange={(e) => {
                            setSshSecret(e.target.value);
                            if (e.target.value) {
                              setClearSshSecret(false);
                            }
                          }}
                        />
                      </Field>
                      {hasSavedSshSecret ? (
                        <Checkbox
                          id="clear-ssh-secret"
                          checked={clearSshSecret}
                          onChange={(checked) => {
                            setClearSshSecret(checked);
                            if (checked) {
                              setSshSecret("");
                            }
                          }}
                          label="Remove saved SSH secret from SecretStorage"
                        />
                      ) : null}
                    </>
                  ) : null}
                </>
              ) : null}
            </Section>
          ) : null}

          {activeTab === "safety" ? (
            <Section title="Safety Rails & Environment">
              <Field
                label="Environment Tag"
                htmlFor="conn-env"
                hint="Production profiles display red badges and enforce destructive-query confirmation."
              >
                <SelectInput
                  id="conn-env"
                  value={draft.environment}
                  onChange={(e) =>
                    updateDraft({ environment: e.target.value as ConnectionEnvironment })
                  }
                >
                  <option value="dev">dev (Green)</option>
                  <option value="staging">staging (Yellow)</option>
                  <option value="production">production (Red)</option>
                </SelectInput>
              </Field>
              <Checkbox
                id="conn-readonly"
                checked={draft.readOnly}
                onChange={(checked) => updateDraft({ readOnly: checked })}
                label="Database-enforced read-only mode (rejects writes at the database level)"
              />
            </Section>
          ) : null}

          {testStatus.state === "testing" ? (
            <Banner tone="info">Testing connection…</Banner>
          ) : testStatus.state === "ok" ? (
            <Banner tone="success" title="Connection succeeded">
              {testStatus.serverVersion} · {testStatus.latencyMs} ms ·{" "}
              {testStatus.tlsActive ? "TLS encrypted" : "Unencrypted"}
            </Banner>
          ) : testStatus.state === "error" ? (
            <Banner tone="error" title={`Connection test failed (${testStatus.code})`}>
              {testStatus.message}
            </Banner>
          ) : null}

          {saveBanner ? <Banner tone={saveBanner.tone}>{saveBanner.text}</Banner> : null}
        </div>
      </main>

      <footer className="q-footer">
        <div className="q-row">
          <Button onClick={handleTest} disabled={testStatus.state === "testing" || saving}>
            {testStatus.state === "testing" ? "Testing…" : "Test Connection"}
          </Button>
        </div>
        <div className="q-row">
          <Button variant="ghost" onClick={() => bridge.post({ type: "cancel" })}>
            Close
          </Button>
          <Button variant="primary" onClick={handleSave} disabled={saving}>
            {saving ? "Saving…" : isEdit ? "Save Changes" : "Save Connection"}
          </Button>
        </div>
      </footer>
    </div>
  );
}
