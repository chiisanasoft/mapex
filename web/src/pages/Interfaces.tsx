import type { Iface, Interfaces as InterfacesData } from "../api";
import { t } from "../ja";
import { Card, KV, Load, Mono, Page, StatusText, bytes, num, useApi } from "../ui";
import { SegmentsEdit } from "./NetEdit";

function Link(props: { i: Iface }) {
  const { i } = props;
  if (!i.present) return <StatusText tone="err">{t.interfaces.missing}</StatusText>;
  // トンネルにはリンクの状態が無いので、IF があることだけを示す
  const up = i.carrier ?? i.operstate === "UP";
  return <StatusText tone={up ? "ok" : "off"}>{up ? t.interfaces.linkUp : t.interfaces.linkDown}</StatusText>;
}

function Xdp(props: { i: Iface }) {
  const x = props.i.xdp;
  if (!x?.attached) return <span className="muted">{t.interfaces.xdpNone}</span>;
  const mode = t.interfaces.xdpMode[(x.mode ?? "unknown") as keyof typeof t.interfaces.xdpMode] ?? x.mode;
  return (
    <>
      {mode}
      {x.prog_name && <span className="note mono"> {x.prog_name}</span>}
    </>
  );
}

function roleLabel(i: Iface): string {
  const base = t.interfaces.role[i.role];
  return i.role === "segment" && i.detail ? `${base}（${i.detail.name}）` : base;
}

export function Interfaces() {
  const state = useApi<InterfacesData>("interfaces", 5000);
  return (
    <Page title={t.interfaces.title} lead={t.interfaces.lead}>
      <Load state={state}>
        {(d) => (
          <div className="grid">
            {d.error && <div className="banner err c12">{d.error}</div>}
            <Card flush>
              <div className="table-wrap">
                <table>
                  <thead>
                    <tr>
                      <th>{t.interfaces.colRole}</th>
                      <th>{t.interfaces.colLogical}</th>
                      <th>{t.interfaces.colIf}</th>
                      <th>{t.interfaces.colLink}</th>
                      <th className="num">{t.interfaces.colSpeed}</th>
                      <th>{t.interfaces.colDriver}</th>
                      <th>{t.interfaces.colXdp}</th>
                      <th className="num">{t.interfaces.colRx}</th>
                      <th className="num">{t.interfaces.colTx}</th>
                    </tr>
                  </thead>
                  <tbody>
                    {d.interfaces.map((i) => (
                      <tr key={`${i.role}-${i.ifname}`}>
                        <td>{roleLabel(i)}</td>
                        <td className="mono">{i.logical ?? "—"}</td>
                        <td className="mono">{i.ifname}</td>
                        <td><Link i={i} /></td>
                        <td className="num">{i.speed_mbps ? t.interfaces.speed(i.speed_mbps) : "—"}</td>
                        <td className="mono">{i.driver ?? i.kind ?? "—"}</td>
                        <td>{i.present ? <Xdp i={i} /> : "—"}</td>
                        <td className="num">{bytes(i.counters?.rx_bytes)}</td>
                        <td className="num">{bytes(i.counters?.tx_bytes)}</td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            </Card>
            {d.interfaces
              .filter((i) => i.present)
              .map((i) => (
                <Card key={`${i.role}-${i.ifname}`} title={`${roleLabel(i)}　${i.ifname}`} span={6}>
                  <KV
                    rows={[
                      [t.interfaces.colLink, <Link i={i} />],
                      [t.interfaces.colMtu, <Mono>{i.mtu ?? "—"}</Mono>],
                      [t.interfaces.colMac, i.mac ? <Mono>{i.mac}</Mono> : null],
                      [
                        t.interfaces.colAddr,
                        i.addresses && i.addresses.length > 0
                          ? i.addresses.map((a) => (
                              <div key={a.address} className="mono wrap-any">
                                {a.address}/{a.prefix_len}
                              </div>
                            ))
                          : null,
                      ],
                      [
                        t.interfaces.colRx,
                        <Mono>
                          {num(i.counters?.rx_packets)} {t.interfaces.packetsUnit}・{bytes(i.counters?.rx_bytes)}
                        </Mono>,
                      ],
                      [
                        t.interfaces.colTx,
                        <Mono>
                          {num(i.counters?.tx_packets)} {t.interfaces.packetsUnit}・{bytes(i.counters?.tx_bytes)}
                        </Mono>,
                      ],
                      [
                        t.interfaces.colErr,
                        <Mono>
                          rx {num(i.counters?.rx_errors)} / {num(i.counters?.rx_dropped)}・tx {num(i.counters?.tx_errors)} /{" "}
                          {num(i.counters?.tx_dropped)}
                        </Mono>,
                      ],
                    ]}
                  />
                </Card>
              ))}
          </div>
        )}
      </Load>
      <SegmentsEdit />
    </Page>
  );
}
