import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import {
  CheckCircle2,
  Download,
  HelpCircle,
  RefreshCw,
  Wrench,
  XCircle,
} from "lucide-react";
import { friendlyErrorEn } from "../../lib/format";
import { useT, type StringKey } from "../../lib/i18n";
import { IS_TAURI } from "../../lib/env";
import { ConfirmModal } from "../../components/v3/ConfirmModal";

// Payload shape of the Rust `pi_stack_status` command (src-tauri/src/lib.rs).
// Fields are snake_case on purpose — the neighbouring GentleAiStatus struct
// carries no `rename_all` either, so camelCase here would be the odd one out.
interface PiCliInfo {
  version: string | null;
  path: string | null;
}

interface PiStackClaudeCodeInfo {
  version: string | null;
}

interface GentlePiInfo {
  installed: boolean;
  version: string | null;
  root: string | null;
}

interface GentleAiBinaryInfo {
  pinned_version: string | null;
  expected_path: string | null;
  present: boolean;
}

interface PiSettingsInfo {
  default_provider: string | null;
  default_model: string | null;
  tui_mode: string | null;
  packages: string[];
}

interface PiStackStatus {
  pi: PiCliInfo;
  claude_code: PiStackClaudeCodeInfo;
  gentle_pi: GentlePiInfo;
  gentle_ai_binary: GentleAiBinaryInfo;
  settings: PiSettingsInfo;
  errors: string[];
}

// Payload shape of the Rust `install_pi_stack` command — one entry per
// step actually attempted (a failing step stops the sequence early, so
// this can be shorter than the full plan).
interface InstallStepResult {
  name: string;
  ok: boolean;
  output_tail: string;
}

// Payload shape of the Rust `local_shell_status` command
// (src-tauri/src/local_shell.rs). Kept in snake_case to mirror the Rust struct.
interface LocalShellStatus {
  ollama_installed: boolean;
  ollama_version: string | null;
  ollama_latest: string | null;
  ollama_running: boolean;
  base_model_present: boolean;
  shell_model_present: boolean;
  pi_model_configured: boolean;
  pi_version: string | null;
  gentle_shell_version: string | null;
}

function isNewerVersion(latest: string | null, current: string | null): boolean {
  if (!latest || !current) return false;
  const parse = (v: string) =>
    v
      .replace(/^v/i, "")
      .split(".")
      .map((n) => Number.parseInt(n, 10) || 0);
  const a = parse(latest);
  const b = parse(current);
  const len = Math.max(a.length, b.length);
  for (let i = 0; i < len; i++) {
    const av = a[i] ?? 0;
    const bv = b[i] ?? 0;
    if (av !== bv) return av > bv;
  }
  return false;
}

type RowState = "ok" | "missing" | "unknown";
type TFunc = ReturnType<typeof useT>["t"];

// Em dash placeholder for a null scalar — same convention as WorkspaceCard /
// SettingsView (`value ?? "—"`). It's punctuation, not prose, so it doesn't
// need a translation key.
const dash = (v: string | null): string => v ?? "—";

const STATE_ICON: Record<RowState, typeof CheckCircle2> = {
  ok: CheckCircle2,
  missing: XCircle,
  unknown: HelpCircle,
};

// Reuses ClaudeView's exact pill vocabulary (v3-gai-status-pill[-ok|-missing])
// instead of inventing new CSS. "unknown" falls back to the unmodified base
// pill class, which already renders as a neutral/bordered chip.
const STATE_PILL_CLASS: Record<RowState, string> = {
  ok: "v3-gai-status-pill v3-gai-status-pill-ok",
  missing: "v3-gai-status-pill v3-gai-status-pill-missing",
  unknown: "v3-gai-status-pill",
};

const STATE_LABEL_KEY: Record<RowState, StringKey> = {
  ok: "pi.state_ok",
  missing: "pi.state_missing",
  unknown: "pi.state_unknown",
};

function StatusPill({ state, t }: { state: RowState; t: TFunc }) {
  const Icon = STATE_ICON[state];
  return (
    <span className={STATE_PILL_CLASS[state]}>
      <Icon size={11} strokeWidth={2.4} />
      {t(STATE_LABEL_KEY[state])}
    </span>
  );
}

