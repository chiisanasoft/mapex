import { useMemo, useState } from "react";
import type { NatConn, NatSlot, NatTable, Proto } from "../api";
import { t } from "../ja";
import { Card, Load, Page, duration, num, useApi } from "../ui";

const protos: Proto[] = ["tcp", "udp", "icmp"];

interface RowData {
  key: string;
  port: number | null;
  slot: number;
  kind: "owner" | "shared";
  multi: boolean;
  pinned: boolean;
  conn: NatConn;
}

function cellClass(s: NatSlot): string {
  switch (s.state) {
    case "single":
      return "cell used";
    case "pinned":
      return "cell pinned";
    case "multi":
      return "cell multi";
    case "shared":
      return "cell shared";
    case "orphan":
      return "cell orphan";
    default:
      return "cell";
  }
}

function cellTitle(s: NatSlot): string {
  const label = {
    free: t.nat.legendFree,
    single: t.nat.legendSingle,
    pinned: t.nat.legendPinned,
    multi: t.nat.legendMulti,
    shared: t.nat.legendShared,
    orphan: t.nat.legendOrphan,
  }[s.state];
  const owner = s.owner ? ` ${s.owner.ip}:${s.owner.port}` : "";
  return `${s.port ?? t.nat.slot(s.slot)}：${label}${owner}`;
}

function rowsOf(table: NatTable): RowData[] {
  const rows: RowData[] = [];
  for (const s of table.slots) {
    if (s.owner) {
      rows.push({ key: `o${s.slot}`, port: s.port, slot: s.slot, kind: "owner", multi: s.state === "multi", pinned: s.state === "pinned", conn: s.owner });
    }
    s.shared.forEach((c, i) => {
      rows.push({ key: `s${s.slot}-${i}`, port: s.port, slot: s.slot, kind: "shared", multi: false, pinned: false, conn: c });
    });
  }
  return rows;
}

