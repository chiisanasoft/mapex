import { useCallback, useEffect, useMemo, useState } from "react";
import { api } from "../api";
import type { History, NatSummaries, Proto, Rates, SelfCheck, Status } from "../api";
import { Chart } from "../Chart";
import { t } from "../ja";
import { cssVar } from "../theme";
import { Card, KV, Load, Mono, Page, StatusText, bps, duration, num, stateTone, useApi, useLive } from "../ui";
import { levelTone, worstLevel } from "./SelfCheck";

const protos: Proto[] = ["tcp", "udp", "icmp"];
const HISTORY = 300;
// グラフの、LAN から WAN への系列の破線（線 6・間隔 4）
const DASH = [6, 4];

type Point = Rates & { t: number };

function PortUsage(props: { nat: NatSummaries; reserved: number | null }) {
  const { nat } = props;
  return (
    <>
      {protos.map((p) => (
        <div className="proto-row" key={p}>
          <span className={`badge ${p}`}>{p.toUpperCase()}</span>
          <div className="meter" role="img" aria-label={`${p} ${nat[p].used}/${nat.slots}`}>
            <div style={{ width: `${nat.slots ? (nat[p].used / nat.slots) * 100 : 0}%`, background: `var(--${p})` }} />
          </div>
          <span className="num">{t.overview.portsOf(nat[p].used, nat.slots)}</span>
        </div>
      ))}
      {props.reserved !== null && <p className="note">{t.overview.portsNote(nat.slots, props.reserved)}</p>}
    </>
  );
}

/** システム診断の、直近の結果の要約（1 行）。結果が無ければ出さない。 */
function SelfCheckLine() {
  const check = useApi<SelfCheck>("selfcheck", 30000);
  const r = check.data?.result;
  if (!r) return null;
  const secs = Math.max(0, Math.floor(Date.now() / 1000) - r.ran_at_unix);
  const mins = Math.floor(secs / 60);
  const ago =
    mins < 1
      ? t.selfcheck.agoNow
      : t.selfcheck.ago(
          mins < 60
            ? `${mins} ${t.fmt.minutes}`
            : mins < 1440
              ? `${Math.floor(mins / 60)} ${t.fmt.hours}`
              : `${Math.floor(mins / 1440)} ${t.fmt.days}`,
        );
  return (
    <a className="check-line" href="#/selfcheck">
      <StatusText tone={levelTone[worstLevel(r)]}>
        {t.selfcheck.overview(r.counts.err, r.counts.warn, r.counts.unknown, ago)}
      </StatusText>
      <span className="check-line-link">{t.selfcheck.overviewLink}</span>
    </a>
  );
}

