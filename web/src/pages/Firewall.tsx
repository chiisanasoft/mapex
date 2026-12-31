import type { Firewall } from "../api";
import { t } from "../ja";
import { Card, Load, Page, bytes, num, useApi } from "../ui";
import { ForwardRulesEdit } from "./NetEdit";

export function FirewallPage() {
  const state = useApi<Firewall>("firewall", 5000);
  return (
    <Page title={t.firewall.title} lead={t.firewall.lead}>
      <Load state={state}>
        {(d) => (
          <div className="grid">
            <Card title={t.firewall.policy} span={6}>
              <ul className="plain">
                <li>{t.firewall.policyWan(d.policy.wan_iface)}</li>
                <li>{t.firewall.policyTunnel}</li>
                <li>{t.firewall.policyLan(d.policy.lan_iface)}</li>
                {d.policy.mgmt_ifaces.length > 0 && (
                  <li>
                    {t.firewall.policyMgmt(d.policy.mgmt_ifaces.join("・"))}
                    {d.policy.snmp && t.firewall.policyMgmtSnmp}
                  </li>
                )}
                <li>{d.policy.lan_ipv6 ? t.firewall.policyV6On : t.firewall.policyV6Off}</li>
                {d.policy.segments.length > 0 && <li>{t.firewall.policySegments(d.policy.forward_rules)}</li>}
                {d.policy.datapath === "xdp" && <li>{t.firewall.policyXdp}</li>}
                <li>{t.firewall.policyConsole(d.console.listen.join("・"), d.console.port)}</li>
              </ul>
            </Card>
            <Card title={t.firewall.counters} span={6} flush>
              {d.counters_error && <div className="banner err" style={{ margin: "0 18px 8px" }}>{d.counters_error}</div>}
              {d.counters.length === 0 ? (
                <div className="empty">{t.common.noData}</div>
              ) : (
                <div className="table-wrap">
                  <table>
                    <thead>
                      <tr>
                        <th>{t.firewall.colCounter}</th>
                        <th className="num">{t.firewall.colPackets}</th>
                        <th className="num">{t.firewall.colBytes}</th>
                      </tr>
                    </thead>
                    <tbody>
                      {d.counters.map((c) => (
                        <tr key={`${c.table}-${c.name}`}>
                          <td>
                            <div className="mono">{c.name}</div>
                            <div className="note">{t.firewall.meaning[c.name] ?? ""}</div>
                          </td>
                          <td className="num">{num(c.packets)}</td>
                          <td className="num">{bytes(c.bytes)}</td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                </div>
              )}
            </Card>
            <Card>
              <p className="note">{t.firewall.fixedNote}</p>
            </Card>
            {d.tables.map((tb) => (
              <Card key={`${tb.family}-${tb.table}`} title={`${t.firewall.ruleset}：${tb.family} ${tb.table}`}>
                {tb.present ? <pre className="output">{tb.text}</pre> : <p className="muted">{t.firewall.tableMissing}</p>}
              </Card>
            ))}
          </div>
        )}
      </Load>
      <h2 className="section-title">{t.cfg.edit}</h2>
      <ForwardRulesEdit />
    </Page>
  );
}
