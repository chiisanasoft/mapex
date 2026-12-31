// 共通のコンポーネント、表示用の変換、データの取得。
import { createContext, useCallback, useContext, useEffect, useRef, useState } from "react";
import type { ReactNode } from "react";
import { ApiError, api } from "./api";
import type { LinkState, Live } from "./api";
import { t } from "./ja";

// ---- 表示用の変換 ----------------------------------------------------------

const nf = new Intl.NumberFormat("ja-JP");

export function num(n: number | null | undefined): string {
  return n === null || n === undefined ? "—" : nf.format(n);
}

export function bps(v: number | null | undefined): string {
  if (v === null || v === undefined) return "—";
  const units = ["bps", "kbps", "Mbps", "Gbps"];
  let i = 0;
  let x = v;
  while (x >= 1000 && i < units.length - 1) {
    x /= 1000;
    i += 1;
  }
  return `${x >= 100 || i === 0 ? x.toFixed(0) : x.toFixed(1)} ${units[i]}`;
}

export function bytes(v: number | null | undefined): string {
  if (v === null || v === undefined) return "—";
  const units = ["B", "KiB", "MiB", "GiB", "TiB"];
  let i = 0;
  let x = v;
  while (x >= 1024 && i < units.length - 1) {
    x /= 1024;
    i += 1;
  }
  return `${i === 0 ? x.toFixed(0) : x.toFixed(1)} ${units[i]}`;
}

export function duration(secs: number | null | undefined): string {
  if (secs === null || secs === undefined) return "—";
  const s = Math.max(0, Math.floor(secs));
  const d = Math.floor(s / 86400);
  const h = Math.floor((s % 86400) / 3600);
  const m = Math.floor((s % 3600) / 60);
  if (d > 0) return `${d} ${t.fmt.days} ${h} ${t.fmt.hours}`;
  if (h > 0) return `${h} ${t.fmt.hours} ${m} ${t.fmt.minutes}`;
  if (m > 0) return `${m} ${t.fmt.minutes} ${s % 60} ${t.fmt.seconds}`;
  return `${s} ${t.fmt.seconds}`;
}

