import type { MapInfo } from "../api";
import { t } from "../ja";
import { TimeoutsEdit } from "./SystemEdit";
import { Card, KV, List, Load, Mono, Page, ReadOnlyNote, duration, num, useApi } from "../ui";

export function MapPage() {
  const state = useApi<MapInfo>("map", 10000);
  const secs = (v: number) => `${num(v)} ${t.common.seconds}`;
  return (
    <Page title={t.map.title} lead={t.map.lead}>
      <ReadOnlyNote />
      <Load state={state}>
        {(d) => {
          const c = d.computed;
          const xdpBlocks = c && c.xdp_slots !== null && c.block_size ? Math.floor(c.xdp_slots / c.block_size) : null;
          return (
            <div className="grid">
              <Card title={t.map.computed} span={6}>
                {c ? (
                  <KV
                    rows={[
                      [t.map.ipv4, <Mono>{c.ipv4}</Mono>],
                      [t.map.psid, <Mono>{c.psid}</Mono>],
                      [t.map.ce, <Mono>{c.ce_address}</Mono>],
                      [t.map.br, <Mono>{c.br_address}</Mono>],
                      [t.map.ports, t.map.portsDetail(c.ports, c.block_size, c.block_count)],
                      [t.map.xdpPorts, <Mono>{num(c.xdp_slots)}</Mono>],
                      [t.map.reservedPorts, <Mono>{num(c.reserved_ports)}</Mono>],
                    ]}
                  />
                ) : (
                  <p className="muted">{d.prefix.error ?? t.map.noPrefix}</p>
                )}
              </Card>
              <Card title={t.map.prefix} span={6}>
                <KV
                  rows={[
                    [t.map.source, d.prefix.source === "fixed" ? t.map.sourceFixed : t.map.sourcePd],
                    [t.map.value, d.prefix.value ? <Mono>{d.prefix.value}</Mono> : <span className="muted">{t.map.noPrefix}</span>],
                    [t.map.expires, d.prefix.lease ? duration(d.prefix.lease.expires_in_secs) : null],
                    [t.map.dns, d.prefix.lease ? <List items={d.prefix.lease.dns} /> : null],
                    [t.map.mtu, <Mono>{d.tunnel.mtu}</Mono>],
                    [t.map.mss, <Mono>{d.tunnel.mss}</Mono>],
                  ]}
                />
              </Card>
              {c && (
                <Card title={t.map.ranges} flush>
                  <div className="table-wrap">
                    <table>
                      <thead>
                        <tr>
                          <th className="num">#</th>
                          <th>{t.map.ranges}</th>
                          <th>{t.nat.colKind}</th>
                        </tr>
                      </thead>
                      <tbody>
                        {c.ranges.map(([a, b], i) => (
                          <tr key={a}>
                            <td className="num">{i + 1}</td>
                            <td className="mono">{a}–{b}</td>
                            <td>{xdpBlocks === null ? "—" : i < xdpBlocks ? t.map.rangeXdp : t.map.rangeKernel}</td>
                          </tr>
                        ))}
                      </tbody>
                    </table>
                  </div>
                </Card>
              )}
              <Card title={t.map.rule} span={6}>
                <KV
                  rows={[
                    [t.map.ruleV6, <Mono>{d.rule.ipv6_prefix}</Mono>],
                    [t.map.ruleV4, <Mono>{d.rule.ipv4_prefix}</Mono>],
                    [t.map.eaBits, <Mono>{d.rule.ea_bits}</Mono>],
                    [t.map.psidOffset, <Mono>{d.rule.psid_offset}</Mono>],
                    [t.map.psidLen, <Mono>{d.rule.psid_len ?? "—"}</Mono>],
                    [t.map.endUserLen, <Mono>/{d.rule.end_user_prefix_len ?? "—"}</Mono>],
                    [t.map.br, <Mono>{d.rule.br_address}</Mono>],
                    [t.map.ceFormat, <Mono>{d.rule.ce_address_format}</Mono>],
                  ]}
                />
              </Card>
              <Card title={t.map.nat} span={6}>
                <KV
                  rows={[
                    [t.map.maxShared, <Mono>{num(d.max_shared_conns)}</Mono>],
                    [t.map.tUdp, secs(d.timeouts.udp)],
                    [t.map.tIcmp, secs(d.timeouts.icmp)],
                    [t.map.tTcpEst, secs(d.timeouts.tcp_established)],
                    [t.map.tTcpTrans, secs(d.timeouts.tcp_transitory)],
                    [t.map.tTcpClosed, secs(d.timeouts.tcp_closed)],
                  ]}
                />
              </Card>
            </div>
          );
        }}
      </Load>
      <div className="grid" style={{ marginTop: 16 }}>
        <TimeoutsEdit />
      </div>
    </Page>
  );
}