// One health row — mirrors ClaudeView's `.v3-claude-row` list-item shape
// (name + pill on the title line, a clamped meta line below). `detail` is an
// optional unclamped paragraph (reuses `.v3-gai-component-desc`) for the
// gentle-ai binary fix instructions and the settings package list, neither
// of which should be silently truncated.
function StatusRow({
  title,
  state,
  meta,
  detail,
  t,
}: {
  title: string;
  state: RowState;
  meta: string;
  detail?: string;
  t: TFunc;
}) {
  return (
    <li className="v3-claude-row">
      <div className="v3-claude-row-body">
        <div className="v3-claude-row-title">
          <span className="v3-claude-row-name">{title}</span>
          <StatusPill state={state} t={t} />
        </div>
        <div className="v3-claude-row-meta">{meta}</div>
        {detail && <p className="v3-gai-component-desc">{detail}</p>}
      </div>
    </li>
  );
}

// Shared step-result list used by both Pi stack install/update and Local shell
// repair/update so step badges and failure output render identically.
function StepResultsList({
  results,
  successText,
  stoppedText,
  t,
}: {
  results: InstallStepResult[];
  successText: string;
  stoppedText: string;
  t: TFunc;
}) {
  const allOk = results.every((r) => r.ok);
  return (
    <>
      <div
        className={allOk ? "v3-success" : "v3-error"}
        role="status"
        aria-live="polite"
      >
        {allOk ? successText : stoppedText}
      </div>
      <ul className="v3-list">
        {results.map((r, i) => (
          <li key={i} className="v3-claude-row">
            <div className="v3-claude-row-body">
              <div className="v3-claude-row-title">
                <span className="v3-claude-row-name">{r.name}</span>
                <span
                  className={
                    "v3-gai-status-pill " +
                    (r.ok
                      ? "v3-gai-status-pill-ok"
                      : "v3-gai-status-pill-missing")
                  }
                >
                  {r.ok ? (
                    <CheckCircle2 size={11} strokeWidth={2.4} />
                  ) : (
                    <XCircle size={11} strokeWidth={2.4} />
                  )}
                  {r.ok ? t("pi.install_step_ok") : t("pi.install_step_failed")}
                </span>
              </div>
              {!r.ok && r.output_tail && (
                <p className="v3-gai-component-desc">{r.output_tail}</p>
              )}
            </div>
          </li>
        ))}
      </ul>
    </>
  );
}

