import type { Clients as ClientsData } from "../api";
import { t } from "../ja";
import { Card, List, Load, Page, StatusText, duration, num, useApi } from "../ui";

export function Clients() {
  const state = useApi<ClientsData>("clients", 5000);
  return (
    <Page title={t.clients.title} lead={t.clients.lead}>
      <Load state={state}>
        {(d) => (
          <>
            {!d.dhcp_enabled && <div className="banner">{t.clients.dhcpOff}</div>}
            {!d.nat_available && <div className="banner warn">{t.clients.natOff}</div>}
            {d.notes.map((n) => (
              <div className="banner warn" key={n}>{n}</div>
            ))}
            <div className="grid">
              <Card flush>
                {d.clients.length === 0 ? (
                  <div className="empty">{t.clients.empty}</div>
                ) : (
                  <div className="table-wrap">
                    <table>
                      <thead>
                        <tr>
                          <th>{t.clients.colName}</th>
                          <th>{t.clients.colIpv4}</th>
                          <th>{t.clients.colIpv6}</th>
                          <th>{t.clients.colMac}</th>
                          <th>{t.clients.colIface}</th>
                          <th>{t.clients.colAssign}</th>
                          <th className="num">{t.clients.colLease}</th>
                          <th className="num">{t.clients.colPorts}</th>
                          <th className="num">{t.clients.colConns}</th>
                          <th>{t.clients.colState}</th>
                        </tr>
                      </thead>
                      <tbody>
                        {d.clients.map((c) => (
                          <tr key={c.mac}>
                            <td>{c.hostname ?? <span className="muted">—</span>}</td>
                            <td><List items={c.ipv4} /></td>
                            <td><List items={c.ipv6} /></td>
                            <td className="mono">{c.mac}</td>
                            <td className="mono">{c.iface ?? "—"}</td>
                            <td>{t.clients.assign[c.assignment]}</td>
                            <td className="num">
                              {c.assignment === "dhcp"
                                ? c.lease_expires_in_secs === null
                                  ? t.clients.noLimit
                                  : duration(c.lease_expires_in_secs)
                                : "—"}
                            </td>
                            <td className="num">{d.nat_available ? num(c.nat_ports) : "—"}</td>
                            <td className="num">{d.nat_available ? num(c.nat_conns) : "—"}</td>
                            <td>
                              <StatusText tone={c.reachable ? "ok" : "off"}>
                                {c.reachable ? t.clients.reachable : t.clients.stale}
                              </StatusText>
                            </td>
                          </tr>
                        ))}
                      </tbody>
                    </table>
                  </div>
                )}
              </Card>
            </div>
            <p className="note" style={{ marginTop: 10 }}>{t.common.updatedEvery5}</p>
          </>
        )}
      </Load>
    </Page>
  );
}
