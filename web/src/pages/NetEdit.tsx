// セグメント・静的経路・セグメント間の規則の編集（表の配列。一覧の全体を保留に登録する）。
import { useEffect, useState } from "react";
import type { ConfigListSection, ForwardRuleEdit, IfaceChoices, RouteEdit, SegmentEdit } from "../api";
import { api } from "../api";
import { ApplyBar, type ConfigForm, FormLoad, useConfigForm } from "../config";
import { t } from "../ja";
import { Card } from "../ui";

/** 一覧のエラー（行と項目を付けて、表の下に並べる）。 */
export function ListErrors(props: { form: ConfigForm; section: ConfigListSection }) {
  const errors = props.form.errorsUnder(props.section);
  if (errors.length === 0) return null;
  return (
    <div className="banner err" role="alert" style={{ margin: 12, display: "block" }}>
      {errors.map((e, i) => {
        const m = /^\w+\[(\d+)\](?:\.(\w+))?$/.exec(e.path ?? "");
        const where = m ? `${t.netEdit.rowNo(Number(m[1]) + 1)}${m[2] ? ` ${m[2]}` : ""}：` : "";
        return (
          <div key={i}>
            {where}
            {e.message}
          </div>
        );
      })}
    </div>
  );
}

function cellClass(form: ConfigForm, path: string): string | undefined {
  return form.errorFor(path) ? "invalid" : undefined;
}

/** 既定（null）・はい・いいえの選択。 */
function TriState(props: { value: boolean | null; auto: string; label: string; disabled: boolean; onChange: (v: boolean | null) => void }) {
  return (
    <select
      aria-label={props.label}
      value={props.value === null ? "" : props.value ? "true" : "false"}
      disabled={props.disabled}
      onChange={(e) => props.onChange(e.target.value === "" ? null : e.target.value === "true")}
    >
      <option value="">{props.auto}</option>
      <option value="true">{t.netEdit.yes}</option>
      <option value="false">{t.netEdit.no}</option>
    </select>
  );
}

/** ポート番号の一覧（カンマか空白で区切る）。入力の途中は文字列で持ち、欄を離れたときに値にする。 */
function PortsInput(props: { value: number[] | null; disabled: boolean; onChange: (v: number[] | null) => void }) {
  const shown = (props.value ?? []).join(", ");
  const [text, setText] = useState(shown);
  useEffect(() => setText(shown), [shown]);
  return (
    <input
      type="text"
      className="mono"
      aria-label={t.netEdit.ruleDport}
      value={text}
      placeholder={t.netEdit.all}
      disabled={props.disabled}
      onChange={(e) => setText(e.target.value)}
      onBlur={() => {
        const parts = text.split(/[\s,]+/).filter((p) => p !== "");
        // 数として読めないものは NaN ではなく 0 にして、検査のエラーにする
        const ports = parts.map((p) => (/^\d+$/.test(p) ? Number(p) : 0));
        props.onChange(ports.length > 0 ? ports : null);
      }}
    />
  );
}