export function dateTime(ms: number | null | undefined): string {
  if (ms === null || ms === undefined) return "—";
  const d = new Date(ms);
  const p = (n: number) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())} ${p(d.getHours())}:${p(d.getMinutes())}:${p(d.getSeconds())}`;
}

export function errorText(e: unknown): string {
  if (e instanceof ApiError) {
    if (e.code === "network") return t.errors.network;
    return e.message || t.errors.generic;
  }
  return t.errors.generic;
}

// ---- データの取得 ----------------------------------------------------------

export interface Loaded<T> {
  data: T | null;
  error: string | null;
  loading: boolean;
  reload: () => void;
}

/** API を読む。intervalMs を指定すると、画面が表示されているあいだ定期的に読み直す。 */
export function useApi<T>(path: string, intervalMs?: number): Loaded<T> {
  const [data, setData] = useState<T | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(true);
  const seq = useRef(0);

  const load = useCallback(
    (background: boolean) => {
      const mine = ++seq.current;
      api<T>(path, { background })
        .then((d) => {
          if (mine !== seq.current) return;
          setData(d);
          setError(null);
        })
        .catch((e) => {
          if (mine !== seq.current) return;
          setError(errorText(e));
        })
        .finally(() => {
          if (mine === seq.current) setLoading(false);
        });
    },
    [path],
  );

  useEffect(() => {
    setLoading(true);
    setData(null);
    load(false);
    if (!intervalMs) return;
    const id = window.setInterval(() => {
      if (!document.hidden) load(true);
    }, intervalMs);
    return () => window.clearInterval(id);
  }, [load, intervalMs]);

  return { data, error, loading, reload: () => load(false) };
}

// ---- SSE（1 秒ごとの状態） -------------------------------------------------

export interface LiveState {
  live: Live | null;
  connected: boolean;
}

export const LiveContext = createContext<LiveState>({ live: null, connected: false });

export function useLive(): LiveState {
  return useContext(LiveContext);
}

export function useLiveSource(onUnauthenticated: () => void): LiveState {
  const [state, setState] = useState<LiveState>({ live: null, connected: false });
  useEffect(() => {
    const source = new EventSource("/api/v1/events");
    source.addEventListener("live", (e) => {
      try {
        setState({ live: JSON.parse((e as MessageEvent).data) as Live, connected: true });
      } catch {
        // 読めないデータは無視する
      }
    });
    source.onerror = () => {
      setState((s) => ({ ...s, connected: false }));
      // セッションが切れた場合は、ログインの画面へ戻す（EventSource は 401 を区別できない）
      api("session", { background: true })
        .then((s) => {
          if (!(s as { authenticated: boolean }).authenticated) onUnauthenticated();
        })
        .catch(() => undefined);
    };
    return () => source.close();
  }, [onUnauthenticated]);
  return state;
}

// ---- コンポーネント --------------------------------------------------------

export function Page(props: { title: string; lead?: string; actions?: ReactNode; children: ReactNode }) {
  return (
    <>
      <div className="page-head">
        <div>
          <h1>{props.title}</h1>
          {props.lead && <p>{props.lead}</p>}
        </div>
        {props.actions && <div className="row">{props.actions}</div>}
      </div>
      {props.children}
    </>
  );
}

export function Card(props: {
  title?: string;
  span?: 3 | 4 | 5 | 6 | 7 | 8 | 12;
  actions?: ReactNode;
  flush?: boolean;
  children: ReactNode;
}) {
  return (
    <section className={`card c${props.span ?? 12}`}>
      {(props.title || props.actions) && (
        <div className="card-head">
          <h2>{props.title}</h2>
          {props.actions}
        </div>
      )}
      <div className={`card-body${props.flush ? " flush" : ""}`}>{props.children}</div>
    </section>
  );
}

export type Tone = "ok" | "warn" | "err" | "off";

export const stateTone: Record<LinkState, Tone> = {
  xdp: "ok",
  fallback: "ok",
  reserved_only: "warn",
  backup: "warn",
  no_prefix: "err",
  down: "err",
};

export function StatusText(props: { tone: Tone; children: ReactNode }) {
  return (
    <span className={`status ${props.tone}`}>
      <span className="dot" aria-hidden="true" />
      {props.children}
    </span>
  );
}

export function KV(props: { rows: [string, ReactNode][] }) {
  return (
    <dl className="kv">
      {props.rows.map(([k, v]) => (
        <Row key={k} k={k} v={v} />
      ))}
    </dl>
  );
}

function Row(props: { k: string; v: ReactNode }) {
  return (
    <>
      <dt>{props.k}</dt>
      <dd>{props.v ?? "—"}</dd>
    </>
  );
}

export function Mono(props: { children: ReactNode }) {
  return <span className="mono wrap-any">{props.children}</span>;
}

export function OnOff(props: { on: boolean }) {
  return <StatusText tone={props.on ? "ok" : "off"}>{props.on ? t.common.enabled : t.common.disabled}</StatusText>;
}

export function List(props: { items: string[]; mono?: boolean }) {
  if (props.items.length === 0) return <span className="muted">{t.common.none}</span>;
  return (
    <>
      {props.items.map((x) => (
        <div key={x} className={props.mono === false ? undefined : "mono wrap-any"}>
          {x}
        </div>
      ))}
    </>
  );
}

/** 読み込み中・エラーの表示。データがあれば children を呼ぶ。 */
export function Load<T>(props: { state: Loaded<T>; children: (data: T) => ReactNode }) {
  const { data, error, loading } = props.state;
  return (
    <>
      {error && (
        <div className="banner err" role="alert">
          {t.errors.load}：{error}
        </div>
      )}
      {data !== null ? props.children(data) : loading ? <p className="muted">{t.common.loading}</p> : null}
    </>
  );
}

export function ReadOnlyNote() {
  return (
    <div className="banner info">
      <span className="badge">{t.common.readOnly}</span>
      <span>{t.common.readOnlyNote}</span>
    </div>
  );
}

/** 未実装の機能。入力とボタンは、操作できない状態で置く。 */
export function Unimplemented(props: { title: string; note?: string; children?: ReactNode }) {
  return (
    <div className="todo-box">
      <div className="row" style={{ alignItems: "center" }}>
        <strong>{props.title}</strong>
        <span className="badge todo">{t.common.unimplemented}</span>
      </div>
      {props.note && <p className="note">{props.note}</p>}
      {props.children && (
        <fieldset disabled style={{ border: "none", padding: 0, margin: 0 }} aria-label={t.common.unimplementedAction}>
          <div className="row">{props.children}</div>
        </fieldset>
      )}
    </div>
  );
}

export function Reload(props: { onClick: () => void }) {
  return (
    <button type="button" className="btn" onClick={props.onClick}>
      {t.common.reload}
    </button>
  );
}
