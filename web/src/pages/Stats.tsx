import { useEffect, useRef, useState } from "react";
import type { Stats } from "../api";
import { t } from "../ja";
import { Card, Load, Page, num, useApi } from "../ui";

type Counter = Stats["counters"][number];

function groupOf(name: string): string {
  if (name.includes("_drop_")) return t.stats.groupDrop;
  if (name.includes("_pass_")) return t.stats.groupPass;
  if (name.includes("_new_")) return t.stats.groupNew;
  if (name === "lan_nat" || name === "lan_nat_shared" || name === "wan_nat" || name === "wan_nat_shared") {
    return t.stats.groupForward;
  }
  return t.stats.groupOther;
}

const order = [t.stats.groupForward, t.stats.groupNew, t.stats.groupDrop, t.stats.groupPass, t.stats.groupOther];

export function StatsPage() {
  const state = useApi<Stats>("stats", 2000);
  const [perCpu, setPerCpu] = useState(false);
  const [hideZero, setHideZero] = useState(true);
  // 前回の値との差から、毎秒の数を出す
  const prev = useRef<{ at: number; totals: Map<string, number> } | null>(null);
  const [rates, setRates] = useState<Map<string, number>>(new Map());

  useEffect(() => {
    const d = state.data;
    if (!d?.available) return;
    const now = performance.now();
    const totals = new Map(d.counters.map((c) => [c.name, c.total]));
    const p = prev.current;
    if (p && now - p.at > 500) {
      const secs = (now - p.at) / 1000;
      const next = new Map<string, number>();
      for (const [name, total] of totals) {
        next.set(name, Math.max(0, total - (p.totals.get(name) ?? total)) / secs);
      }
      setRates(next);
    }
    if (!p || now - p.at > 500) prev.current = { at: now, totals };
  }, [state.data]);

  return (
    <Page
      title={t.stats.title}
      lead={t.stats.lead}
      actions={
        <>
          <label className="check">
            <input type="checkbox" checked={hideZero} onChange={(e) => setHideZero(e.target.checked)} />
            {t.stats.hideZero}
          </label>
          <label className="check">
            <input type="checkbox" checked={perCpu} onChange={(e) => setPerCpu(e.target.checked)} />
            {t.stats.perCpu}
          </label>
        </>
      }
    >
      <Load state={state}>
        {(d) => {
          if (!d.available) {
            return (
              <div className="banner warn">
                {t.stats.unavailable}
                {d.reason && <span className="note">（{d.reason}）</span>}
              </div>
            );
          }
          const groups = new Map<string, Counter[]>();
          for (const c of d.counters) {
            if (hideZero && c.total === 0) continue;
            const g = groupOf(c.name);
            groups.set(g, [...(groups.get(g) ?? []), c]);
          }
          const cpus = Array.from({ length: d.cpus ?? 0 }, (_, i) => i);
          return (
            <div className="grid">
              {order
                .filter((g) => groups.has(g))
                .map((g) => (
                  <Card key={g} title={g} span={perCpu || g === t.stats.groupDrop || g === t.stats.groupPass ? 12 : 6} flush>
                    <div className="table-wrap">
                      <table>
                        <thead>
                          <tr>
                            <th>{t.stats.colName}</th>
                            <th className="num">{t.stats.colTotal}</th>
                            <th className="num">{t.stats.colRate}</th>
                            {perCpu && cpus.map((i) => <th key={i} className="num">{t.stats.colCpu(i)}</th>)}
                          </tr>
                        </thead>
                        <tbody>
                          {groups.get(g)!.map((c) => (
                            <tr key={c.name}>
                              <td>
                                <span className="mono">{c.name}</span>
                                {t.stats.noteFor(c.name) && <div className="note">{t.stats.noteFor(c.name)}</div>}
                              </td>
                              <td className="num">{num(c.total)}</td>
                              <td className="num">{rates.has(c.name) ? num(Math.round(rates.get(c.name)!)) : "—"}</td>
                              {perCpu && c.per_cpu.map((v, i) => <td key={i} className="num">{num(v)}</td>)}
                            </tr>
                          ))}
                        </tbody>
                      </table>
                    </div>
                  </Card>
                ))}
              {groups.size === 0 && <Card><div className="empty">{t.common.noData}</div></Card>}
            </div>
          );
        }}
      </Load>
    </Page>
  );
}
