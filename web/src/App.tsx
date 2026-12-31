import { useCallback, useEffect, useRef, useState } from "react";
import type { FormEvent } from "react";
import { ApiError, api, setCsrf, setUnauthenticatedHandler } from "./api";
import type { Session } from "./api";
import { ConfigFlow } from "./config";
import { t } from "./ja";
import { LiveContext, StatusText, errorText, stateTone, useLive, useLiveSource } from "./ui";
import { Overview } from "./pages/Overview";
import { Nat } from "./pages/Nat";
import { Clients } from "./pages/Clients";
import { StatsPage } from "./pages/Stats";
import { Interfaces } from "./pages/Interfaces";
import { MapPage } from "./pages/Map";
import { LanPage } from "./pages/Lan";
import { FirewallPage } from "./pages/Firewall";
import { PortForward } from "./pages/PortForward";
import { NotifyPage } from "./pages/Notify";
import { Diagnostics } from "./pages/Diagnostics";
import { SelfCheckPage } from "./pages/SelfCheck";
import { SystemPage } from "./pages/System";
import { Logo } from "./Logo";
import { initialTheme, saveTheme, type Theme } from "./theme";

const routes = [
  { group: t.nav.groupMonitor, items: [
    { path: "overview", label: t.nav.overview },
    { path: "nat", label: t.nav.nat },
    { path: "clients", label: t.nav.clients },
    { path: "stats", label: t.nav.stats },
    { path: "interfaces", label: t.nav.interfaces },
  ] },
  { group: t.nav.groupSettings, items: [
    { path: "map", label: t.nav.map },
    { path: "lan", label: t.nav.lan },
    { path: "firewall", label: t.nav.firewall },
    { path: "port-forward", label: t.nav.portForward },
    { path: "notify", label: t.nav.notify },
  ] },
  { group: t.nav.groupTools, items: [
    { path: "selfcheck", label: t.nav.selfcheck },
    { path: "diagnostics", label: t.nav.diagnostics },
    { path: "system", label: t.nav.system },
  ] },
];

