// システムの操作：データパスの切り替え、NAT のタイムアウト、設定ファイルからの復元、保守。
import { useEffect, useRef, useState } from "react";
import type { FormEvent } from "react";
import { ApiError, api } from "../api";
import type { ConfigHistory, FieldError } from "../api";
import { ApplyBar, Dialog, FormLoad, NumField, SelectField, useConfigFlow, useConfigForm } from "../config";
import { t } from "../ja";
import { Card, bytes, dateTime, errorText } from "../ui";

export function DatapathEdit() {
  const form = useConfigForm(["datapath"]);
  return (
    <Card title={t.sysEdit.datapath} span={6}>
      <FormLoad form={form}>
        {(c) => (
          <div className="form">
            <SelectField
              label={t.sysEdit.mode}
              value={c.datapath.mode ?? "xdp"}
              options={[
                ["xdp", t.sysEdit.modeXdp],
                ["fallback", t.sysEdit.modeFallback],
              ]}
              onChange={(v) => form.set("datapath", "mode", v as "xdp" | "fallback")}
              error={form.errorFor("datapath.mode")}
              hint={t.sysEdit.modeHint}
              disabled={form.disabled}
            />
            <ApplyBar form={form} />
          </div>
        )}
      </FormLoad>
    </Card>
  );
}

export function TimeoutsEdit() {
  const form = useConfigForm(["timeouts"]);
  const fields: ["udp" | "icmp" | "tcp_established" | "tcp_transitory" | "tcp_closed", string, number][] = [
    ["udp", t.map.tUdp, 300],
    ["icmp", t.map.tIcmp, 60],
    ["tcp_established", t.map.tTcpEst, 7440],
    ["tcp_transitory", t.map.tTcpTrans, 240],
    ["tcp_closed", t.map.tTcpClosed, 10],
  ];
  return (
    <Card title={t.sysEdit.timeouts}>
      <FormLoad form={form}>
        {(c) => (
          <div className="form">
            <p className="note">{t.sysEdit.timeoutsNote}</p>
            <div className="form-row five">
              {fields.map(([key, label, fallback]) => (
                <NumField
                  key={key}
                  label={`${label}（${t.fmt.seconds}）`}
                  value={c.timeouts[key]}
                  onChange={(v) => form.set("timeouts", key, v)}
                  error={form.errorFor(`timeouts.${key}`)}
                  hint={t.cfg.defaultValue(fallback)}
                  placeholder={String(fallback)}
                  disabled={form.disabled}
                />
              ))}
            </div>
            <ApplyBar form={form} />
          </div>
        )}
      </FormLoad>
    </Card>
  );
}

export function RestoreCard() {
  const flow = useConfigFlow();
  const input = useRef<HTMLInputElement>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [errors, setErrors] = useState<FieldError[]>([]);
  const [done, setDone] = useState<string | null>(null);

  const [chosen, setChosen] = useState<{ name: string; toml: string } | null>(null);

  // ファイルを読む。登録は、現在のパスワードを確認してから行う
  const choose = async (file: File) => {
    setBusy(true);
    setError(null);
    setErrors([]);
    setDone(null);
    try {
      if (file.size > 256 * 1024) throw new ApiError(0, "too_large", t.sysEdit.restoreTooLarge);
      setChosen({ name: file.name, toml: await file.text() });
    } catch (e) {
      setError(errorText(e));
    } finally {
      setBusy(false);
      if (input.current) input.current.value = "";
    }
  };

  const upload = async (password: string) => {
    if (!chosen) return;
    try {
      const r = await api<{ pending: boolean }>("system/restore", { method: "POST", body: { password, toml: chosen.toml } });
      setChosen(null);
      flow.bump();
      if (r.pending) flow.openApply();
      else setDone(t.sysEdit.restoreSame);
    } catch (e) {
      // パスワードの誤りは、ダイアログの中に出す。それ以外（検査のエラーなど）は、ダイアログを閉じて出す
      if (e instanceof ApiError && (e.code === "wrong_password" || e.code === "locked")) throw e;
      if (e instanceof ApiError && e.errors) setErrors(e.errors);
      setError(errorText(e));
      setChosen(null);
    }
  };

  return (
    <div className="action-row">
      <div>
        <strong>{t.system.restore}</strong>
        <p className="note">{t.sysEdit.restoreNote}</p>
        {error && (
          <div className="banner err" role="alert" style={{ margin: "6px 0 0" }}>
            {error}
            {errors.map((e, i) => (
              <div key={i} className="note">
                {e.path ? `${e.path}：` : ""}
                {e.message}
              </div>
            ))}
          </div>
        )}
        {done && <p className="note">{done}</p>}
      </div>
      <input
        ref={input}
        type="file"
        accept=".toml,text/plain"
        hidden
        onChange={(e) => {
          const file = e.target.files?.[0];
          if (file) void choose(file);
        }}
      />
      <button type="button" className="btn" disabled={busy || flow.busy} onClick={() => input.current?.click()}>
        {busy ? t.cfg.checking : t.sysEdit.restoreChoose}
      </button>
      {chosen && (
        <PasswordDialog
          title={t.system.restore}
          text={t.sysEdit.restoreConfirm(chosen.name)}
          action={t.sysEdit.restoreAction}
          onClose={() => setChosen(null)}
          run={upload}
        />
      )}
    </div>
  );
}