function LocalShellCard({
  refreshNonce,
  onStackChanged,
  t,
}: {
  refreshNonce: number;
  onStackChanged: () => void;
  t: TFunc;
}) {
  const [status, setStatus] = useState<LocalShellStatus | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [localNonce, setLocalNonce] = useState(0);

  const [running, setRunning] = useState<"repair" | "update" | null>(null);
  const [lastRun, setLastRun] = useState<"repair" | "update">("repair");
  const [results, setResults] = useState<InstallStepResult[] | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);
  const [confirmAction, setConfirmAction] = useState<"repair" | "update" | null>(
    null
  );

  useEffect(() => {
    if (!IS_TAURI) {
      setLoading(false);
      return;
    }
    let cancelled = false;
    setLoading(true);
    setError(null);
    invoke<LocalShellStatus>("local_shell_status")
      .then((st) => {
        if (cancelled) return;
        setStatus(st);
        setLoading(false);
      })
      .catch((e) => {
        if (!cancelled) {
          setError(friendlyErrorEn(e));
          setLoading(false);
        }
      });
    return () => {
      cancelled = true;
    };
  }, [refreshNonce, localNonce]);

  const runAction = async (kind: "repair" | "update") => {
    if (!IS_TAURI || running !== null) return;
    setRunning(kind);
    setLastRun(kind);
    setResults(null);
    setActionError(null);
    try {
      const cmd =
        kind === "repair" ? "repair_local_shell" : "update_local_shell";
      const stepResults = await invoke<InstallStepResult[]>(cmd);
      setResults(stepResults);
      if (kind === "update") {
        onStackChanged();
      } else {
        setLocalNonce((n) => n + 1);
      }
    } catch (e) {
      setActionError(friendlyErrorEn(e));
    } finally {
      setRunning(null);
    }
  };

  const handleRepairClick = () => {
    if (!status?.base_model_present) {
      setConfirmAction("repair");
      return;
    }
    void runAction("repair");
  };

  const handleUpdateClick = () => {
    setConfirmAction("update");
  };

  // With Ollama missing there is no installed version to compare against, so
  // a known latest release is something to install, never "up to date".
  const hasUpdate = status
    ? Boolean(status.ollama_latest) &&
      (!status.ollama_version ||
        isNewerVersion(status.ollama_latest, status.ollama_version))
    : false;
  const busy = running !== null;

  return (
    <article className="v3-card">
      <header className="v3-card-head">
        <h2 className="v3-card-title">{t("pi.local_title")}</h2>
      </header>
      <p className="v3-subtitle">{t("pi.local_desc")}</p>

      {error && (
        <div className="v3-error" role="alert" aria-live="assertive">
          {error}
        </div>
      )}

      {loading && !status ? (
        <div className="v3-empty">{t("common.loading")}</div>
      ) : !status ? (
        !error && <div className="v3-empty">{t("pi.local_unavailable")}</div>
      ) : (
        <>
          <ul className="v3-list">
            <StatusRow
              title={t("pi.local_row_ollama_title")}
              state={status.ollama_installed ? "ok" : "missing"}
              meta={
                status.ollama_installed
                  ? t("pi.local_row_ollama_meta", {
                      version: dash(status.ollama_version),
                    })
                  : t("pi.local_row_ollama_missing")
              }
              t={t}
            />
            <StatusRow
              title={t("pi.local_row_latest_title")}
              state={status.ollama_latest ? "ok" : "unknown"}
              meta={
                status.ollama_latest
                  ? t(
                      hasUpdate
                        ? "pi.local_row_latest_update"
                        : "pi.local_row_latest_meta",
                      { latest: status.ollama_latest }
                    )
                  : t("pi.local_row_latest_unknown")
              }
              t={t}
            />
            <StatusRow
              title={t("pi.local_row_server_title")}
              state={status.ollama_running ? "ok" : "missing"}
              meta={t(
                status.ollama_running
                  ? "pi.local_row_server_running"
                  : "pi.local_row_server_stopped"
              )}
              t={t}
            />
            <StatusRow
              title={t("pi.local_row_base_model_title")}
              state={status.base_model_present ? "ok" : "missing"}
              meta={t(
                status.base_model_present
                  ? "pi.local_row_base_model_present"
                  : "pi.local_row_base_model_missing"
              )}
              t={t}
            />
            <StatusRow
              title={t("pi.local_row_shell_model_title")}
              state={status.shell_model_present ? "ok" : "missing"}
              meta={t(
                status.shell_model_present
                  ? "pi.local_row_shell_model_present"
                  : "pi.local_row_shell_model_missing"
              )}
              t={t}
            />
            <StatusRow
              title={t("pi.local_row_pi_config_title")}
              state={status.pi_model_configured ? "ok" : "missing"}
              meta={t(
                status.pi_model_configured
                  ? "pi.local_row_pi_config_present"
                  : "pi.local_row_pi_config_missing"
              )}
              t={t}
            />
            <StatusRow
              title={t("pi.local_row_gentle_shell_title")}
              state={status.gentle_shell_version ? "ok" : "missing"}
              meta={
                status.gentle_shell_version
                  ? t("pi.local_row_pi_version_meta", {
                      version: status.gentle_shell_version,
                    })
                  : t("pi.local_row_gentle_shell_missing")
              }
              t={t}
            />
            <StatusRow
              title={t("pi.local_row_pi_version_title")}
              state={status.pi_version ? "ok" : "missing"}
              meta={t("pi.local_row_pi_version_meta", {
                version: dash(status.pi_version),
              })}
              t={t}
            />
          </ul>

          <div className="v3-gai-sync-actions">
            <button
              type="button"
              className="v3-btn-primary"
              onClick={handleRepairClick}
              disabled={busy || loading}
            >
              <Wrench size={13} strokeWidth={2} />
              {running === "repair"
                ? t("pi.local_repair_running")
                : t("pi.local_repair_button")}
            </button>
            <button
              type="button"
              className="v3-btn-ghost"
              onClick={handleUpdateClick}
              disabled={busy || loading}
            >
              <RefreshCw size={13} strokeWidth={2} />
              {running === "update"
                ? t("pi.local_update_running")
                : t("pi.local_update_button")}
            </button>
          </div>
        </>
      )}

      {actionError && (
        <div className="v3-error" role="alert" aria-live="assertive">
          {actionError}
        </div>
      )}

      {results && (
        <StepResultsList
          results={results}
          successText={t(
            lastRun === "repair"
              ? "pi.local_repair_success"
              : "pi.local_update_success"
          )}
          stoppedText={t("pi.local_action_stopped")}
          t={t}
        />
      )}

      <ConfirmModal
        open={confirmAction !== null}
        title={t(
          confirmAction === "repair"
            ? "pi.local_repair_confirm_title"
            : "pi.local_update_confirm_title"
        )}
        message={t(
          confirmAction === "repair"
            ? "pi.local_repair_confirm_message"
            : "pi.local_update_confirm_message"
        )}
        confirmLabel={t(
          confirmAction === "repair"
            ? "pi.local_repair_button"
            : "pi.local_update_button"
        )}
        cancelLabel={t("common.cancel")}
        onCancel={() => setConfirmAction(null)}
        onConfirm={() => {
          const action = confirmAction;
          setConfirmAction(null);
          if (action) void runAction(action);
        }}
      />
    </article>
  );
}

