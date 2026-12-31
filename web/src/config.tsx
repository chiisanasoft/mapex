// 設定の変更：保留 → 差分の確認 → 適用 → 確定（または、元に戻す）。
//
// - 各画面の編集欄は useConfigForm で作る。画面の最下部の ApplyBar の「変更を適用」で、変更を保留として登録し、
//   差分と影響の確認のダイアログを開く
// - ConfigFlow（画面の上部）：保留中の変更、確認時間の残り、時間切れで元に戻った結果を表示する
// - 適用の後、接続が切れても、状態は SSE と定期的な読み込みで取り直す。確認時間のうちに「確定」を送る
import { createContext, useCallback, useContext, useEffect, useMemo, useRef, useState } from "react";
import type { ReactNode } from "react";
import { ApiError, api } from "./api";
import type {
  ConfigChange,
  ConfigDoc,
  ConfigListSection,
  ConfigPending,
  ConfigSection,
  ConfigTableSection,
  ConfigStatus,
  EditableConfig,
  FieldError,
} from "./api";
import { t } from "./ja";
import { errorText, useLive } from "./ui";

// ---- 全体の状態 ------------------------------------------------------------

interface FlowContext {
  /** 設定（正本・保留）が変わるたびに増える。編集欄は、これが変わったら読み直す */
  epoch: number;
  bump: () => void;
  /** 差分と影響の確認のダイアログを開く */
  openApply: () => void;
  /** 確認待ちのあいだは、編集と適用を止める */
  busy: boolean;
}

const Flow = createContext<FlowContext>({ epoch: 0, bump: () => undefined, openApply: () => undefined, busy: false });

export function useConfigFlow(): FlowContext {
  return useContext(Flow);
}

const DISMISSED_KEY = "mapex-config-last-dismissed";

export function Dialog(props: { title: string; onClose: () => void; children: ReactNode; actions: ReactNode }) {
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") props.onClose();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [props]);
  return (
    <div className="dialog-back" onClick={props.onClose}>
      <div className="dialog" role="dialog" aria-modal="true" aria-label={props.title} onClick={(e) => e.stopPropagation()}>
        <h2>{props.title}</h2>
        <div className="dialog-body">{props.children}</div>
        <div className="dialog-actions">{props.actions}</div>
      </div>
    </div>
  );
}

function changeValue(v: string | null) {
  return v === null || v === "" ? <span className="muted">{t.cfg.unset}</span> : <span className="mono wrap-any">{v}</span>;
}

