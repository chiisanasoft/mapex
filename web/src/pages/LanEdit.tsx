// LAN の設定の編集（アドレス、DHCP、固定の割り当て、DNS の中継、IPv6、NTP）。
import type { DhcpHostEdit } from "../api";
import { ApplyBar, FormLoad, ListField, NumField, TextField, Toggle, useConfigForm } from "../config";
import { t } from "../ja";
import { Card } from "../ui";

export function LanEdit() {
  const form = useConfigForm(["lan", "dhcp", "dns", "lan_ipv6", "ntp"]);
  const off = form.disabled;
  return (
    <FormLoad form={form}>
      {(c) => {
        const hosts = c.dhcp.hosts ?? [];
        const setHosts = (next: DhcpHostEdit[]) => form.set("dhcp", "hosts", next.length > 0 ? next : null);
        return (
          <>
            <h2 className="section-title">{t.cfg.edit}</h2>
            <div className="grid">
              <Card title={t.lanEdit.address} span={6}>
                <div className="form">
                  <TextField
                    label={t.lanEdit.addressLabel}
                    value={c.lan.address}
                    onChange={(v) => form.set("lan", "address", v)}
                    error={form.errorFor("lan.address")}
                    hint={t.lanEdit.addressHint}
                    placeholder="192.168.1.1/24"
                    disabled={off}
                  />
                </div>
              </Card>
              <Card title={t.lanEdit.dns} span={6}>
                <div className="form">
                  <Toggle
                    label={t.lanEdit.dnsEnabled}
                    value={c.dns.enabled}
                    onChange={(v) => form.set("dns", "enabled", v)}
                    error={form.errorFor("dns.enabled")}
                    disabled={off}
                  />
                  <ListField
                    label={t.lanEdit.dnsUpstream}
                    value={c.dns.upstream}
                    onChange={(v) => form.set("dns", "upstream", v)}
                    error={form.errorFor("dns.upstream")}
                    hint={t.lanEdit.dnsUpstreamHint}
                    disabled={off}
                  />
                  <Toggle
                    label={t.lanEdit.dnsForRouter}
                    value={c.dns.use_for_router}
                    onChange={(v) => form.set("dns", "use_for_router", v)}
                    error={form.errorFor("dns.use_for_router")}
                    disabled={off}
                  />
                  <ListField
                    label={t.lanEdit.dnsRebindOk}
                    value={c.dns.rebind_ok}
                    onChange={(v) => form.set("dns", "rebind_ok", v)}
                    error={form.errorFor("dns.rebind_ok")}
                    hint={t.lanEdit.dnsRebindOkHint}
                    disabled={off}
                  />
                </div>
              </Card>
              <Card title={t.lanEdit.dhcp} span={6}>
                <div className="form">
                  <Toggle
                    label={t.lanEdit.dhcpEnabled}
                    value={c.dhcp.enabled}
                    onChange={(v) => form.set("dhcp", "enabled", v)}
                    error={form.errorFor("dhcp.enabled")}
                    disabled={off}
                  />
                  <div className="form-row">
                    <TextField
                      label={t.lanEdit.rangeStart}
                      value={c.dhcp.range_start}
                      onChange={(v) => form.set("dhcp", "range_start", v)}
                      error={form.errorFor("dhcp.range_start")}
                      disabled={off}
                    />
                    <TextField
                      label={t.lanEdit.rangeEnd}
                      value={c.dhcp.range_end}
                      onChange={(v) => form.set("dhcp", "range_end", v)}
                      error={form.errorFor("dhcp.range_end")}
                      disabled={off}
                    />
                  </div>
                  <div className="form-row">
                    <NumField
                      label={t.lanEdit.leaseSecs}
                      value={c.dhcp.lease_secs}
                      onChange={(v) => form.set("dhcp", "lease_secs", v)}
                      error={form.errorFor("dhcp.lease_secs")}
                      placeholder="43200"
                      disabled={off}
                    />
                    <TextField
                      label={t.lanEdit.domain}
                      value={c.dhcp.domain}
                      onChange={(v) => form.set("dhcp", "domain", v)}
                      error={form.errorFor("dhcp.domain")}
                      disabled={off}
                    />
                  </div>
                  <TextField
                    label={t.lanEdit.router}
                    value={c.dhcp.router}
                    onChange={(v) => form.set("dhcp", "router", v)}
                    error={form.errorFor("dhcp.router")}
                    hint={t.lanEdit.routerHint}
                    disabled={off}
                  />
                  <ListField
                    label={t.lanEdit.dhcpDns}
                    value={c.dhcp.dns_servers}
                    onChange={(v) => form.set("dhcp", "dns_servers", v)}
                    error={form.errorFor("dhcp.dns_servers")}
                    hint={t.lanEdit.routerHint}
                    disabled={off}
                  />
                </div>
              </Card>
              <Card title={t.lanEdit.other} span={6}>
                <div className="form">
                  <strong>{t.lanEdit.ipv6}</strong>
                  <Toggle
                    label={t.lanEdit.ipv6Enabled}
                    value={c.lan_ipv6.enabled}
                    onChange={(v) => form.set("lan_ipv6", "enabled", v)}
                    error={form.errorFor("lan_ipv6.enabled")}
                    disabled={off}
                  />
                  <Toggle
                    label={t.lanEdit.ipv6Ra}
                    value={c.lan_ipv6.ra}
                    onChange={(v) => form.set("lan_ipv6", "ra", v)}
                    error={form.errorFor("lan_ipv6.ra")}
                    disabled={off}
                  />
                  <NumField
                    label={t.lanEdit.subnetId}
                    value={c.lan_ipv6.subnet_id}
                    onChange={(v) => form.set("lan_ipv6", "subnet_id", v)}
                    error={form.errorFor("lan_ipv6.subnet_id")}
                    hint={t.lanEdit.subnetIdHint}
                    placeholder="1"
                    disabled={off}
                  />
                  <strong style={{ marginTop: 8 }}>{t.lanEdit.ntp}</strong>
                  <Toggle
                    label={t.lanEdit.ntpEnabled}
                    value={c.ntp.enabled}
                    onChange={(v) => form.set("ntp", "enabled", v)}
                    error={form.errorFor("ntp.enabled")}
                    disabled={off}
                  />
                  <Toggle
                    label={t.lanEdit.ntpServeLan}
                    value={c.ntp.serve_lan}
                    fallback
                    onChange={(v) => form.set("ntp", "serve_lan", v)}
                    error={form.errorFor("ntp.serve_lan")}
                    disabled={off}
                  />
                  <Toggle
                    label={t.lanEdit.ntpServeUnsynced}
                    value={c.ntp.serve_unsynced}
                    onChange={(v) => form.set("ntp", "serve_unsynced", v)}
                    error={form.errorFor("ntp.serve_unsynced")}
                    disabled={off}
                  />
                  <ListField
                    label={t.lanEdit.ntpServers}
                    value={c.ntp.servers}
                    onChange={(v) => form.set("ntp", "servers", v)}
                    error={form.errorFor("ntp.servers")}
                    hint={t.lanEdit.ntpServersHint}
                    disabled={off}
                  />
                </div>
              </Card>
              <Card title={t.lanEdit.hosts} flush>
                {form.errorFor("dhcp.hosts") && (
                  <div className="banner err" role="alert" style={{ margin: 12 }}>
                    {form.errorFor("dhcp.hosts")}
                  </div>
                )}
                <div className="table-wrap">
                  <table className="edit-table">
                    <thead>
                      <tr>
                        <th>{t.lanEdit.hostMac}</th>
                        <th>{t.lanEdit.hostAddress}</th>
                        <th>{t.lanEdit.hostName}</th>
                        <th />
                      </tr>
                    </thead>
                    <tbody>
                      {hosts.map((h, i) => {
                        const update = (patch: Partial<DhcpHostEdit>) =>
                          setHosts(hosts.map((x, j) => (j === i ? { ...x, ...patch } : x)));
                        return (
                          <tr key={i}>
                            <td>
                              <input
                                type="text"
                                className="mono"
                                aria-label={t.lanEdit.hostMac}
                                value={h.mac}
                                placeholder="00:00:5e:00:53:01"
                                disabled={off}
                                onChange={(e) => update({ mac: e.target.value })}
                              />
                            </td>
                            <td>
                              <input
                                type="text"
                                className="mono"
                                aria-label={t.lanEdit.hostAddress}
                                value={h.address}
                                disabled={off}
                                onChange={(e) => update({ address: e.target.value })}
                              />
                            </td>
                            <td>
                              <input
                                type="text"
                                aria-label={t.lanEdit.hostName}
                                value={h.name ?? ""}
                                disabled={off}
                                onChange={(e) => update({ name: e.target.value === "" ? null : e.target.value })}
                              />
                            </td>
                            <td className="num">
                              <button type="button" className="btn" disabled={off} onClick={() => setHosts(hosts.filter((_, j) => j !== i))}>
                                {t.lanEdit.hostRemove}
                              </button>
                            </td>
                          </tr>
                        );
                      })}
                      {hosts.length === 0 && (
                        <tr>
                          <td colSpan={4} className="muted">
                            {t.lanEdit.hostsNone}
                          </td>
                        </tr>
                      )}
                    </tbody>
                  </table>
                </div>
                <div style={{ padding: 12 }}>
                  <button type="button" className="btn" disabled={off} onClick={() => setHosts([...hosts, { mac: "", address: "", name: null }])}>
                    {t.lanEdit.hostAdd}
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