function currentPath(): string {
  const path = window.location.hash.replace(/^#\/?/, "");
  return routes.some((g) => g.items.some((i) => i.path === path)) ? path : "overview";
}

function PageBody(props: { path: string; theme: Theme; onExpired: () => void }) {
  switch (props.path) {
    case "nat": return <Nat />;
    case "clients": return <Clients />;
    case "stats": return <StatsPage />;
    case "interfaces": return <Interfaces />;
    case "map": return <MapPage />;
    case "lan": return <LanPage />;
    case "firewall": return <FirewallPage />;
    case "port-forward": return <PortForward />;
    case "notify": return <NotifyPage />;
    case "selfcheck": return <SelfCheckPage />;
    case "diagnostics": return <Diagnostics />;
    case "system": return <SystemPage onLoggedOut={props.onExpired} />;
    default: return <Overview theme={props.theme} />;
  }
}

function SidebarState() {
  const { live, connected } = useLive();
  if (!live) return <span className="muted">{t.common.loading}</span>;
  return (
    <>
      <StatusText tone={stateTone[live.state]}>{t.state[live.state]}</StatusText>
      {!connected && <div className="note">{t.errors.liveLost}</div>}
    </>
  );
}

function Shell(props: { onLogout: () => void; onExpired: () => void; theme: Theme; toggleTheme: () => void }) {
  const [path, setPath] = useState(currentPath);
  const [menuOpen, setMenuOpen] = useState(false);
  const live = useLiveSource(props.onExpired);

  useEffect(() => {
    const onHash = () => {
      setPath(currentPath());
      setMenuOpen(false);
      window.scrollTo(0, 0);
    };
    window.addEventListener("hashchange", onHash);
    return () => window.removeEventListener("hashchange", onHash);
  }, []);

  return (
    <LiveContext.Provider value={live}>
      <div className="shell">
        <aside className={`sidebar${menuOpen ? " open" : ""}`}>
          <div className="brand">
            <Logo />
            {t.app.name}
            <small>{t.app.sub}</small>
          </div>
          <nav className="nav" aria-label={t.nav.menu}>
            {routes.map((group, i) => (
              <div key={group.group} className="nav-section" role="group" aria-labelledby={`nav-group-${i}`}>
                <div className="nav-group" id={`nav-group-${i}`}>
                  {group.group}
                </div>
                {group.items.map((item) => (
                  <a key={item.path} href={`#/${item.path}`} aria-current={item.path === path ? "page" : undefined}>
                    {item.label}
                  </a>
                ))}
              </div>
            ))}
          </nav>
          <div className="sidebar-foot">
            <div className="sidebar-state">
              <SidebarState />
            </div>
            <button type="button" className="btn quiet" onClick={props.toggleTheme}>
              {t.nav.theme}
            </button>
            <button type="button" className="btn quiet" onClick={props.onLogout}>
              {t.nav.logout}
            </button>
          </div>
        </aside>
        <main className="main" onClick={() => menuOpen && setMenuOpen(false)}>
          <button
            type="button"
            className="btn menu-btn"
            onClick={(e) => {
              e.stopPropagation();
              setMenuOpen((v) => !v);
            }}
          >
            {t.nav.menu}
          </button>
          {live.live?.config_error && (
            <div className="banner warn" role="alert">
              {t.errors.configError}
            </div>
          )}
          <ConfigFlow>
            <PageBody path={path} theme={props.theme} onExpired={props.onExpired} />
          </ConfigFlow>
        </main>
      </div>
    </LiveContext.Provider>
  );
}

function Login(props: { session: Session; onLogin: (csrf: string) => void }) {
  const [password, setPassword] = useState("");
  // 設定の適用の確認待ち（ログインの前にも、残りの秒数だけ表示する）
  const [confirm, setConfirm] = useState(props.session.confirm ?? null);
  useEffect(() => {
    const id = window.setInterval(() => {
      api<Session>("session", { background: true })
        .then((s) => setConfirm(s.confirm ?? null))
        .catch(() => undefined);
    }, 2000);
    return () => window.clearInterval(id);
  }, []);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  // 空のまま送信しようとしたときに、入力欄の下に必須であることを出す。
  // ボタンは、空でも押せる状態にしておく（disabled にするのは送信中だけ）
  const [missing, setMissing] = useState(false);
  const input = useRef<HTMLInputElement>(null);

  const submit = (e: FormEvent) => {
    e.preventDefault();
    if (busy) return;
    if (password === "") {
      setMissing(true);
      input.current?.focus();
      return;
    }
    setBusy(true);
    setError(null);
    api<{ csrf: string }>("session", { method: "POST", body: { password } })
      .then((r) => props.onLogin(r.csrf))
      .catch((err) => {
        if (err instanceof ApiError && err.code === "wrong_password") setError(t.login.wrong);
        else if (err instanceof ApiError && err.code === "locked") setError(t.login.locked(err.retryAfterSecs ?? 60));
        else if (err instanceof ApiError && err.code === "not_configured") setError(t.login.notConfigured);
        else setError(errorText(err));
        setPassword("");
      })
      .finally(() => setBusy(false));
  };

  return (
    <div className="login">
      <section className="card">
        <div className="brand">
          <Logo />
          {t.app.name}
          <small>{t.app.sub}</small>
        </div>
        <div className="card-body">
          {props.session.password_configured ? (
            <form onSubmit={submit}>
              <h1 style={{ fontSize: 16 }}>{t.login.title}</h1>
              {confirm?.pending && (
                <div className="banner warn" role="alert" style={{ margin: 0 }}>
                  {t.cfg.loginPending(confirm.remaining_secs)}
                </div>
              )}
              <label className={missing ? "field invalid" : "field"}>
                {t.login.password}
                <input
                  ref={input}
                  type="password"
                  autoComplete="current-password"
                  autoFocus
                  aria-invalid={missing || undefined}
                  value={password}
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
              {error && (
                <div className="banner err" role="alert" style={{ margin: 0 }}>
                  {error}
                </div>
              )}
              <button type="submit" className="btn primary" disabled={busy}>
                {busy ? t.login.submitting : t.login.submit}
              </button>
            </form>
          ) : (
            <>
              <p>{t.login.notConfigured}</p>
              <pre className="output" style={{ marginTop: 10 }}>{t.login.notConfiguredCommand}</pre>
            </>
          )}
          <p className="note" style={{ marginTop: 14 }}>{t.login.selfSigned}</p>
          {props.session.version && <p className="note mono">{t.login.version(props.session.version)}</p>}
        </div>
      </section>
    </div>
  );
}

export function App() {
  const [session, setSession] = useState<Session | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [theme, setTheme] = useState<Theme>(initialTheme);

  const check = useCallback(() => {
    api<Session>("session")
      .then((s) => {
        setCsrf(s.csrf ?? "");
        setSession(s);
        setError(null);
      })
      .catch((e) => setError(errorText(e)));
  }, []);

  useEffect(() => {
    check();
    setUnauthenticatedHandler(check);
  }, [check]);

  const logout = () => {
    api("session", { method: "DELETE" })
      .catch(() => undefined)
      .finally(check);
  };

  const toggleTheme = () => {
    const next: Theme = theme === "dark" ? "light" : "dark";
    // data-theme を先に書く。描画の中で読む CSS 変数（グラフの色）が、新しいテーマの値になるようにするため
    saveTheme(next);
    setTheme(next);
  };

  if (error && !session) {
    return (
      <div className="login">
        <div className="banner err" role="alert">
          {error}
        </div>
      </div>
    );
  }
  if (!session) return <div className="center">{t.common.loading}</div>;
  if (!session.authenticated) return <Login session={session} onLogin={check} />;
  return <Shell onLogout={logout} onExpired={check} theme={theme} toggleTheme={toggleTheme} />;
}
