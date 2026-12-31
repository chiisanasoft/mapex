// ポート開放（[[port_forwards]]）。ほかの設定と同じく、保留に登録してから適用・確定する。
import type { Clients, PortForwardEdit, PortForwards } from "../api";
import { ApplyBar, FormLoad, useConfigForm } from "../config";
import { t } from "../ja";
import { Card, Page, StatusText, num, useApi } from "../ui";
import { ListErrors } from "./NetEdit";

const MAX_ROWS = 32;

export function PortForward() {
  const form = useConfigForm(["port_forwards"]);
  const info = useApi<PortForwards>("port-forwards", 10000);
  const clients = useApi<Clients>("clients");
  const ports = info.data?.xdp_ports ?? [];
  const hosts = (clients.data?.clients ?? []).flatMap((c) => c.ipv4.map((ip) => ({ ip, name: c.hostname })));
  const off = form.disabled;
  return (
    <Page title={t.portForward.title} lead={t.portForward.lead}>
      <FormLoad form={form}>
        {(c) => {
          const rows = c.port_forwards;
          if (rows === undefined) {
            // 本体が [[port_forwards]] に対応していない版
            return (
              <div className="banner warn">
                <span className="badge todo">{t.common.unimplemented}</span>
                <span>{t.portForward.notImplemented}</span>
              </div>
            );
          }
          const setRows = (next: PortForwardEdit[]) => form.setList("port_forwards", next);
          // 外側ポートの候補：同じプロトコルのほかの行が使っているポートは選べない
          const taken = (row: number, proto: string) => new Set(rows.filter((r, j) => j !== row && r.proto === proto).map((r) => r.external_port));
          const firstFree = () => ports.find((p) => !rows.some((r) => r.proto === "tcp" && r.external_port === p)) ?? null;
          return (
            <>
              <div className="grid">
                <Card title={t.portForward.list} flush>
                  {info.data?.supported && info.data.readable === false && (
                    <div className="banner warn" style={{ margin: 12 }}>
                      {t.portForward.unreadable}
                    </div>
                  )}
                  {info.data?.supported && info.data.prefix === false && (
                    <div className="banner warn" style={{ margin: 12 }}>
                      {t.portForward.noPrefix}
                    </div>
                  )}
                  {info.data?.supported && info.data.running === false && (
                    <div className="banner warn" style={{ margin: 12 }}>
                      {t.portForward.notRunning}
                    </div>
                  )}
                  <ListErrors form={form} section="port_forwards" />
                  <datalist id="pf-hosts">
                    {hosts.map((h) => (
                      <option key={h.ip} value={h.ip}>
                        {h.name ?? ""}
                      </option>
                    ))}
                  </datalist>
                  <div className="table-wrap">
                    <table className="edit-table">
                      <thead>
                        <tr>
                          <th>{t.portForward.colEnabled}</th>
                          <th>{t.portForward.colName}</th>
                          <th>{t.portForward.fieldProto}</th>
                          <th>{t.portForward.fieldOuter}</th>
                          <th>{t.portForward.colInnerIp}</th>
                          <th>{t.portForward.colInnerPort}</th>
                          <th />
                        </tr>
                      </thead>
                      <tbody>
                        {rows.map((r, i) => {
                          const update = (patch: Partial<PortForwardEdit>) => setRows(rows.map((x, j) => (j === i ? { ...x, ...patch } : x)));
                          const at = `port_forwards[${i}]`;
                          const cls = (k: string) => (form.errorFor(`${at}.${k}`) ? "invalid" : undefined);
                          const used = taken(i, r.proto);
                          const known = r.external_port === null || ports.includes(r.external_port);
                          const port = (v: string) => (/^\d+$/.test(v) ? Number(v) : null);
                          return (
                            <tr key={i}>
                              <td className={cls("enabled")}>
                                <label className="check">
                                  <input type="checkbox" aria-label={t.portForward.colEnabled} checked={r.enabled ?? true} disabled={off} onChange={(e) => update({ enabled: e.target.checked ? null : false })} />
                                </label>
                              </td>
                              <td className={cls("name")}>
                                <input type="text" aria-label={t.portForward.colName} value={r.name ?? ""} maxLength={64} disabled={off} onChange={(e) => update({ name: e.target.value === "" ? null : e.target.value })} />
                              </td>
                              <td className={cls("proto")}>
                                <select aria-label={t.portForward.fieldProto} value={r.proto} disabled={off} onChange={(e) => update({ proto: e.target.value === "udp" ? "udp" : "tcp" })}>
                                  <option value="tcp">TCP</option>
                                  <option value="udp">UDP</option>
                                </select>
                              </td>
                              <td className={cls("external_port")}>
                                <select
                                  aria-label={t.portForward.fieldOuter}
                                  className="mono"
                                  value={r.external_port ?? ""}
                                  disabled={off}
                                  onChange={(e) => update({ external_port: port(e.target.value) })}
                                >
                                  <option value="">{t.netEdit.choose}</option>
                                  {!known && <option value={r.external_port ?? ""}>{t.portForward.outOfSet(r.external_port ?? 0)}</option>}
                                  {ports.map((p) => (
                                    <option key={p} value={p} disabled={used.has(p)}>
                                      {p}
                                      {used.has(p) ? t.portForward.inUse : ""}
                                    </option>
                                  ))}
                                </select>
                              </td>
                              <td className={cls("internal_ip")}>
                                <input
                                  type="text"
                                  className="mono"
                                  list="pf-hosts"
                                  aria-label={t.portForward.colInnerIp}
                                  value={r.internal_ip}
                                  placeholder="192.168.1.10"
                                  disabled={off}
                                  onChange={(e) => update({ internal_ip: e.target.value.trim() })}
                                />
                              </td>
                              <td className={cls("internal_port")}>
                                <input
                                  type="text"
                                  inputMode="numeric"
                                  className="mono"
                                  aria-label={t.portForward.colInnerPort}
                                  value={r.internal_port ?? ""}
                                  disabled={off}
                                  onChange={(e) => {
                                    if (e.target.value === "" || /^\d{1,5}$/.test(e.target.value)) update({ internal_port: port(e.target.value) });
                                  }}
                                />
                              </td>
                              <td className="num">
                                <button type="button" className="btn" disabled={off} onClick={() => setRows(rows.filter((_, j) => j !== i))}>
                                  {t.netEdit.remove}
                                </button>
                              </td>
                            </tr>
                          );
                        })}
                        {rows.length === 0 && (
                          <tr>
                            <td colSpan={7} className="muted">
                              {t.portForward.none}
                            </td>
                          </tr>
                        )}
                      </tbody>
                    </table>
                  </div>
                  <div style={{ padding: 12 }}>
                    <button
                      type="button"
                      className="btn"
                      disabled={off || ports.length === 0 || rows.length >= MAX_ROWS}
                      onClick={() => setRows([...rows, { name: null, proto: "tcp", external_port: firstFree(), internal_ip: "", internal_port: null, enabled: null }])}
                    >
                      {t.portForward.add}
                    </button>
                    {rows.length >= MAX_ROWS && <span className="note"> {t.portForward.max(MAX_ROWS)}</span>}
                  </div>
                </Card>
                {info.data?.forwards && info.data.forwards.length > 0 && (
                  <Card title={t.portForward.statusTitle} flush>
                    <div className="table-wrap">
                      <table>
                        <thead>
                          <tr>
                            <th>{t.portForward.colName}</th>
                            <th>{t.portForward.fieldOuter}</th>
                            <th>{t.portForward.colInnerIp}</th>
                            <th>{t.portForward.colState}</th>
                            <th className="num">{t.portForward.colIn}</th>
                            <th className="num">{t.portForward.colOut}</th>
                            <th className="num">{t.portForward.colDrop}</th>
                          </tr>
                        </thead>
                        <tbody>
                          {info.data.forwards.map((f) => (
                            <tr key={`${f.proto}-${f.external_port}`}>
                              <td>{f.name ?? ""}</td>
                              <td className="mono">
                                {f.proto.toUpperCase()} {f.external_port}
                              </td>
                              <td className="mono">
                                {f.internal_ip}:{f.internal_port}
                              </td>
                              <td>
                                <StatusText tone={f.state === "active" ? "ok" : f.state === "disabled" ? "off" : "warn"}>{t.portForward.states[f.state] ?? f.state}</StatusText>
                              </td>
                              <td className="num mono">{num(f.in_packets)}</td>
                              <td className="num mono">{num(f.out_packets)}</td>
                              <td className="num mono">{num(f.drop_no_l2)}</td>
                            </tr>
                          ))}
                        </tbody>
                      </table>
                    </div>
                  </Card>
                )}
                <Card title={t.portForward.limitsTitle}>
                  <ul className="plain">
                    {t.portForward.limits.map((l) => (
                      <li key={l}>{l}</li>
                    ))}
                  </ul>
                  {ports.length > 0 && <p className="note" style={{ marginTop: 8 }}>{t.portForward.availableCount(ports.length, rows.length)}</p>}
                </Card>
              </div>
              <ApplyBar form={form} />
            </>
          );
        }}
      </FormLoad>
    </Page>
  );
}
