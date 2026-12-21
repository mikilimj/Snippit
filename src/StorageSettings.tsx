import { useEffect, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { open } from "@tauri-apps/plugin-dialog";
import {
  storageConnectSftp,
  storageConnectOauth,
  storageDisconnect,
  storageStatus,
  syncNow,
  getSyncSettings,
  setSyncSettings,
  type StorageStatus,
  type SyncSettings,
} from "./api";
import { customSizeCommit } from "./syncDiff";

type OauthProvider = "dropbox" | "drive";
type Provider = "sftp" | OauthProvider;

function providerLabel(provider: string): string {
  switch (provider) {
    case "sftp":
      return "SFTP server";
    case "dropbox":
      return "Dropbox";
    case "drive":
      return "Google Drive";
    default:
      return provider;
  }
}

/**
 * Provider-connect flow: three provider choices, then either the SFTP form
 * or an OAuth sign-in button. Fully self-contained (owns its own pending/
 * error state) so it can be reused standalone — Task 11's wizard restore
 * flow mounts this same component and just needs a callback for success.
 */
export function StorageConnectForm({ onConnected }: { onConnected: () => void }) {
  const [provider, setProvider] = useState<Provider | null>(null);

  // SFTP fields
  const [host, setHost] = useState("");
  const [port, setPort] = useState(22);
  const [user, setUser] = useState("");
  const [password, setPassword] = useState("");
  const [keyFile, setKeyFile] = useState("");
  const [sftpBasePath, setSftpBasePath] = useState("");

  // OAuth base path (shared field, reset when switching provider)
  const [oauthBasePath, setOauthBasePath] = useState("");

  const [pending, setPending] = useState(false);
  const [error, setError] = useState<string | null>(null);

  function selectProvider(p: Provider) {
    setProvider(p);
    setError(null);
    setOauthBasePath("");
  }

  async function pickKeyFile() {
    const file = await open({ multiple: false, title: "Select SSH private key" });
    if (typeof file === "string") setKeyFile(file);
  }

  async function connectSftp() {
    setPending(true);
    setError(null);
    try {
      await storageConnectSftp({
        host: host.trim(),
        port,
        user: user.trim(),
        password: password ? password : undefined,
        keyFile: keyFile ? keyFile : undefined,
        basePath: sftpBasePath.trim() ? sftpBasePath.trim() : undefined,
      });
      onConnected();
    } catch (e) {
      setError(String(e));
    } finally {
      setPending(false);
    }
  }

  async function connectOauth(p: OauthProvider) {
    setPending(true);
    setError(null);
    try {
      await storageConnectOauth(p, oauthBasePath.trim() ? oauthBasePath.trim() : undefined);
      onConnected();
    } catch (e) {
      setError(String(e));
    } finally {
      setPending(false);
    }
  }

  return (
    <div className="storage-connect">
      <div className="storage-provider-picker">
        <button
          type="button"
          className={`storage-provider-btn${provider === "sftp" ? " active" : ""}`}
          onClick={() => selectProvider("sftp")}
        >
          SFTP server
        </button>
        <button
          type="button"
          className={`storage-provider-btn${provider === "dropbox" ? " active" : ""}`}
          onClick={() => selectProvider("dropbox")}
        >
          Dropbox
        </button>
        <button
          type="button"
          className={`storage-provider-btn${provider === "drive" ? " active" : ""}`}
          onClick={() => selectProvider("drive")}
        >
          Google Drive
        </button>
      </div>

      {provider === "sftp" && (
        <div className="storage-form">
          <label className="storage-field">
            <span>Host</span>
            <input type="text" value={host} onChange={e => setHost(e.target.value)} placeholder="example.com" />
          </label>
          <label className="storage-field storage-field-port">
            <span>Port</span>
            <input
              type="number"
              value={port}
              onChange={e => setPort(e.target.value === "" ? 22 : Number(e.target.value))}
            />
          </label>
          <label className="storage-field">
            <span>Username</span>
            <input type="text" value={user} onChange={e => setUser(e.target.value)} />
          </label>
          <label className="storage-field">
            <span>Password</span>
            <input
              type="password"
              value={password}
              onChange={e => setPassword(e.target.value)}
              placeholder="or use a key file below"
            />
          </label>
          <div className="storage-actions-row">
            <button type="button" className="btn-sm" onClick={pickKeyFile}>
              {keyFile ? "Key file selected" : "Choose key file…"}
            </button>
            {keyFile && (
              <span className="settings-path storage-keyfile-path" title={keyFile}>
                {keyFile}
              </span>
            )}
          </div>
          <label className="storage-field">
            <span>Base path (optional)</span>
            <input
              type="text"
              value={sftpBasePath}
              onChange={e => setSftpBasePath(e.target.value)}
              placeholder="/remote/clips"
            />
          </label>
          <div className="settings-actions">
            <button
              className="btn-export"
              onClick={connectSftp}
              disabled={pending || !host.trim() || !user.trim()}
            >
              {pending ? "Connecting…" : "Test & Connect"}
            </button>
          </div>
        </div>
      )}

      {(provider === "dropbox" || provider === "drive") && (
        <div className="storage-form">
          <label className="storage-field">
            <span>Base path (optional)</span>
            <input
              type="text"
              value={oauthBasePath}
              onChange={e => setOauthBasePath(e.target.value)}
              placeholder="/Snippit"
            />
          </label>
          <div className="settings-actions">
            <button className="btn-export" onClick={() => connectOauth(provider)} disabled={pending}>
              {pending ? "Waiting for browser approval…" : `Sign in with ${provider === "dropbox" ? "Dropbox" : "Google"}`}
            </button>
          </div>
        </div>
      )}

      {error && <div className="msg-error">{error}</div>}
    </div>
  );
}

type SizeMode = "full" | "75" | "50" | "25" | "custom";

function percentToMode(p: number | null): SizeMode {
  if (p === null) return "full";
  if (p === 75) return "75";
  if (p === 50) return "50";
  if (p === 25) return "25";
  return "custom";
}

function SizeSelect({
  label,
  value,
  disabled,
  onSave,
  warning,
}: {
  label: string;
  value: number | null;
  disabled: boolean;
  onSave: (value: number | null) => Promise<boolean>;
  warning?: string;
}) {
  const [draft, setDraft] = useState<string | null>(null);
  const mode = draft === null ? percentToMode(value) : "custom";
  const text = draft ?? (value === null ? "" : String(value));
  const customValue = customSizeCommit(text, "apply");

  async function changeMode(mode: SizeMode) {
    if (mode === "custom") {
      setDraft(value === null ? "" : String(value));
      return;
    }
    if (await onSave(mode === "full" ? null : Number(mode))) setDraft(null);
  }

  function updateCustom(text: string, action: "edit" | "apply") {
    const next = customSizeCommit(text, action);
    if (action === "edit") setDraft(text);
    if (next !== undefined) {
      void onSave(next).then(saved => { if (saved) setDraft(null); });
    }
  }

  return (
    <div className="storage-size-row">
      <span className="export-size-label">{label}</span>
      <select
        aria-label={label}
        className="export-size-select"
        value={mode}
        disabled={disabled}
        onChange={e => void changeMode(e.target.value as SizeMode)}
      >
        <option value="full">Full size</option>
        <option value="75">75%</option>
        <option value="50">50%</option>
        <option value="25">25%</option>
        <option value="custom">Custom…</option>
      </select>
      {mode === "custom" && (
        <>
          <input
            aria-label={`${label} percent`}
            aria-invalid={text !== "" && customValue === undefined}
            className="export-size-custom"
            inputMode="numeric"
            value={text}
            disabled={disabled}
            onChange={e => updateCustom(e.target.value, "edit")}
            onKeyDown={e => {
              if (e.key === "Enter") {
                e.preventDefault();
                updateCustom(text, "apply");
              }
            }}
          />
          <button type="button" className="btn-sm" disabled={disabled || draft === null || customValue === undefined} onClick={() => updateCustom(text, "apply")}>Apply</button>
          <button type="button" className="btn-cancel" disabled={disabled || draft === null} onClick={() => setDraft(null)}>Cancel</button>
        </>
      )}
      {mode === "custom" && text !== "" && customValue === undefined && (
        <span className="storage-size-invalid">Enter a whole number from 1 to 99.</span>
      )}
      {warning && <p className="settings-hint storage-size-warning">{warning}</p>}
    </div>
  );
}

// Serialize writes across visits to Settings, using the last saved values.
let settingsWrites: Promise<void> = Promise.resolve();

/**
 * Full "Storage" settings tab: connect/connected state, size settings, tray
 * checkbox and the entry point into the diff scan (Task 9 owns the modal
 * itself — this just calls back out through `onOpenDiff`).
 */
export function StorageSection({ onOpenDiff }: { onOpenDiff?: () => void }) {
  const [status, setStatus] = useState<StorageStatus | null | undefined>(undefined);
  const [settings, setSettingsState] = useState<SyncSettings | null>(null);

  const [settingsMsg, setSettingsMsg] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  const saveInProgress = useRef(false);

  const [syncingNow, setSyncingNow] = useState(false);
  const [disconnecting, setDisconnecting] = useState(false);
  const [reconnecting, setReconnecting] = useState(false);

  function refreshStatus() {
    storageStatus()
      .then(setStatus)
      .catch(() => setStatus(null));
  }

  useEffect(() => {
    refreshStatus();
    let active = true;
    settingsWrites.then(getSyncSettings)
      .then(s => { if (active) setSettingsState(s); })
      .catch(e => { if (active) setSettingsMsg(`Couldn't load storage settings: ${e}`); });
    return () => { active = false; };
  }, []);

  useEffect(() => {
    const unStatus = listen<StorageStatus>("sync-status", e => setStatus(e.payload));
    return () => {
      unStatus.then(f => f());
    };
  }, []);

  async function saveSettings(partial: Partial<SyncSettings>): Promise<boolean> {
    if (!settings || saveInProgress.current) return false;
    saveInProgress.current = true;
    setSaving(true);
    setSettingsMsg(null);
    const write = settingsWrites.then(async () => {
      const current = await getSyncSettings();
      const next = { ...current, ...partial };
      await setSyncSettings(next);
      return next;
    });
    settingsWrites = write.then(() => {}, () => {});
    try {
      setSettingsState(await write);
      return true;
    } catch (e) {
      setSettingsMsg(`Couldn't save storage settings: ${e}`);
      return false;
    } finally {
      saveInProgress.current = false;
      setSaving(false);
    }
  }

  async function doSyncNow() {
    setSyncingNow(true);
    try {
      await syncNow();
    } catch (e) {
      console.error("Sync now failed:", e);
    } finally {
      setSyncingNow(false);
    }
  }

  async function doDisconnect() {
    if (!confirm("Disconnect from cloud storage? Sync will stop until you reconnect.")) return;
    setDisconnecting(true);
    try {
      await storageDisconnect();
      refreshStatus();
    } catch (e) {
      console.error("Disconnect failed:", e);
    } finally {
      setDisconnecting(false);
    }
  }

  return (
    <>
      <div className="settings-section">
        <span className="settings-label">Cloud sync</span>
        {reconnecting ? (
          <>
            <StorageConnectForm onConnected={() => {
              setReconnecting(false);
              refreshStatus();
            }} />
            <button className="btn-cancel" onClick={() => setReconnecting(false)}>Back</button>
          </>
        ) : status === undefined ? (
          <p className="settings-hint">Loading…</p>
        ) : status?.provider ? (
          <div className="storage-connected">
            <div className="storage-status-row">
              <span className={`storage-dot storage-dot-${status.state}`} />
              <span className="storage-provider-label">{providerLabel(status.provider)}</span>
            </div>
            {status.message && <p className="settings-hint">{status.message}</p>}
            {status.ready && (
              <p className="settings-hint">
                {status.syncedCount} clip{status.syncedCount === 1 ? "" : "s"} synced, {status.pendingCount} pending
              </p>
            )}
            <div className="settings-actions">
              <button className="btn-sm" onClick={doSyncNow} disabled={syncingNow}>
                {syncingNow ? "Syncing…" : status.ready ? "Sync now" : "Retry"}
              </button>
              {!status.ready && (
                <button className="btn-sm" onClick={() => setReconnecting(true)}>Reconnect</button>
              )}
              <button className="btn-cancel" onClick={doDisconnect} disabled={disconnecting}>
                {disconnecting ? "Disconnecting…" : "Disconnect"}
              </button>
            </div>
          </div>
        ) : (
          <StorageConnectForm onConnected={refreshStatus} />
        )}
      </div>

      <div className="settings-section">
        <span className="settings-label">Storage size</span>
        <SizeSelect
          label="Upload size"
          value={settings?.uploadSizePercent ?? null}
          disabled={!settings || saving}
          onSave={value => saveSettings({ uploadSizePercent: value })}
        />
        <SizeSelect
          label="New local recording size"
          value={settings?.localSizePercent ?? null}
          disabled={!settings || saving}
          onSave={value => saveSettings({ localSizePercent: value })}
          warning="Shrinking permanently re-encodes new recordings on this PC."
        />
        {settingsMsg && <div className="msg-error">{settingsMsg}</div>}
      </div>

      <div className="settings-section">
        <label className="music-loop">
          <input
            type="checkbox"
            checked={settings?.trayEnabled ?? false}
            disabled={!settings || saving}
            onChange={e => saveSettings({ trayEnabled: e.target.checked })}
          />
          Keep syncing in the background when the window is closed
        </label>
        <div className="settings-actions">
          <button className="btn-sm" onClick={() => onOpenDiff?.()} disabled={!status?.ready}>
            Scan for differences
          </button>
        </div>
      </div>
    </>
  );
}