/** セグメントと静的経路（インターフェースの画面）。 */
export function SegmentsEdit() {
  const form = useConfigForm(["segments", "routes"]);
  const [choices, setChoices] = useState<IfaceChoices["ifaces"]>([]);
  useEffect(() => {
    api<IfaceChoices>("interfaces/choices")
      .then((d) => setChoices(d.ifaces))
      .catch(() => setChoices([]));
  }, []);
  const off = form.disabled;
  return (
    <FormLoad form={form}>
      {(c) => {
        const segments = c.segments;
        const routes = c.routes;
        const setSegments = (next: SegmentEdit[]) => form.setList("segments", next);
        const setRoutes = (next: RouteEdit[]) => form.setList("routes", next);
        // IF の候補：役割のある IF（WAN・LAN・管理用など）と、ほかの行が使っている IF は選べない
        const ifaceOptions = (current: string, row: number) => {
          const used = new Set(segments.filter((_, j) => j !== row).map((s) => s.iface));
          const list = choices.filter((i) => i.role === null && !used.has(i.name) && !(i.logical && used.has(i.logical)));
          const known = list.some((i) => i.name === current);
          return { list, extra: current !== "" && !known ? current : null };
        };
        return (
          <>
            <h2 className="section-title">{t.cfg.edit}</h2>
            <div className="grid">
              <Card title={t.netEdit.segments} flush>
                <p className="note" style={{ padding: "10px 14px 0" }}>
                  {t.netEdit.segmentsNote}
                </p>
                <ListErrors form={form} section="segments" />
                <div className="table-wrap">
                  <table className="edit-table">
                    <thead>
                      <tr>
                        <th>{t.netEdit.segName}</th>
                        <th>{t.netEdit.segIface}</th>
                        <th>{t.netEdit.segAddress}</th>
                        <th>{t.netEdit.segInternet}</th>
                        <th>{t.netEdit.segXdp}</th>
                        <th>{t.netEdit.segInput}</th>
                        <th>{t.netEdit.segServices}</th>
                        <th />
                      </tr>
                    </thead>
                    <tbody>
                      {segments.map((s, i) => {
                        const update = (patch: Partial<SegmentEdit>) => setSegments(segments.map((x, j) => (j === i ? { ...x, ...patch } : x)));
                        const at = `segments[${i}]`;
                        const options = ifaceOptions(s.iface, i);
                        const services = s.services ?? [];
                        const toggleService = (name: "dns" | "ntp", on: boolean) => {
                          const next = (["dns", "ntp"] as const).filter((n) => (n === name ? on : services.includes(n)));
                          update({ services: next.length > 0 ? next : null });
                        };
                        return (
                          <tr key={i}>
                            <td className={cellClass(form, `${at}.name`)}>
                              <input type="text" className="mono" aria-label={t.netEdit.segName} value={s.name} disabled={off} onChange={(e) => update({ name: e.target.value })} />
                            </td>
                            <td className={cellClass(form, `${at}.iface`)}>
                              <select aria-label={t.netEdit.segIface} className="mono" value={s.iface} disabled={off} onChange={(e) => update({ iface: e.target.value })}>
                                <option value="">{t.netEdit.choose}</option>
                                {options.extra && <option value={options.extra}>{options.extra}</option>}
                                {options.list.map((o) => (
                                  <option key={o.name} value={o.name}>
                                    {o.name}
                                    {o.logical ? `（${o.logical}）` : ""}
                                    {o.physical ? "" : t.netEdit.virtualIf}
                                  </option>
                                ))}
                              </select>
                            </td>
                            <td className={cellClass(form, `${at}.address`)}>
                              <input
                                type="text"
                                className="mono"
                                aria-label={t.netEdit.segAddress}
                                value={s.address}
                                placeholder="198.51.100.1/30"
                                disabled={off}
                                onChange={(e) => update({ address: e.target.value })}
                              />
                            </td>
                            <td className={cellClass(form, `${at}.internet`)}>
                              <TriState label={t.netEdit.segInternet} auto={t.netEdit.autoYes} value={s.internet} disabled={off} onChange={(v) => update({ internet: v })} />
                            </td>
                            <td className={cellClass(form, `${at}.xdp`)}>
                              <TriState label={t.netEdit.segXdp} auto={t.netEdit.autoXdp} value={s.xdp} disabled={off} onChange={(v) => update({ xdp: v })} />
                            </td>
                            <td className={cellClass(form, `${at}.input`)}>
                              <select
                                aria-label={t.netEdit.segInput}
                                value={s.input ?? "restricted"}
                                disabled={off}
                                onChange={(e) => update({ input: e.target.value === "open" ? "open" : null })}
                              >
                                <option value="restricted">{t.netEdit.inputRestricted}</option>
                                <option value="open">{t.netEdit.inputOpen}</option>
                              </select>
                            </td>
                            <td className={cellClass(form, `${at}.services`)}>
                              {(["dns", "ntp"] as const).map((name) => (
                                <label key={name} className="check">
                                  <input type="checkbox" checked={services.includes(name)} disabled={off} onChange={(e) => toggleService(name, e.target.checked)} />
                                  {name.toUpperCase()}
                                </label>
                              ))}
                            </td>
                            <td className="num">
                              <button type="button" className="btn" disabled={off} onClick={() => setSegments(segments.filter((_, j) => j !== i))}>
                                {t.netEdit.remove}
                              </button>
                            </td>
                          </tr>
                        );
                      })}
                      {segments.length === 0 && (
                        <tr>
                          <td colSpan={8} className="muted">
                            {t.netEdit.segmentsNone}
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
                    disabled={off}
                    onClick={() => setSegments([...segments, { name: "", iface: "", address: "", internet: null, xdp: null, input: null, services: null }])}
                  >
                    {t.netEdit.segmentAdd}
                  </button>
                </div>
              </Card>
              <Card title={t.netEdit.routes} flush>
                <p className="note" style={{ padding: "10px 14px 0" }}>
                  {t.netEdit.routesNote}
                </p>
                <ListErrors form={form} section="routes" />
                <div className="table-wrap">
                  <table className="edit-table">
                    <thead>
                      <tr>
                        <th>{t.netEdit.routeTo}</th>
                        <th>{t.netEdit.routeVia}</th>
                        <th />
                      </tr>
                    </thead>
                    <tbody>
                      {routes.map((r, i) => {
                        const update = (patch: Partial<RouteEdit>) => setRoutes(routes.map((x, j) => (j === i ? { ...x, ...patch } : x)));
                        return (
                          <tr key={i}>
                            <td className={cellClass(form, `routes[${i}].to`)}>
                              <input type="text" className="mono" aria-label={t.netEdit.routeTo} value={r.to} placeholder="198.51.100.128/25" disabled={off} onChange={(e) => update({ to: e.target.value })} />
                            </td>
                            <td className={cellClass(form, `routes[${i}].via`)}>
                              <input type="text" className="mono" aria-label={t.netEdit.routeVia} value={r.via} placeholder="198.51.100.2" disabled={off} onChange={(e) => update({ via: e.target.value })} />
                            </td>
                            <td className="num">
                              <button type="button" className="btn" disabled={off} onClick={() => setRoutes(routes.filter((_, j) => j !== i))}>
                                {t.netEdit.remove}
                              </button>
                            </td>
                          </tr>
                        );
                      })}
                      {routes.length === 0 && (
                        <tr>
                          <td colSpan={3} className="muted">
                            {t.netEdit.routesNone}
                          </td>
                        </tr>
                      )}
                    </tbody>
                  </table>
                </div>
                <div style={{ padding: 12 }}>
                  <button type="button" className="btn" disabled={off} onClick={() => setRoutes([...routes, { to: "", via: "" }])}>
                    {t.netEdit.routeAdd}
                  </button>
                </div>
              </Card>
            </div>
            <ApplyBar form={form} />
          </>
        );
      }}
    </FormLoad>
  );
}

/** セグメント間の規則（ファイアウォールの画面）。書いた順に評価するので、並べ替えができる。 */
export function ForwardRulesEdit() {
  const form = useConfigForm(["forward_rules"]);
  const off = form.disabled;
  return (
    <FormLoad form={form}>
      {(c) => {
        const rules = c.forward_rules;
        const setRules = (next: ForwardRuleEdit[]) => form.setList("forward_rules", next);
        // from・to に書ける名前：家の LAN と、セグメント（保留を含む、現在の設定のもの）
        const names = ["lan", ...c.segments.map((s) => s.name).filter((n) => n !== "")];
        const move = (i: number, by: number) => {
          const next = [...rules];
          const [row] = next.splice(i, 1);
          next.splice(i + by, 0, row);
          setRules(next);
        };
        const nameSelect = (label: string, value: string, onChange: (v: string) => void) => (
          <select aria-label={label} className="mono" value={value} disabled={off} onChange={(e) => onChange(e.target.value)}>
            <option value="">{t.netEdit.choose}</option>
            {!names.includes(value) && value !== "" && <option value={value}>{value}</option>}
            {names.map((n) => (
              <option key={n} value={n}>
                {n === "lan" ? t.netEdit.lanName : n}
              </option>
            ))}
          </select>
        );
        return (
          <Card title={t.netEdit.rules} flush>
            <p className="note" style={{ padding: "10px 14px 0" }}>
              {c.segments.length === 0 ? t.netEdit.rulesNeedSegments : t.netEdit.rulesNote}
            </p>
            <ListErrors form={form} section="forward_rules" />
            <div className="table-wrap">
              <table className="edit-table">
                <thead>
                  <tr>
                    <th>#</th>
                    <th>{t.netEdit.ruleFrom}</th>
                    <th>{t.netEdit.ruleTo}</th>
                    <th>{t.netEdit.ruleSrc}</th>
                    <th>{t.netEdit.ruleDst}</th>
                    <th>{t.netEdit.ruleProto}</th>
                    <th>{t.netEdit.ruleDport}</th>
                    <th>{t.netEdit.ruleAction}</th>
                    <th />
                  </tr>
                </thead>
                <tbody>
                  {rules.map((r, i) => {
                    const update = (patch: Partial<ForwardRuleEdit>) => setRules(rules.map((x, j) => (j === i ? { ...x, ...patch } : x)));
                    const at = `forward_rules[${i}]`;
                    const ports = r.proto === "tcp" || r.proto === "udp";
                    return (
                      <tr key={i}>
                        <td className="mono">{i + 1}</td>
                        <td className={cellClass(form, `${at}.from`)}>{nameSelect(t.netEdit.ruleFrom, r.from, (v) => update({ from: v }))}</td>
                        <td className={cellClass(form, `${at}.to`)}>{nameSelect(t.netEdit.ruleTo, r.to, (v) => update({ to: v }))}</td>
                        <td className={cellClass(form, `${at}.src`)}>
                          <input type="text" className="mono" aria-label={t.netEdit.ruleSrc} value={r.src ?? ""} placeholder={t.netEdit.all} disabled={off} onChange={(e) => update({ src: e.target.value === "" ? null : e.target.value })} />
                        </td>
                        <td className={cellClass(form, `${at}.dst`)}>
                          <input type="text" className="mono" aria-label={t.netEdit.ruleDst} value={r.dst ?? ""} placeholder={t.netEdit.all} disabled={off} onChange={(e) => update({ dst: e.target.value === "" ? null : e.target.value })} />
                        </td>
                        <td className={cellClass(form, `${at}.proto`)}>
                          <select
                            aria-label={t.netEdit.ruleProto}
                            value={r.proto ?? ""}
                            disabled={off}
                            onChange={(e) => {
                              const proto = (e.target.value === "" ? null : e.target.value) as ForwardRuleEdit["proto"];
                              // ポートは、TCP・UDP のときだけ
                              update({ proto, dport: proto === "tcp" || proto === "udp" ? r.dport : null });
                            }}
                          >
                            <option value="">{t.netEdit.all}</option>
                            <option value="tcp">TCP</option>
                            <option value="udp">UDP</option>
                            <option value="icmp">ICMP</option>
                          </select>
                        </td>
                        <td className={cellClass(form, `${at}.dport`)}>
                          {ports ? <PortsInput value={r.dport} disabled={off} onChange={(v) => update({ dport: v })} /> : <span className="muted">—</span>}
                        </td>
                        <td className={cellClass(form, `${at}.action`)}>
                          <select aria-label={t.netEdit.ruleAction} value={r.action ?? "accept"} disabled={off} onChange={(e) => update({ action: e.target.value === "drop" ? "drop" : null })}>
                            <option value="accept">{t.netEdit.accept}</option>
                            <option value="drop">{t.netEdit.drop}</option>
                          </select>
                        </td>
                        <td className="num nowrap">
                          <button type="button" className="btn" aria-label={t.netEdit.moveUp} title={t.netEdit.moveUp} disabled={off || i === 0} onClick={() => move(i, -1)}>
                            ↑
                          </button>{" "}
                          <button type="button" className="btn" aria-label={t.netEdit.moveDown} title={t.netEdit.moveDown} disabled={off || i === rules.length - 1} onClick={() => move(i, 1)}>
                            ↓
                          </button>{" "}
                          <button type="button" className="btn" disabled={off} onClick={() => setRules(rules.filter((_, j) => j !== i))}>
                            {t.netEdit.remove}
                          </button>
                        </td>
                      </tr>
                    );
                  })}
                  {rules.length === 0 && (
                    <tr>
                      <td colSpan={9} className="muted">
                        {t.netEdit.rulesNone}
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
                disabled={off || c.segments.length === 0}
                onClick={() => setRules([...rules, { from: "", to: "", src: null, dst: null, proto: null, dport: null, action: null }])}
              >
                {t.netEdit.ruleAdd}
              </button>
            </div>
            <div style={{ padding: "0 12px 12px" }}>
              <ApplyBar form={form} />
            </div>
          </Card>
        );
      }}
    </FormLoad>
  );
}
