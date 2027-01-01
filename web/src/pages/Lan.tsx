import type { ReactNode } from "react";
import type { Lan } from "../api";
import { t } from "../ja";
import { LanEdit } from "./LanEdit";
import { Card, KV, List, Load, Mono, OnOff, Page, Unimplemented, duration, useApi } from "../ui";

export function LanPage() {
  const state = useApi<Lan>("lan", 10000);
  return (
    <Page title={t.lan.title} lead={t.lan.lead}>
      <Load state={state}>
        {(d) => (
          <div className="grid">
            <Card title={t.lan.dhcp} span={6} actions={<OnOff on={d.dhcp !== null} />}>
              <KV
                rows={[
                  [t.lan.iface, <Mono>{d.iface}</Mono>],
                  [t.lan.address, d.address ? <Mono>{d.address}</Mono> : null],
                  ...(d.dhcp
                    ? ([
                        [t.lan.range, <Mono>{d.dhcp.range_start} – {d.dhcp.range_end}</Mono>],
                        [t.lan.netmask, <Mono>{d.dhcp.netmask}</Mono>],
                        [t.lan.lease, duration(d.dhcp.lease_secs)],
                        [t.lan.router, <Mono>{d.dhcp.router}</Mono>],
                        [t.lan.dnsServers, <List items={d.dhcp.dns_servers} />],
                        [t.lan.domain, d.dhcp.domain],
                      ] as [string, ReactNode][])
                    : []),
                ]}
              />
            </Card>
            <Card title={t.lan.dns} span={6} actions={<OnOff on={d.dns !== null} />}>
              {d.dns ? (
                <KV
                  rows={[
                    [
                      t.lan.upstreamConfigured,
                      d.dns.upstream_configured.length > 0 ? (
                        <>
                          <List items={d.dns.upstream_configured} />
                          <span className="note">{t.lan.upstreamInUse}</span>
                        </>
                      ) : null,
                    ],
                    [
                      t.lan.upstreamReceived,
                      <>
                        <List items={d.dns.upstream_received} />
                        {d.dns.upstream_configured.length === 0 && d.dns.upstream_received.length > 0 && (
                          <span className="note">{t.lan.upstreamInUse}</span>
                        )}
                      </>,
                    ],
                    [t.lan.useForRouter, d.dns.use_for_router ? t.common.yes : t.common.no],
                    [t.lan.rebindOk, d.dns.rebind_ok.length > 0 ? <List items={d.dns.rebind_ok} /> : null],
                  ]}
                />
              ) : (
                <p className="muted">{t.common.notConfigured}</p>
              )}
            </Card>
            <Card title={t.lan.ipv6} span={6} actions={<OnOff on={d.ipv6.enabled} />}>
              <KV
                rows={[
                  [t.lan.subnetId, d.ipv6.subnet_id !== null ? <Mono>{d.ipv6.subnet_id}</Mono> : null],
                  [t.lan.v6Prefix, d.ipv6.prefix ? <Mono>{d.ipv6.prefix}</Mono> : null],
                  [t.lan.v6Router, d.ipv6.router_address ? <Mono>{d.ipv6.router_address}</Mono> : null],
                  [t.lan.ra, d.ipv6.ra ? t.common.enabled : t.common.disabled],
                ]}
              />
              <div style={{ marginTop: 12 }}>
                <Unimplemented title={t.lan.dhcpv6} />
              </div>
            </Card>
            <Card title={t.lan.ntp} span={6} actions={<OnOff on={d.ntp !== null} />}>
              {d.ntp ? (
                <KV
                  rows={[
                    [t.lan.ntpServe, d.ntp.serve_lan ? t.common.yes : t.common.no],
                    [t.lan.ntpServers, <List items={d.ntp.servers} />],
                  ]}
                />
              ) : (
                <p className="muted">{t.common.notConfigured}</p>
              )}
            </Card>
            {d.dhcp && (
              <Card title={t.lan.hosts} flush>
                {d.dhcp.hosts.length === 0 ? (
                  <div className="empty">{t.lan.hostsEmpty}</div>
                ) : (
                  <div className="table-wrap">
                    <table>
                      <thead>
                        <tr>
                          <th>{t.lan.colName}</th>
                          <th>{t.lan.colAddr}</th>
                          <th>{t.lan.colMac}</th>
                        </tr>
                      </thead>
                      <tbody>
                        {d.dhcp.hosts.map((h) => (
                          <tr key={h.mac}>
                            <td>{h.name ?? "—"}</td>
                            <td className="mono">{h.address}</td>
                            <td className="mono">{h.mac}</td>
                          </tr>
                        ))}
                      </tbody>
                    </table>
                  </div>
                )}
              </Card>
            )}
            <Card title={t.lan.segments} flush>
              {d.segments.length === 0 ? (
                <div className="empty">{t.lan.segmentsEmpty}</div>
              ) : (
                <div className="table-wrap">
                  <table>
                    <thead>
                      <tr>
                        <th>{t.lan.colSegName}</th>
                        <th>{t.lan.iface}</th>
                        <th>{t.lan.address}</th>
                        <th>{t.lan.colInternet}</th>
                        <th>{t.lan.colXdp}</th>
                        <th>{t.lan.colInput}</th>
                        <th>{t.lan.colServices}</th>
                      </tr>
                    </thead>
                    <tbody>
                      {d.segments.map((g) => (
                        <tr key={g.name}>
                          <td>{g.name}</td>
                          <td className="mono">{g.iface}</td>
                          <td className="mono">{g.address}</td>
                          <td>{g.internet ? t.common.yes : t.common.no}</td>
                          <td>{g.xdp ? t.common.yes : t.common.no}</td>
                          <td>{g.input_open ? t.lan.inputOpen : t.lan.inputRestricted}</td>
                          <td>{[g.dns && "DNS", g.ntp && "NTP"].filter(Boolean).join("・") || t.common.none}</td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                </div>
              )}
            </Card>
            <Card title={t.lan.routes} span={6} flush>
              {d.routes.length === 0 ? (
                <div className="empty">{t.lan.routesEmpty}</div>
              ) : (
                <table>
                  <thead>
                    <tr>
                      <th>{t.lan.colTo}</th>
                      <th>{t.lan.colVia}</th>
                      <th>{t.lan.iface}</th>
                    </tr>
                  </thead>
                  <tbody>
                    {d.routes.map((r) => (
                      <tr key={r.to}>
                        <td className="mono">{r.to}</td>
                        <td className="mono">{r.via}</td>
                        <td className="mono">{r.iface}</td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              )}
            </Card>
            <Card title={t.lan.localPrefixes} span={6}>
              <List items={d.local_prefixes} />
            </Card>
            <Card title={t.lan.forwardRules} flush>
              {d.forward_rules.length === 0 ? (
                <div className="empty">{t.lan.forwardRulesEmpty}</div>
              ) : (
                <div className="table-wrap">
                  <table>
                    <thead>
                      <tr>
                        <th className="num">#</th>
                        <th>{t.lan.colFrom}</th>
                        <th>{t.lan.colToIf}</th>
                        <th>{t.lan.colSrc}</th>
                        <th>{t.lan.colDst}</th>
                        <th>{t.lan.colProto}</th>
                        <th>{t.lan.colPorts}</th>
                        <th>{t.lan.colAction}</th>
                      </tr>
                    </thead>
                    <tbody>
                      {d.forward_rules.map((r, i) => (
                        <tr key={i}>
                          <td className="num">{i + 1}</td>
                          <td className="mono">{r.from_iface ?? t.lan.any}</td>
                          <td className="mono">{r.to_iface ?? t.lan.any}</td>
                          <td className="mono">{r.src ?? t.lan.any}</td>
                          <td className="mono">{r.dst ?? t.lan.any}</td>
                          <td className="mono">{r.proto ?? t.lan.any}</td>
                          <td className="mono">{r.dports.length > 0 ? r.dports.join(", ") : t.lan.any}</td>
                          <td>{r.accept ? t.lan.accept : t.lan.drop}</td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                </div>
              )}
            </Card>
          </div>
        )}
      </Load>
      <LanEdit />
    </Page>
  );
}