/** 現在のパスワードの入力を求めてから実行する操作。 */
function PasswordDialog(props: {
  title: string;
  text: string;
  action: string;
  onClose: () => void;
  run: (password: string) => Promise<void>;
  children?: React.ReactNode;
  /** ほかの入力に誤りがあるときの説明（無ければ null）。実行しようとしたときに表示する */
  invalid?: string | null;
  /** 実行しようとする前から、invalid の説明を表示する */
  showInvalid?: boolean;
}) {
  const [password, setPassword] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  // 実行のボタンは、入力が空でも押せる状態にしておく（disabled にするのは実行中だけ）。
  // 押したときに入力が足りなければ、その内容を入力欄の下に出す
  const [tried, setTried] = useState(false);
  const submit = (e: FormEvent) => {
    e.preventDefault();
    if (busy) return;
    if (password === "" || props.invalid) {
      setTried(true);
      return;
    }
    setBusy(true);
    setError(null);
    props
      .run(password)
      .catch((err) => {
        if (err instanceof ApiError && err.code === "wrong_password") setError(t.login.wrong);
        else if (err instanceof ApiError && err.code === "locked") setError(t.login.locked(err.retryAfterSecs ?? 60));
        else if (err instanceof ApiError && err.errors) setError(err.errors.map((x) => x.message).join(" "));
        else setError(errorText(err));
        setPassword("");
      })
      .finally(() => setBusy(false));
  };
  return (
    <form onSubmit={submit}>
      <Dialog
        title={props.title}
        onClose={() => !busy && props.onClose()}
        actions={
          <>
            <button type="button" className="btn" onClick={props.onClose} disabled={busy}>
              {t.cfg.cancel}
            </button>
            <button type="submit" className="btn primary" disabled={busy}>
              {props.action}
            </button>
          </>
        }
      >
        <p>{props.text}</p>
        <div className="form" style={{ marginTop: 12 }}>
          {props.children}
          {(tried || props.showInvalid) && props.invalid && (
            <span className="field-error" role="alert">
              {props.invalid}
            </span>
          )}
          <label className={tried && password === "" ? "field invalid" : "field"}>
            {t.cfg.password}
            <input
              type="password"
              autoComplete="current-password"
              autoFocus
              aria-invalid={(tried && password === "") || undefined}
              value={password}
              onChange={(e) => setPassword(e.target.value)}
            />
            {tried && password === "" && (
              <span className="field-error" role="alert">
                {t.login.required}
              </span>
            )}
          </label>
          {error && (
            <div className="banner err" role="alert" style={{ margin: 0 }}>
              {error}
            </div>
          )}
        </div>
      </Dialog>
    </form>
  );
}