export function Overview(props: { theme: string }) {
  const status = useApi<Status>("status", 5000);
  const { live } = useLive();
  const [points, setPoints] = useState<Point[]>([]);

  // 履歴は最初に 1 回読み、以降は SSE の値を足す
  useEffect(() => {
    api<History>("history", { background: true })
      .then((h) => setPoints(h.points))
      .catch(() => undefined);
  }, []);
  useEffect(() => {
    if (!live) return;
    setPoints((prev) => {
      if (prev.length > 0 && prev[prev.length - 1].t >= live.time_unix_ms) return prev;
      return [...prev, { ...live.rates, t: live.time_unix_ms }].slice(-HISTORY);
    });
  }, [live]);

  const times = useMemo(() => points.map((p) => p.t / 1000), [points]);
  const fmtBps = useCallback((v: number) => bps(v), []);
  const fmtPps = useCallback((v: number) => `${num(Math.round(v))} pps`, []);
  // 配色は、テーマが変わったときに読み直す。系列の色と線の種類は、通信の向きで決める：
  // WAN から LAN へ（受信）は --flow-in の実線、LAN から WAN へ（送信）は --flow-out の破線。2 つのグラフで同じにする
  const colors = useMemo(
    () => ({ in: cssVar("--flow-in"), out: cssVar("--flow-out") }),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [props.theme],
  );

  const nat = live?.nat ?? status.data?.nat ?? null;
  const state = live?.state ?? status.data?.state;
  const hint = {
    xdp: t.state.xdpHint,
    fallback: t.state.fallbackHint,
    reserved_only: t.state.reservedHint,
    backup: t.state.backupHint,
    no_prefix: t.state.noPrefixHint,
    down: t.state.downHint,
  };

  return (
    <Page title={t.overview.title}>
      <SelfCheckLine />
      <Load state={status}>
        {(s) => (
          <div className="grid">
            <Card title={t.overview.connection} span={7}>
              {state && (
                <>
                  <div className="stat-value" style={{ fontSize: 20 }}>
                    <StatusText tone={stateTone[state]}>{t.state[state]}</StatusText>
                  </div>
                  <p className="note" style={{ marginBottom: 8 }}>{hint[state]}</p>
                </>
              )}
              <KV
                rows={[
                  [t.overview.ipv4, s.map ? <Mono>{s.map.ipv4}</Mono> : null],
                  [
                    t.overview.prefix,
                    s.prefix.value ? (
                      <>
                        <Mono>{s.prefix.value}</Mono>{" "}
                        <span className="note">
                          {s.prefix.source === "fixed" ? t.overview.prefixFixed : t.overview.prefixPd}
                          {s.prefix.expires_in_secs !== null &&
                            `・${t.overview.prefixExpires} ${duration(s.prefix.expires_in_secs)}`}
                        </span>
                      </>
                    ) : (
                      s.prefix.error
                    ),
                  ],
                  [t.overview.ce, s.map ? <Mono>{s.map.ce_address}</Mono> : null],
                  [t.overview.br, s.map ? <Mono>{s.map.br_address}</Mono> : null],
                  [t.overview.psid, s.map ? <Mono>{s.map.psid}</Mono> : null],
                  [
                    t.overview.datapath,
                    s.datapath.configured === "xdp"
                      ? `${t.overview.datapathXdp}（${s.datapath.xdp_mode}）`
                      : t.overview.datapathFallback,
                  ],
                  [
                    t.overview.line,
                    s.line.backup_configured
                      ? s.line.current === "backup"
                        ? t.overview.lineBackup
                        : t.overview.lineMain
                      : `${t.overview.lineMain}・${t.overview.lineBackupNotConfigured}`,
                  ],
                  [t.overview.tunnel, `${t.overview.mtu} ${s.tunnel.mtu}・${t.overview.mss} ${s.tunnel.mss}`],
                ]}
              />
            </Card>

            <Card title={t.overview.ports} span={5}>
              {nat ? (
                <>
                  <PortUsage nat={nat} reserved={s.map?.reserved_ports ?? null} />
                  <div className="grid" style={{ marginTop: 14 }}>
                    <div className="c6">
                      <div className="stat-label">{t.overview.conns}</div>
                      <div className="stat-value">{num(nat.tcp.conns + nat.udp.conns + nat.icmp.conns)}</div>
                    </div>
                    <div className="c6">
                      <div className="stat-label">{t.overview.sharedConns}</div>
                      <div className="stat-value">
                        {num(nat.tcp.shared_conns + nat.udp.shared_conns + nat.icmp.shared_conns)}
                      </div>
                    </div>
                  </div>
                </>
              ) : (
                <p className="muted">{t.overview.runStopped}</p>
              )}
            </Card>

            <Card title={t.overview.throughput} span={6}>
              <div className="grid">
                <div className="c6">
                  <div className="stat-label">{t.overview.rx}</div>
                  <div className="stat-value">{bps(live?.rates.wan_rx_bps)}</div>
                </div>
                <div className="c6">
                  <div className="stat-label">{t.overview.tx}</div>
                  <div className="stat-value">{bps(live?.rates.wan_tx_bps)}</div>
                </div>
              </div>
              <Chart
                times={times}
                theme={props.theme}
                timeLabel={t.overview.time}
                format={fmtBps}
                series={[
                  { label: t.overview.rx, color: colors.in, values: points.map((p) => p.wan_rx_bps) },
                  { label: t.overview.tx, color: colors.out, dash: DASH, values: points.map((p) => p.wan_tx_bps) },
                ]}
              />
              <p className="note">{t.overview.historyNote}</p>
            </Card>

            <Card title={t.overview.pps} span={6}>
              <div className="grid">
                <div className="c6">
                  <div className="stat-label">{t.overview.ppsOut}</div>
                  <div className="stat-value">
                    {num(live?.rates.out_pps)}
                    <small>pps</small>
                  </div>
                </div>
                <div className="c6">
                  <div className="stat-label">{t.overview.ppsIn}</div>
                  <div className="stat-value">
                    {num(live?.rates.in_pps)}
                    <small>pps</small>
                  </div>
                </div>
              </div>
              <Chart
                times={times}
                theme={props.theme}
                timeLabel={t.overview.time}
                format={fmtPps}
                series={[
                  { label: t.overview.ppsOut, color: colors.out, dash: DASH, values: points.map((p) => p.out_pps) },
                  { label: t.overview.ppsIn, color: colors.in, values: points.map((p) => p.in_pps) },
                ]}
              />
              <p className="note">{t.common.updatedEvery}</p>
            </Card>

            <Card title={t.overview.drops} span={12}>
              {live?.drops ? (
                <>
                  <div className="grid">
                    <div className="c6">
                      <div className="stat-label">{t.overview.dropsFull}</div>
                      <div className="stat-value">{num(live.drops.nat_full)}</div>
                    </div>
                    <div className="c6">
                      <div className="stat-label">{t.overview.dropsTotal}</div>
                      <div className="stat-value">{num(live.drops.total)}</div>
                    </div>
                  </div>
                  <p className="note" style={{ marginTop: 6 }}>
                    {live.drops.nat_full > 0 ? (
                      <StatusText tone="warn">{t.overview.dropsSome}</StatusText>
                    ) : (
                      t.overview.dropsNone
                    )}
                  </p>
                </>
              ) : (
                <p className="muted">{t.overview.runStopped}</p>
              )}
            </Card>
          </div>
        )}
      </Load>
    </Page>
  );
}