function Changes(props: { changes: ConfigChange[] }) {
  if (props.changes.length === 0) return <p className="muted">{t.cfg.noChanges}</p>;
  return (
    <div className="table-wrap">
      <table>
        <thead>
          <tr>
            <th>{t.cfg.colItem}</th>
            <th>{t.cfg.colOld}</th>
            <th>{t.cfg.colNew}</th>
          </tr>
        </thead>
        <tbody>
          {props.changes.map((c, i) => (
            <tr key={i}>
              <td className="mono">
                {c.section}.{c.key}
              </td>
              <td>{changeValue(c.old)}</td>
              <td>{changeValue(c.new)}</td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

const TIMEOUT_CHOICES = [60, 120, 180, 300];

function Impact(props: { pending: ConfigPending; timeout: number; onTimeout: (secs: number) => void; disabled: boolean }) {
  const impact = props.pending.impact ?? {};
  const urls = props.pending.new_urls ?? [];
  const items: ReactNode[] = [];
  if (impact.link_down) items.push(t.cfg.impactLinkDown);
  if (impact.nat_reset) items.push(t.cfg.impactNatReset);
  if (impact.lan_address_change || urls.length > 0) {
    items.push(
      <>
        {t.cfg.impactLanAddress}
        {urls.map((u) => (
          <div key={u} className="mono wrap-any">
            {u}
          </div>
        ))}
      </>,
    );
  }
  if (impact.reload && impact.reload.length > 0) {
    items.push(
      <>
        {t.cfg.impactReload}
        <span className="mono"> {impact.reload.map((u) => t.cfg.unitLabels[u] ?? u).join(", ")}</span>
        <div>{t.cfg.impactReloadNote}</div>
      </>,
    );
  }
  if (impact.restart && impact.restart.length > 0) {
    items.push(
      <>
        {t.cfg.impactRestart}
        <span className="mono"> {impact.restart.map((u) => t.cfg.unitLabels[u] ?? u).join(", ")}</span>
      </>,
    );
  }
  return (
    <>
      {items.length > 0 ? (
        <ul className="plain impact">
          {items.map((item, i) => (
            <li key={i}>{item}</li>
          ))}
        </ul>
      ) : (
        <p className="muted">{t.cfg.impactNone}</p>
      )}
      <label className="field" style={{ marginTop: 12, maxWidth: 260 }}>
        {t.cfg.timeoutLabel}
        <select value={props.timeout} disabled={props.disabled} onChange={(e) => props.onTimeout(Number(e.target.value))}>
          {TIMEOUT_CHOICES.filter(
            (secs) => secs >= (props.pending.timeout_min_secs ?? 60) && secs <= (props.pending.timeout_max_secs ?? 300),
          ).map((secs) => (
            <option key={secs} value={secs}>
              {t.cfg.timeoutChoice(secs)}
            </option>
          ))}
        </select>
      </label>
      <p className="note">{t.cfg.confirmNote(props.timeout)}</p>
      {impact.restart?.includes("mapex-console") && <p className="note">{t.cfg.consoleRestartNote}</p>}
    </>
  );
}

function ApplyDialog(props: { onClose: () => void; onApplied: (status: ConfigStatus) => void; onChanged: () => void }) {
  const [pending, setPending] = useState<ConfigPending | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [fieldErrors, setFieldErrors] = useState<FieldError[]>([]);
  const [busy, setBusy] = useState(false);
  const [timeout, setTimeoutSecs] = useState(60);
  const [password, setPassword] = useState("");
  const [missing, setMissing] = useState(false);

  useEffect(() => {
    api<ConfigPending>("config/pending")
      .then((p) => {
        setPending(p);
        setTimeoutSecs(p.default_timeout_secs ?? 60);
      })
      .catch((e) => setError(errorText(e)));
  }, []);

  const apply = () => {
    if (!pending) return;
    // 適用のボタンは、パスワードが空でも押せる状態にしておき、押したときに必須であることを出す
    if (pending.password_required === true && password === "") {
      setMissing(true);
      return;
    }
    setBusy(true);
    setError(null);
    const body = { version: pending.version, timeout_secs: timeout, ...(pending.password_required ? { password } : {}) };
    api<ConfigStatus>("config/apply", { method: "POST", body })
      .then(props.onApplied)
      .catch((e) => {
        setPassword("");
        // 適用の途中で接続が切れた場合（リンクが落ちる、管理画面が起動し直す）は、状態の読み直しに任せる
        if (e instanceof ApiError && e.code === "network") {
          props.onApplied({ state: "unknown", remaining_secs: null, last: null, pending: false, error: null, new_urls: pending.new_urls });
          return;
        }
        if (e instanceof ApiError && e.errors) setFieldErrors(e.errors);
        if (e instanceof ApiError && e.code === "wrong_password") setError(t.login.wrong);
        else if (e instanceof ApiError && e.code === "locked") setError(t.login.locked(e.retryAfterSecs ?? 60));
        else setError(errorText(e));
        setBusy(false);
      });
  };

  const discard = () => {
    setBusy(true);
    api("config/pending", { method: "DELETE" })
      .catch(() => undefined)
      .finally(() => {
        props.onChanged();
        props.onClose();
      });
  };

  return (
    <Dialog
      title={t.cfg.dialogTitle}
      onClose={() => !busy && props.onClose()}
      actions={
        <>
          <button type="button" className="btn" onClick={props.onClose} disabled={busy}>
            {t.cfg.later}
          </button>
          <button type="button" className="btn" onClick={discard} disabled={busy || !pending?.pending}>
            {t.cfg.discard}
          </button>
          <button type="button" className="btn primary" onClick={apply} disabled={busy || !pending?.pending}>
            {busy ? t.cfg.applying : t.cfg.apply}
          </button>
        </>
      }
    >
      {error && (
        <div className="banner err" role="alert">
          {error}
          {fieldErrors.map((e, i) => (
            <div key={i} className="note">
              {e.path ? `${e.path}：` : ""}
              {e.message}
            </div>
          ))}
        </div>
      )}
      {!pending && !error && <p className="muted">{t.common.loading}</p>}
      {pending && !pending.pending && <p className="muted">{t.cfg.noPending}</p>}
      {pending?.pending && (
        <>
          {pending.source === "restore" && <p className="note">{t.cfg.sourceRestore}</p>}
          {pending.source === "history" && <p className="note">{t.cfg.sourceHistory}</p>}
          {pending.source === "rolled_back" && <p className="note">{t.cfg.sourceRolledBack}</p>}
          <h3>{t.cfg.changes}</h3>
          <Changes changes={pending.changes ?? []} />
          {(pending.warnings ?? []).map((w, i) => (
            <p key={i} className="note">
              {t.cfg.warning}：{w}
            </p>
          ))}
          <h3>{t.cfg.impact}</h3>
          <Impact pending={pending} timeout={timeout} onTimeout={setTimeoutSecs} disabled={busy} />
          {pending.password_required && (
            <div className="form" style={{ marginTop: 12 }}>
              <p className="note">{t.cfg.passwordForRestore}</p>
              <label className={missing ? "field invalid" : "field"}>
                {t.cfg.password}
                <input
                  type="password"
                  autoComplete="current-password"
                  aria-invalid={missing || undefined}
                  value={password}
                  disabled={busy}
                  onChange={(e) => {
                    setPassword(e.target.value);
                    setMissing(false);
                  }}
                />
                {missing && (
                  <span className="field-error" role="alert">
                    {t.login.required}
                  </span>
                )}
              </label>
            </div>
          )}
        </>
      )}
    </Dialog>
  );
}

/** 画面の上部の表示（保留・確認待ち・結果）と、適用のダイアログ。children に、画面の本体を渡す。 */
export function ConfigFlow(props: { children: ReactNode }) {
  const { live, connected } = useLive();
  const [status, setStatus] = useState<ConfigStatus | null>(null);
  const [epoch, setEpoch] = useState(0);
  const [dialog, setDialog] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [newUrls, setNewUrls] = useState<string[]>([]);
  const [dismissed, setDismissed] = useState(() => Number(localStorage.getItem(DISMISSED_KEY) ?? 0));
  const awaiting = useRef(false);
  const [askRollback, setAskRollback] = useState(false);

  const refresh = useCallback(() => {
    api<ConfigStatus>("config/status", { background: true })
      .then((s) => {
        setStatus(s);
        if (s.state !== "unknown") awaiting.current = s.state === "pending_confirm" || s.state === "applying";
      })
      .catch(() => undefined);
  }, []);

  const bump = useCallback(() => {
    setEpoch((n) => n + 1);
    refresh();
  }, [refresh]);

  // 状態は SSE で届く。届かないあいだ（接続が切れている、適用の直後）は、2 秒ごとに読みに行く
  useEffect(() => {
    refresh();
    const id = window.setInterval(() => {
      if (awaiting.current || !connected) refresh();
    }, 2000);
    return () => window.clearInterval(id);
  }, [refresh, connected]);

  const liveConfig = live?.config;
  const state = (connected ? liveConfig?.state : undefined) ?? status?.state ?? "unknown";
  const remaining = (connected ? liveConfig?.remaining_secs : undefined) ?? status?.remaining_secs ?? null;
  const pending = (connected ? liveConfig?.pending : undefined) ?? status?.pending ?? false;
  const last = (connected ? liveConfig?.last : undefined) ?? status?.last ?? null;

  // 確認待ちが終わったら（確定・時間切れ）、編集欄を読み直す
  const prevState = useRef(state);
  useEffect(() => {
    if (prevState.current !== state && state === "idle") {
      awaiting.current = false;
      setNewUrls([]);
      setEpoch((n) => n + 1);
    }
    if (state === "pending_confirm" || state === "applying") awaiting.current = true;
    prevState.current = state;
  }, [state]);

  const finish = (action: "confirm" | "rollback") => {
    setAskRollback(false);
    setBusy(true);
    setError(null);
    api<ConfigStatus>(`config/${action}`, { method: "POST" })
      .then((s) => {
        setStatus(s);
        bump();
      })
      .catch((e) => setError(errorText(e)))
      .finally(() => setBusy(false));
  };

  const context = useMemo(
    () => ({ epoch, bump, openApply: () => setDialog(true), busy: state === "pending_confirm" || state === "interrupted" || awaiting.current }),
    [epoch, bump, state],
  );

  const lastAt = last?.at_unix ?? 0;
  const showLast = last !== null && last.result !== "confirmed" && lastAt > dismissed && state === "idle";

  return (
    <Flow.Provider value={context}>
      {askRollback && (
        <Dialog
          title={t.cfg.rollbackTitle}
          onClose={() => setAskRollback(false)}
          actions={
            <>
              <button type="button" className="btn" onClick={() => setAskRollback(false)}>
                {t.cfg.cancel}
              </button>
              <button type="button" className="btn primary" onClick={() => finish("rollback")}>
                {t.cfg.rollback}
              </button>
            </>
          }
        >
          <p>{t.cfg.rollbackText}</p>
          {(liveConfig?.link_down ?? status?.link_down) !== false && <p className="note">{t.cfg.rollbackLinkDown}</p>}
        </Dialog>
      )}
      {error && (
        <div className="banner err" role="alert">
          {error}
        </div>
      )}
      {state === "pending_confirm" && (
        <div className="banner warn confirm-bar" role="alert">
          <div>
            <strong>{t.cfg.confirmTitle(remaining)}</strong>
            <div>{t.cfg.confirmText}</div>
            {newUrls.length > 0 && (
              <div>
                {t.cfg.newUrl}
                {newUrls.map((u) => (
                  <a key={u} className="mono" href={u} style={{ marginLeft: 6 }}>
                    {u}
                  </a>
                ))}
              </div>
            )}
          </div>
          <div className="row">
            <button type="button" className="btn primary" onClick={() => finish("confirm")} disabled={busy}>
              {t.cfg.confirm}
            </button>
            <button type="button" className="btn" onClick={() => setAskRollback(true)} disabled={busy}>
              {t.cfg.rollback}
            </button>
          </div>
        </div>
      )}
      {state === "interrupted" && (
        <div className="banner err confirm-bar" role="alert">
          <div>
            <strong>{t.cfg.interruptedTitle}</strong>
            <div>{t.cfg.interruptedText}</div>
          </div>
          <button type="button" className="btn primary" onClick={() => setAskRollback(true)} disabled={busy}>
            {t.cfg.rollback}
          </button>
        </div>
      )}
      {state !== "pending_confirm" && state !== "interrupted" && awaiting.current && (
        <div className="banner warn" role="status">
          {t.cfg.waiting}
          {newUrls.length > 0 && (
            <div>
              {t.cfg.newUrl}
              {newUrls.map((u) => (
                <a key={u} className="mono" href={u} style={{ marginLeft: 6 }}>
                  {u}
                </a>
              ))}
            </div>
          )}
        </div>
      )}
      {showLast && last && (
        <div className="banner warn confirm-bar" role="alert">
          <div>
            <strong>{last.result === "failed" ? t.cfg.lastFailed : t.cfg.lastRolledBack}</strong>
            <div>
              {last.reason === "timeout"
                ? t.cfg.reasonTimeout
                : last.reason === "manual"
                  ? t.cfg.reasonManual
                  : last.reason === "boot"
                    ? t.cfg.reasonBoot
                    : t.cfg.reasonFailed}
              {last.message ? `（${last.message}）` : ""}
            </div>
          </div>
          <button
            type="button"
            className="btn"
            onClick={() => {
              localStorage.setItem(DISMISSED_KEY, String(lastAt));
              setDismissed(lastAt);
            }}
          >
            {t.cfg.dismiss}
          </button>
        </div>
      )}
      {pending && state === "idle" && !awaiting.current && (
        <div className="banner info confirm-bar">
          <div>{t.cfg.pendingExists}</div>
          <button type="button" className="btn" onClick={() => setDialog(true)}>
            {t.cfg.review}
          </button>
        </div>
      )}
      {props.children}
      {dialog && (
        <ApplyDialog
          onClose={() => setDialog(false)}
          onChanged={bump}
          onApplied={(s) => {
            setDialog(false);
            awaiting.current = true;
            setNewUrls(s.new_urls ?? []);
            setStatus(s);
            setEpoch((n) => n + 1);
          }}
        />
      )}
    </Flow.Provider>
  );
}

// ---- 編集欄 ----------------------------------------------------------------

type Draft = Partial<EditableConfig>;

export interface ConfigForm {
  /** 編集中の値（読み込み前は null） */
  draft: EditableConfig | null;
  loadError: string | null;
  dirty: boolean;
  saving: boolean;
  /** 全体にかかるエラー */
  error: string | null;
  errorFor: (path: string) => string | undefined;
  /** path で始まる場所のエラー（表の配列の、行ごとの表示用） */
  errorsUnder: (prefix: string) => FieldError[];
  set: <S extends ConfigTableSection, K extends keyof EditableConfig[S]>(section: S, key: K, value: EditableConfig[S][K]) => void;
  /** 表の配列（一覧の全体）を置き換える */
  setList: <S extends ConfigListSection>(section: S, rows: EditableConfig[S]) => void;
  reset: () => void;
  /** 変更を保留として登録し、確認のダイアログを開く */
  submit: () => void;
  disabled: boolean;
}

/** `sections` に挙げた節を編集する。 */
export function useConfigForm(sections: ConfigSection[]): ConfigForm {
  const flow = useConfigFlow();
  const [doc, setDoc] = useState<ConfigDoc | null>(null);
  const [draft, setDraft] = useState<EditableConfig | null>(null);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [errors, setErrors] = useState<FieldError[]>([]);
  const [saving, setSaving] = useState(false);
  const key = sections.join(",");

  useEffect(() => {
    api<ConfigDoc>("config")
      .then((d) => {
        setDoc(d);
        setDraft(structuredClone(d.config));
        setLoadError(null);
        setError(null);
        setErrors([]);
      })
      .catch((e) => setLoadError(errorText(e)));
  }, [flow.epoch]);

  const patch = useMemo(() => {
    if (!doc || !draft) return null;
    const out: Record<string, Record<string, unknown> | unknown[]> = {};
    for (const section of key.split(",") as ConfigSection[]) {
      if (Array.isArray(draft[section])) {
        // 表の配列は、変わっていれば一覧の全体を送る
        if (JSON.stringify(doc.config[section]) !== JSON.stringify(draft[section])) out[section] = draft[section] as unknown[];
        continue;
      }
      const before = doc.config[section] as Record<string, unknown>;
      const after = draft[section] as Record<string, unknown>;
      for (const k of Object.keys(after)) {
        if (k.endsWith("_set")) continue;
        if (JSON.stringify(before[k] ?? null) !== JSON.stringify(after[k] ?? null)) {
          ((out[section] ??= {}) as Record<string, unknown>)[k] = after[k] ?? null;
        }
      }
    }
    return Object.keys(out).length > 0 ? (out as Draft) : null;
  }, [doc, draft, key]);

  const set: ConfigForm["set"] = (section, k, value) => {
    setDraft((d) => (d ? { ...d, [section]: { ...d[section], [k]: value } } : d));
  };

  const setList: ConfigForm["setList"] = (section, rows) => {
    setDraft((d) => (d ? { ...d, [section]: rows } : d));
  };

  const submit = () => {
    if (!doc || !patch) return;
    setSaving(true);
    setError(null);
    setErrors([]);
    api<{ pending: boolean }>("config", { method: "PUT", body: { version: doc.version, config: patch } })
      .then((r) => {
        flow.bump();
        if (r.pending) flow.openApply();
      })
      .catch((e) => {
        if (e instanceof ApiError && e.errors) {
          setErrors(e.errors);
          const whole = e.errors.filter((x) => !x.path).map((x) => x.message);
          setError([e.message, ...whole].join(" "));
        } else if (e instanceof ApiError && e.code === "conflict") {
          setError(t.cfg.conflict);
        } else {
          setError(errorText(e));
        }
      })
      .finally(() => setSaving(false));
  };

  return {
    draft,
    loadError,
    dirty: patch !== null,
    saving,
    error,
    errorFor: (path) => errors.find((e) => e.path === path || e.path?.startsWith(`${path}[`))?.message,
    errorsUnder: (prefix) => errors.filter((e) => e.path?.startsWith(prefix)),
    set,
    setList,
    reset: () => doc && setDraft(structuredClone(doc.config)),
    submit,
    disabled: flow.busy || saving,
  };
}

/** 画面の最下部の「変更の有無」と「変更を適用」。 */
export function ApplyBar(props: { form: ConfigForm }) {
  const { form } = props;
  return (
    <div className="apply-bar">
      {form.error && (
        <div className="banner err" role="alert" style={{ margin: 0, flexBasis: "100%" }}>
          {form.error}
        </div>
      )}
      <span className={form.dirty ? "status warn" : "status off"}>
        <span className="dot" aria-hidden="true" />
        {form.dirty ? t.cfg.dirty : t.cfg.clean}
      </span>
      <span className="grow" />
      <button type="button" className="btn" onClick={form.reset} disabled={!form.dirty || form.disabled}>
        {t.cfg.reset}
      </button>
      <button type="button" className="btn primary" onClick={form.submit} disabled={!form.dirty || form.disabled}>
        {form.saving ? t.cfg.checking : t.cfg.applyChanges}
      </button>
    </div>
  );
}

function FieldWrap(props: { label: string; error?: string; hint?: string; children: ReactNode }) {
  return (
    <label className={`field${props.error ? " invalid" : ""}`}>
      {props.label}
      {props.children}
      {props.hint && !props.error && <span className="hint">{props.hint}</span>}
      {props.error && (
        <span className="field-error" role="alert">
          {props.error}
        </span>
      )}
    </label>
  );
}

export function TextField(props: {
  label: string;
  value: string | null;
  onChange: (v: string | null) => void;
  error?: string;
  hint?: string;
  placeholder?: string;
  disabled?: boolean;
  secret?: boolean;
}) {
  return (
    <FieldWrap label={props.label} error={props.error} hint={props.hint}>
      <input
        type={props.secret ? "password" : "text"}
        className="mono"
        autoComplete={props.secret ? "new-password" : "off"}
        spellCheck={false}
        value={props.value ?? ""}
        placeholder={props.placeholder}
        disabled={props.disabled}
        aria-invalid={props.error ? true : undefined}
        onChange={(e) => props.onChange(e.target.value === "" ? null : e.target.value)}
      />
    </FieldWrap>
  );
}

export function NumField(props: {
  label: string;
  value: number | null;
  onChange: (v: number | null) => void;
  error?: string;
  hint?: string;
  placeholder?: string;
  disabled?: boolean;
}) {
  return (
    <FieldWrap label={props.label} error={props.error} hint={props.hint}>
      <input
        type="text"
        inputMode="numeric"
        className="mono"
        value={props.value ?? ""}
        placeholder={props.placeholder}
        disabled={props.disabled}
        aria-invalid={props.error ? true : undefined}
        onChange={(e) => {
          const digits = e.target.value.replace(/[^0-9]/g, "").slice(0, 10);
          props.onChange(digits === "" ? null : Number(digits));
        }}
      />
    </FieldWrap>
  );
}

/** 1 行に 1 つ（または、カンマ区切り）の一覧。 */
export function ListField(props: {
  label: string;
  value: string[] | null;
  onChange: (v: string[] | null) => void;
  error?: string;
  hint?: string;
  placeholder?: string;
  disabled?: boolean;
}) {
  const [text, setText] = useState((props.value ?? []).join(", "));
  const joined = (props.value ?? []).join(", ");
  const parse = (s: string) => s.split(/[\s,]+/).filter((x) => x !== "");
  // 外から値が変わったとき（読み直し・元に戻す）だけ、入力欄を置き換える
  useEffect(() => {
    setText((current) => (parse(current).join(", ") === joined ? current : joined));
  }, [joined]);
  return (
    <FieldWrap label={props.label} error={props.error} hint={props.hint ?? t.cfg.listHint}>
      <input
        type="text"
        className="mono"
        spellCheck={false}
        value={text}
        placeholder={props.placeholder}
        disabled={props.disabled}
        aria-invalid={props.error ? true : undefined}
        onChange={(e) => {
          setText(e.target.value);
          const items = parse(e.target.value);
          props.onChange(items.length > 0 ? items : null);
        }}
      />
    </FieldWrap>
  );
}

/** 有効・無効。null（書かれていない）は、既定値（fallback）として表示する。 */
export function Toggle(props: {
  label: string;
  value: boolean | null;
  fallback?: boolean;
  onChange: (v: boolean) => void;
  error?: string;
  disabled?: boolean;
}) {
  return (
    <label className="check toggle">
      <input
        type="checkbox"
        checked={props.value ?? props.fallback ?? false}
        disabled={props.disabled}
        onChange={(e) => props.onChange(e.target.checked)}
      />
      {props.label}
      {props.error && (
        <span className="field-error" role="alert">
          {props.error}
        </span>
      )}
    </label>
  );
}

export function SelectField(props: {
  label: string;
  value: string | null;
  options: [string, string][];
  onChange: (v: string) => void;
  error?: string;
  hint?: string;
  disabled?: boolean;
}) {
  return (
    <FieldWrap label={props.label} error={props.error} hint={props.hint}>
      <select value={props.value ?? props.options[0][0]} disabled={props.disabled} onChange={(e) => props.onChange(e.target.value)}>
        {props.options.map(([value, label]) => (
          <option key={value} value={value}>
            {label}
          </option>
        ))}
      </select>
    </FieldWrap>
  );
}

/** 編集欄の読み込みの表示。 */
export function FormLoad(props: { form: ConfigForm; children: (draft: EditableConfig) => ReactNode }) {
  if (props.form.loadError) {
    return (
      <div className="banner err" role="alert">
        {t.cfg.loadError}：{props.form.loadError}
      </div>
    );
  }
  if (!props.form.draft) return <p className="muted">{t.common.loading}</p>;
  return <>{props.children(props.form.draft)}</>;
}