export function MaintenanceRows(props: { onLoggedOut: () => void }) {
  const [dialog, setDialog] = useState<"run" | "host" | "password" | null>(null);
  const [done, setDone] = useState<string | null>(null);
  const [next, setNext] = useState("");
  const [again, setAgain] = useState("");
  const close = () => {
    setDialog(null);
    setNext("");
    setAgain("");
  };
  const restart = (target: "run" | "host") => (password: string) =>
    api("system/restart", { method: "POST", body: { target, password } }).then(() => {
      setDone(target === "run" ? t.sysEdit.restartRunDone : t.sysEdit.rebootDone);
      close();
    });
  return (
    <>
      {done && (
        <div className="banner info" role="status">
          {done}
        </div>
      )}
      <div className="action-row">
        <div>
          <strong>{t.system.passwordChange}</strong>
          <p className="note">{t.sysEdit.passwordNote}</p>
        </div>
        <button type="button" className="btn" onClick={() => setDialog("password")}>
          {t.sysEdit.change}
        </button>
      </div>
      <div className="action-row">
        <div>
          <strong>{t.sysEdit.restartRun}</strong>
          <p className="note">{t.sysEdit.restartRunNote}</p>
        </div>
        <button type="button" className="btn" onClick={() => setDialog("run")}>
          {t.sysEdit.restartAction}
        </button>
      </div>
      <div className="action-row">
        <div>
          <strong>{t.sysEdit.reboot}</strong>
          <p className="note">{t.sysEdit.rebootNote}</p>
        </div>
        <button type="button" className="btn" onClick={() => setDialog("host")}>
          {t.sysEdit.rebootAction}
        </button>
      </div>
      {dialog === "run" && (
        <PasswordDialog title={t.sysEdit.restartRun} text={t.sysEdit.restartRunConfirm} action={t.sysEdit.restartAction} onClose={close} run={restart("run")} />
      )}
      {dialog === "host" && (
        <PasswordDialog title={t.sysEdit.reboot} text={t.sysEdit.rebootConfirm} action={t.sysEdit.rebootAction} onClose={close} run={restart("host")} />
      )}
      {dialog === "password" && (
        <PasswordDialog
          title={t.system.passwordChange}
          text={t.sysEdit.passwordConfirm}
          action={t.sysEdit.change}
          onClose={close}
          invalid={next.length < 10 ? t.sysEdit.passwordTooShort : next !== again ? t.sysEdit.passwordMismatch : null}
          showInvalid={again !== "" && next !== again}
          run={(current) =>
            api("system/password", { method: "POST", body: { current, new: next } }).then(() => {
              close();
              props.onLoggedOut();
            })
          }
        >
          <label className="field">
            {t.sysEdit.newPassword}
            <input type="password" autoComplete="new-password" value={next} onChange={(e) => setNext(e.target.value)} />
          </label>
          <label className="field">
            {t.sysEdit.newPasswordAgain}
            <input type="password" autoComplete="new-password" value={again} onChange={(e) => setAgain(e.target.value)} />
          </label>
        </PasswordDialog>
      )}
    </>
  );
}

export function HistoryCard() {
  const flow = useConfigFlow();
  const [data, setData] = useState<ConfigHistory | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    api<ConfigHistory>("config/history")
      .then((d) => {
        setData(d);
        setError(null);
      })
      .catch((e) => setError(errorText(e)));
  }, [flow.epoch]);

  const [chosen, setChosen] = useState<number | null>(null);

  const restore = async (password: string) => {
    if (chosen === null) return;
    setError(null);
    try {
      const r = await api<{ pending: boolean }>("config/history/restore", { method: "POST", body: { n: chosen, password } });
      setChosen(null);
      flow.bump();
      if (r.pending) flow.openApply();
      else setError(t.sysEdit.restoreSame);
    } catch (e) {
      if (e instanceof ApiError && (e.code === "wrong_password" || e.code === "locked")) throw e;
      setError(errorText(e));
      setChosen(null);
    }
  };

  return (
    <Card title={t.cfg.history} span={6} flush>
      {chosen !== null && (
        <PasswordDialog
          title={t.cfg.historyRestore}
          text={t.sysEdit.historyConfirm(chosen)}
          action={t.cfg.historyRestore}
          onClose={() => setChosen(null)}
          run={restore}
        />
      )}
      <p className="note" style={{ padding: "10px 14px 0" }}>
        {t.cfg.historyNote}
      </p>
      {error && (
        <div className="banner err" role="alert" style={{ margin: 12 }}>
          {error}
        </div>
      )}
      <div className="table-wrap">
        <table>
          <thead>
            <tr>
              <th>#</th>
              <th>{t.cfg.historyTime}</th>
              <th>{t.cfg.historySize}</th>
              <th />
            </tr>
          </thead>
          <tbody>
            {(data?.history ?? []).map((h) => (
              <tr key={h.n}>
                <td className="mono">{h.n}</td>
                <td>{dateTime(h.time * 1000)}</td>
                <td>{bytes(h.bytes)}</td>
                <td className="num">
                  <button type="button" className="btn" disabled={flow.busy} onClick={() => setChosen(h.n)}>
                    {t.cfg.historyRestore}
                  </button>
                </td>
              </tr>
            ))}
            {data && data.history.length === 0 && (
              <tr>
                <td colSpan={4} className="muted">
                  {t.cfg.historyNone}
                </td>
              </tr>
            )}
          </tbody>
        </table>
      </div>
    </Card>
  );
}
