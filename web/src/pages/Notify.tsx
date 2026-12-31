import type { Notify } from "../api";
import { t } from "../ja";
import { NotifyEdit } from "./NotifyEdit";
import { Card, KV, List, Load, Mono, OnOff, Page, Unimplemented, useApi } from "../ui";

export function NotifyPage() {
  const state = useApi<Notify>("notify");
  return (
    <Page title={t.notify.title} lead={t.notify.lead}>
      <Load state={state}>
        {(d) => (
          <div className="grid">
            <Card title={t.notify.syslog} span={6} actions={<OnOff on={d.syslog !== null} />}>
              {d.syslog ? (
                <KV
                  rows={[
                    [t.notify.server, <Mono>{d.syslog.server}:{d.syslog.port}</Mono>],
                    [t.notify.proto, d.syslog.protocol.toUpperCase()],
                    [t.notify.minLevel, t.notify.minLevelValue(d.syslog.min_level)],
                  ]}
                />
              ) : (
                <p className="muted">{t.notify.syslogOff}</p>
              )}
            </Card>
            <Card title={t.notify.snmp} span={6} actions={<OnOff on={d.snmp !== null} />}>
              {d.snmp ? (
                <>
                  <KV
                    rows={[
                      [t.notify.version, d.snmp.version],
                      [t.notify.listen, <List items={d.snmp.listen} />],
                      [t.notify.allowFrom, <List items={d.snmp.allow_from} />],
                      [t.notify.community, d.snmp.community_set ? t.notify.communitySet : null],
                    ]}
                  />
                  <p className="note" style={{ marginTop: 8 }}>{t.notify.snmpScope}</p>
                </>
              ) : (
                <p className="muted">{t.notify.snmpOff}</p>
              )}
            </Card>
            <Card title={t.notify.events} flush>
              <p className="note" style={{ padding: "10px 14px 0" }}>
                {t.notify.eventsNote}
              </p>
              <div className="table-wrap">
                <table>
                  <thead>
                    <tr>
                      <th>{t.notify.colEvent}</th>
                      <th>{t.notify.colSource}</th>
                      <th>{t.notify.colLevel}</th>
                    </tr>
                  </thead>
                  <tbody>
                    {t.notify.eventList.map(([event, source, level]) => (
                      <tr key={event}>
                        <td>{event}</td>
                        <td>{source}</td>
                        <td className="mono">{level}</td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            </Card>
            <Card>
              <Unimplemented title={t.notify.other} note={t.notify.otherNote} />
            </Card>
          </div>
        )}
      </Load>
      <NotifyEdit />
    </Page>
  );
}
