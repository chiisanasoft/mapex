import { useState } from "react";
import type { Logs, System, Unit } from "../api";
import { t } from "../ja";
import { DatapathEdit, HistoryCard, MaintenanceRows, RestoreCard } from "./SystemEdit";
import { Card, KV, Load, Mono, Page, Reload, StatusText, bytes, dateTime, duration, useApi } from "../ui";
import type { Tone } from "../ui";

function UnitState(props: { unit: Unit }) {
  const u = props.unit;
  if (u.load === "not-found") return <StatusText tone="off">{t.units["not-found"]}</StatusText>;
  const tone: Tone = u.active === "active" ? "ok" : u.active === "failed" ? "err" : u.active === "inactive" ? "off" : "warn";
  const label = (t.units as Record<string, unknown>)[u.active ?? ""];
  return (
    <StatusText tone={tone}>
      {typeof label === "string" ? label : (u.active ?? t.common.unknown)}
      {u.sub && u.sub !== "running" && u.sub !== "dead" && <span className="note">（{u.sub}）</span>}
    </StatusText>
  );
}

function LogsCard() {
  const [priority, setPriority] = useState(6);
  const logs = useApi<Logs>(`system/logs?priority=${priority}&lines=200`);
  return (
    <Card
      title={t.system.logs}
      flush
      actions={
        <div className="row" style={{ alignItems: "center" }}>
          <select value={priority} aria-label={t.system.priority} onChange={(e) => setPriority(Number(e.target.value))}>
            {[3, 4, 5, 6, 7].map((p) => (
              <option key={p} value={p}>
                {t.system.priorityOpt[p]}
              </option>
            ))}
          </select>
          <Reload onClick={logs.reload} />
        </div>
      }
    >
      <p className="note" style={{ padding: "0 18px 8px" }}>{t.system.logsLead}</p>
      <Load state={logs}>
        {(d) =>
          !d.available ? (
            <div className="empty">
              {t.system.logsUnavailable}
              {d.reason && <div className="note">{d.reason}</div>}
            </div>
          ) : d.entries.length === 0 ? (
            <div className="empty">{t.system.logsEmpty}</div>
          ) : (
            <div className="table-wrap" style={{ maxHeight: 520, overflowY: "auto" }}>
              <table>
                <tbody>
                  {d.entries.map((e, i) => (
                    <tr key={i}>
                      <td className="mono" style={{ whiteSpace: "nowrap" }}>{dateTime(e.time_unix_ms)}</td>
                      <td className="mono" style={{ whiteSpace: "nowrap" }}>{(e.unit ?? "").replace(/\.service$/, "")}</td>
                      <td className="mono wrap-any">
                        {e.priority !== null && e.priority <= 4 ? (
                          <StatusText tone={e.priority <= 3 ? "err" : "warn"}>
                            <span style={{ whiteSpace: "normal" }}>{e.message}</span>
                          </StatusText>
                        ) : (
                          e.message
                        )}
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          )
        }
      </Load>
    </Card>
  );
}

export function SystemPage(props: { onLoggedOut: () => void }) {
  const state = useApi<System>("system", 10000);
  return (
    <Page title={t.system.title}>
      <Load state={state}>
        {(d) => (
          <div className="grid">
            <Card title={t.system.info} span={6}>
              <KV
                rows={[
                  [t.system.version, <Mono>{d.version}</Mono>],
                  [t.system.hostname, d.hostname ? <Mono>{d.hostname}</Mono> : null],
                  [t.system.os, d.os],
                  [t.system.kernel, d.kernel ? <Mono>{d.kernel}</Mono> : null],
                  [t.system.cpus, d.cpus],
                  [t.system.uptime, duration(d.uptime_secs)],
                  [t.system.load, d.loadavg ? <Mono>{d.loadavg.map((v) => v.toFixed(2)).join(" / ")}</Mono> : null],
                  [t.system.memory, <Mono>{bytes(d.mem_available_bytes)} / {bytes(d.mem_total_bytes)}</Mono>],
                ]}
              />
            </Card>
            <Card title={t.system.time} span={6}>
              {d.time_sync.available ? (
                <KV
                  rows={[
                    [
                      t.system.time,
                      <StatusText tone={d.time_sync.synced ? "ok" : "warn"}>
                        {d.time_sync.synced ? t.system.timeSynced : t.system.timeUnsynced}
                      </StatusText>,
                    ],
                    [t.system.timeSource, d.time_sync.source ? <Mono>{d.time_sync.source}</Mono> : null],
                    [t.system.stratum, d.time_sync.stratum],
                    [
                      t.system.offset,
                      d.time_sync.offset_secs !== null && d.time_sync.offset_secs !== undefined ? (
                        <Mono>{(d.time_sync.offset_secs * 1000).toFixed(3)} ms</Mono>
                      ) : null,
                    ],
                  ]}
                />
              ) : (
                <p className="muted">
                  {t.common.unavailable}
                  {d.time_sync.reason && <span className="note">（{d.time_sync.reason}）</span>}
                </p>
              )}
              <h2 style={{ fontSize: 14, margin: "16px 0 4px" }}>{t.system.console}</h2>
              <KV
                rows={[
                  [t.system.listen, <Mono>{d.console.listen.map((a) => `${a.includes(":") ? `[${a}]` : a}:${d.console.port}`).join(", ")}</Mono>],
                  [t.system.fingerprint, <Mono>{d.console.cert_fingerprint_sha256}</Mono>],
                ]}
              />
              <p className="note">{t.system.fingerprintNote}</p>
            </Card>
            <Card title={t.system.units} flush>
              {!d.units.available ? (
                <div className="empty">
                  {t.system.unitsUnavailable}
                  {d.units.reason && <div className="note">{d.units.reason}</div>}
                </div>
              ) : (
                <div className="table-wrap">
                  <table>
                    <thead>
                      <tr>
                        <th>{t.system.colUnit}</th>
                        <th>{t.system.colActive}</th>
                        <th>{t.system.colEnabled}</th>
                        <th>{t.system.colSince}</th>
                      </tr>
                    </thead>
                    <tbody>
                      {d.units.units.map((u) => (
                        <tr key={u.id}>
                          <td className="mono">{u.id}</td>
                          <td><UnitState unit={u} /></td>
                          <td>{u.enabled ? (t.units.enabledState[u.enabled] ?? u.enabled) : "—"}</td>
                          <td className="mono">{u.since ?? "—"}</td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                </div>
              )}
            </Card>
            <Card title={t.system.config} span={6}>
              <KV
                rows={[
                  [t.system.configPath, <Mono>{d.config.path}</Mono>],
                  [t.system.configMtime, d.config.mtime_unix ? <Mono>{dateTime(d.config.mtime_unix * 1000)}</Mono> : null],
                ]}
              />
              <div className="row" style={{ marginTop: 12 }}>
                <a className="btn" href="/api/v1/system/backup" download="mapex.toml">
                  {t.system.download}
                </a>
              </div>
              <p className="note" style={{ marginTop: 6 }}>{t.system.downloadNote}</p>
            </Card>
            <Card title={t.system.actions} span={6}>
              <p className="note" style={{ marginBottom: 10 }}>{t.system.actionsNote}</p>
              <RestoreCard />
              <MaintenanceRows onLoggedOut={props.onLoggedOut} />
            </Card>
            <DatapathEdit />
            <HistoryCard />
            <LogsCard />
            <Card title={t.system.licenses} flush>
              <p style={{ padding: "12px 14px 0" }}>{t.system.licenseOwn}</p>
              <p className="note" style={{ padding: "6px 14px 0" }}>
                {t.system.licenseThirdParty}
              </p>
              <div className="table-wrap">
                <table>
                  <thead>
                    <tr>
                      <th>{t.system.licenseName}</th>
                      <th>{t.system.licenseVersion}</th>
                      <th>{t.system.licenseKind}</th>
                      <th>{t.system.licenseCopyright}</th>
                      <th />
                    </tr>
                  </thead>
                  <tbody>
                    {__THIRD_PARTY__.map((p) => (
                      <tr key={p.file}>
                        <td>{p.name}</td>
                        <td className="mono">{p.version}</td>
                        <td className="mono">{p.license}</td>
                        <td>{p.copyright}</td>
                        <td className="num">
                          <a href={`/${p.file}`} target="_blank" rel="noreferrer">
                            {t.system.licenseText}
                          </a>
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            </Card>
          </div>
        )}
      </Load>
    </Page>
  );
}