export function PiView() {
  const { t } = useT();
  const [status, setStatus] = useState<PiStackStatus | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [refreshNonce, setRefreshNonce] = useState(0);

  // Install action state — separate from `loading` so the health card
  // stays visible while the sequence runs. Same shape as ClaudeView's
  // sync flow: a pending flag, a per-run result, and a refresh afterwards
  // so the rows reflect whatever the install just changed.
  // Install and update share one result list: both return the same step
  // shape, and only one can run at a time.
  const [running, setRunning] = useState<"install" | "update" | null>(null);
  const [lastRun, setLastRun] = useState<"install" | "update">("install");
  const [includeClaudeCode, setIncludeClaudeCode] = useState(false);
  const [installResults, setInstallResults] = useState<InstallStepResult[] | null>(null);
  const [installError, setInstallError] = useState<string | null>(null);
  const installing = running !== null;

  const runStack = async (kind: "install" | "update") => {
    if (!IS_TAURI || installing) return;
    setRunning(kind);
    setLastRun(kind);
    setInstallResults(null);
    setInstallError(null);
    try {
      const results =
        kind === "install"
          ? await invoke<InstallStepResult[]>("install_pi_stack", { includeClaudeCode })
          : await invoke<InstallStepResult[]>("update_pi_stack");
      setInstallResults(results);
      // Rows only reflect reality after a refresh — same reason ClaudeView
      // bumps refreshNonce once a sync/uninstall returns.
      setRefreshNonce((n) => n + 1);
    } catch (e) {
      setInstallError(friendlyErrorEn(e));
    } finally {
      setRunning(null);
    }
  };

  useEffect(() => {
    if (!IS_TAURI) {
      setLoading(false);
      return;
    }
    let cancelled = false;
    setLoading(true);
    setError(null);
    invoke<PiStackStatus>("pi_stack_status")
      .then((st) => {
        if (cancelled) return;
        setStatus(st);
        setLoading(false);
      })
      .catch((e) => {
        if (!cancelled) {
          setError(friendlyErrorEn(e));
          setLoading(false);
        }
      });
    return () => {
      cancelled = true;
    };
  }, [refreshNonce]);

  const piState: RowState = status?.pi.version ? "ok" : "missing";
  const claudeState: RowState = status?.claude_code.version ? "ok" : "missing";
  const gentlePiState: RowState = status?.gentle_pi.installed ? "ok" : "missing";
  // The pinned version is our only signal for the binary row: without it we
  // genuinely don't know whether the binary is present or absent, so this is
  // "unknown" rather than a false "missing" — distinct from every other row,
  // which the backend always resolves to a definite boolean.
  const binaryState: RowState = !status
    ? "unknown"
    : status.gentle_ai_binary.pinned_version === null
      ? "unknown"
      : status.gentle_ai_binary.present
        ? "ok"
        : "missing";
  // Same ambiguity for settings: an all-empty payload could mean "genuinely
  // unconfigured" or "read/parse failed" — the errors banner below carries
  // the real reason, so this row stays "unknown" rather than guessing.
  const hasSettings =
    !!status &&
    (status.settings.default_provider !== null ||
      status.settings.default_model !== null ||
      status.settings.tui_mode !== null ||
      status.settings.packages.length > 0);
  const settingsState: RowState = !status ? "unknown" : hasSettings ? "ok" : "unknown";

  return (
    <div className="v3-view">
      <header className="v3-view-head">
        <div>
          <h1 className="v3-greeting">{t("pi.title")}</h1>
          <p className="v3-subtitle">{t("pi.subtitle")}</p>
        </div>
        <div className="v3-view-tools">
          <button
            type="button"
            className="v3-link"
            onClick={() => setRefreshNonce((n) => n + 1)}
            disabled={loading}
          >
            <RefreshCw size={12} strokeWidth={2.4} />
            {loading ? ` ${t("common.refreshing")}` : ` ${t("common.refresh")}`}
          </button>
        </div>
      </header>

      {error && (
        <div className="v3-error" role="alert" aria-live="assertive">
          {error}
        </div>
      )}

      {loading ? (
        <article className="v3-card">
          <header className="v3-card-head">
            <h2 className="v3-card-title">{t("pi.card_title")}</h2>
          </header>
          <div className="v3-empty">{t("common.loading")}</div>
        </article>
      ) : !status ? (
        <article className="v3-card">
          <header className="v3-card-head">
            <h2 className="v3-card-title">{t("pi.card_title")}</h2>
          </header>
          <div className="v3-empty">{t("pi.unavailable")}</div>
        </article>
      ) : (
        <>
          <article className="v3-card">
            <header className="v3-card-head">
              <h2 className="v3-card-title">{t("pi.card_title")}</h2>
            </header>
            <ul className="v3-list">
              <StatusRow
                title={t("pi.row_pi_title")}
                state={piState}
                meta={t("pi.row_pi_meta", {
                  version: dash(status.pi.version),
                  path: dash(status.pi.path),
                })}
                t={t}
              />
              <StatusRow
                title={t("pi.row_claude_title")}
                state={claudeState}
                meta={t("pi.row_claude_meta", {
                  version: dash(status.claude_code.version),
                })}
                t={t}
              />
              <StatusRow
                title={t("pi.row_gentlepi_title")}
                state={gentlePiState}
                meta={t("pi.row_gentlepi_meta", {
                  version: dash(status.gentle_pi.version),
                  root: dash(status.gentle_pi.root),
                })}
                t={t}
              />
              <StatusRow
                title={t("pi.row_binary_title")}
                state={binaryState}
                meta={t("pi.row_binary_meta", {
                  version: dash(status.gentle_ai_binary.pinned_version),
                  path: dash(status.gentle_ai_binary.expected_path),
                })}
                detail={binaryState === "missing" ? t("pi.row_binary_fix") : undefined}
                t={t}
              />
              <StatusRow
                title={t("pi.row_settings_title")}
                state={settingsState}
                meta={t("pi.row_settings_meta", {
                  provider: dash(status.settings.default_provider),
                  model: dash(status.settings.default_model),
                  tui: dash(status.settings.tui_mode),
                })}
                detail={t("pi.row_settings_packages", {
                  packages:
                    status.settings.packages.length > 0
                      ? status.settings.packages.join(", ")
                      : "—",
                })}
                t={t}
              />
            </ul>
          </article>

          {/* Install action — runs the sequence odd/tasks/pi-stack-installer.md
              documents: npm install, gentle-ai install, then gentle-pi's
              postinstall (the step that actually builds the pinned binary),
              then the Claude providers with the bridge as default. Update
              keeps those providers installed, updates every Pi package and
              rebuilds the binary. Mirrors ClaudeView's sync card: primary
              button + pending state + result banner. */}
          <article className="v3-card">
            <header className="v3-card-head">
              <h2 className="v3-card-title">{t("pi.install_title")}</h2>
            </header>
            <p className="v3-subtitle">{t("pi.install_desc")}</p>
            <label className="v3-toggle-row">
              <input
                type="checkbox"
                checked={includeClaudeCode}
                disabled={installing}
                onChange={() => setIncludeClaudeCode((prev) => !prev)}
              />
              <div className="v3-toggle-body">
                <div className="v3-toggle-label">{t("pi.install_claude_label")}</div>
                <div className="v3-row-meta">{t("pi.install_claude_hint")}</div>
              </div>
            </label>
            <div className="v3-gai-sync-actions">
              <button
                type="button"
                className="v3-btn-primary"
                onClick={() => runStack("install")}
                disabled={installing}
              >
                <Download size={13} strokeWidth={2} />
                {running === "install" ? t("pi.install_running") : t("pi.install_button")}
              </button>
              <button
                type="button"
                className="v3-btn-ghost"
                onClick={() => runStack("update")}
                disabled={installing || !status.pi.version}
                title={t("pi.update_hint")}
              >
                <RefreshCw size={13} strokeWidth={2} />
                {running === "update" ? t("pi.update_running") : t("pi.update_button")}
              </button>
            </div>

            {installError && (
              <div className="v3-error" role="alert" aria-live="assertive">
                {installError}
              </div>
            )}

            {installResults && (
              <StepResultsList
                results={installResults}
                successText={t(
                  lastRun === "install" ? "pi.install_success" : "pi.update_success"
                )}
                stoppedText={t("pi.install_stopped")}
                t={t}
              />
            )}
          </article>

          {/* Per-source failures — never let a backend failure look like an
              empty state (repo convention, same as AppV3's fetchErrors). */}
          {status.errors.length > 0 && (
            <div className="v3-error" role="alert" aria-live="assertive">
              <strong>{t("pi.errors_title")}</strong>
              <ul>
                {status.errors.map((e, i) => (
                  <li key={i}>{e}</li>
                ))}
              </ul>
            </div>
          )}
        </>
      )}

      <LocalShellCard
        refreshNonce={refreshNonce}
        onStackChanged={() => setRefreshNonce((n) => n + 1)}
        t={t}
      />
    </div>
  );
}