export function Nat() {
  const [proto, setProto] = useState<Proto>("tcp");
  const [filter, setFilter] = useState("");
  const table = useApi<NatTable>(`nat?proto=${proto}`, 2000);

  const rows = useMemo(() => (table.data?.available ? rowsOf(table.data) : []), [table.data]);
  const shown = useMemo(() => {
    const f = filter.trim();
    if (!f) return rows;
    return rows.filter((r) =>
      [`${r.conn.ip}:${r.conn.port}`, `${r.conn.remote_ip}:${r.conn.remote_port}`, String(r.port ?? "")].some((x) =>
        x.includes(f),
      ),
    );
  }, [rows, filter]);

  return (
    <Page
      title={t.nat.title}
      lead={t.nat.lead}
      actions={
        <div className="tabs" role="group">
          {protos.map((p) => (
            <button key={p} type="button" aria-pressed={p === proto} onClick={() => setProto(p)}>
              {p.toUpperCase()}
            </button>
          ))}
        </div>
      }
    >
      <Load state={table}>
        {(d) =>
          !d.available ? (
            <div className="banner warn">
              {t.overview.runStopped}
              {d.reason && <span className="note">（{d.reason}）</span>}
            </div>
          ) : (
            <div className="grid">
              <Card title={t.nat.portGrid} span={5}>
                <div className={`portgrid ${d.proto}`}>
                  {d.slots.map((s) => (
                    <div key={s.slot} className={cellClass(s)} title={cellTitle(s)} />
                  ))}
                  {d.reserved.map((r) => (
                    <div key={r.slot} className="cell reserved" title={`${r.port ?? ""}：${t.nat.legendReserved}`} />
                  ))}
                </div>
                <div className={`legend portgrid-legend`}>
                  <span><i className="cell" />{t.nat.legendFree}</span>
                  <span className={`portgrid ${d.proto}`} style={{ display: "inline-flex" }}><i className="cell used" />{t.nat.legendSingle}</span>
                  <span className={`portgrid ${d.proto}`} style={{ display: "inline-flex" }}><i className="cell multi" />{t.nat.legendMulti}</span>
                  <span className={`portgrid ${d.proto}`} style={{ display: "inline-flex" }}><i className="cell pinned" />{t.nat.legendPinned}</span>
                  <span className={`portgrid ${d.proto}`} style={{ display: "inline-flex" }}><i className="cell shared" />{t.nat.legendShared}</span>
                  <span className={`portgrid ${d.proto}`} style={{ display: "inline-flex" }}><i className="cell orphan" />{t.nat.legendOrphan}</span>
                  <span><i className="cell reserved" />{t.nat.legendReserved}</span>
                </div>
              </Card>
              <Card span={7}>
                <div className="grid">
                  <div className="c6">
                    <div className="stat-label">{t.nat.used}</div>
                    <div className="stat-value">
                      {num(d.summary?.used)}
                      <small>/ {num(d.xdp_slots)}</small>
                    </div>
                  </div>
                  <div className="c6">
                    <div className="stat-label">{t.nat.conns}</div>
                    <div className="stat-value">{num(d.summary?.conns)}</div>
                  </div>
                  <div className="c6">
                    <div className="stat-label">{t.nat.sharedPorts}</div>
                    <div className="stat-value">{num(d.summary?.shared_ports)}</div>
                  </div>
                  <div className="c6">
                    <div className="stat-label">{t.nat.sharedConns}</div>
                    <div className="stat-value">{num(d.summary?.shared_conns)}</div>
                  </div>
                </div>
                <p className="note" style={{ marginTop: 12 }}>{t.nat.noPacketCount}</p>
                {d.proto === "icmp" && <p className="note">{t.nat.icmpNote}</p>}
              </Card>
              <Card
                title={t.nat.table}
                flush
                actions={
                  <div className="row" style={{ alignItems: "center" }}>
                    <span className="note">{t.nat.shown(shown.length, rows.length)}</span>
                    <input
                      type="search"
                      placeholder={t.nat.filter}
                      aria-label={t.nat.filter}
                      value={filter}
                      onChange={(e) => setFilter(e.target.value)}
                    />
                  </div>
                }
              >
                {shown.length === 0 ? (
                  <div className="empty">{t.nat.empty}</div>
                ) : (
                  <div className="table-wrap" style={{ maxHeight: 560, overflowY: "auto" }}>
                    <table>
                      <thead>
                        <tr>
                          <th className="num">{t.nat.colPort}</th>
                          <th>{t.nat.colInner}</th>
                          <th>{t.nat.colRemote}</th>
                          <th>{t.nat.colKind}</th>
                          {d.proto === "tcp" && <th>{t.nat.colTcp}</th>}
                          <th className="num">{t.nat.colIdle}</th>
                          <th>{t.nat.colIface}</th>
                        </tr>
                      </thead>
                      <tbody>
                        {shown.map((r) => (
                          <tr key={r.key}>
                            <td className="num">{r.port ?? t.nat.slot(r.slot)}</td>
                            <td className="mono">{r.conn.ip}:{r.conn.port}</td>
                            <td className="mono">
                              {r.pinned ? t.nat.remoteAny : `${r.conn.remote_ip}:${r.conn.remote_port}`}
                              {r.multi && <span className="note"> {t.nat.remoteFirst}</span>}
                            </td>
                            <td>
                              {r.pinned ? t.nat.kindPinned : r.kind === "owner" ? t.nat.kindOwner : t.nat.kindShared}
                              {r.multi && <span className="note">・{t.nat.stateMulti}</span>}
                            </td>
                            {d.proto === "tcp" && <td>{r.conn.tcp ? t.nat.tcp[r.conn.tcp] : "—"}</td>}
                            <td className="num">{r.pinned ? t.nat.noExpiry : duration(r.conn.idle_secs)}</td>
                            <td className="mono">{r.conn.iface ?? "—"}</td>
                          </tr>
                        ))}
                      </tbody>
                    </table>
                  </div>
                )}
              </Card>
            </div>
          )
        }
      </Load>
    </Page>
  );
}
