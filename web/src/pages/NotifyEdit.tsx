// 通知の設定の編集（ログの転送、SNMP）。
import { ApplyBar, FormLoad, ListField, NumField, SelectField, TextField, Toggle, useConfigForm } from "../config";
import { t } from "../ja";
import { Card } from "../ui";

const LEVELS = ["emerg", "alert", "crit", "err", "warning", "notice", "info", "debug"];

export function NotifyEdit() {
  const form = useConfigForm(["syslog", "snmp"]);
  const off = form.disabled;
  return (
    <FormLoad form={form}>
      {(c) => (
        <>
          <h2 className="section-title">{t.cfg.edit}</h2>
          <div className="grid">
            <Card title={t.notify.syslog} span={6}>
              <div className="form">
                <Toggle
                  label={t.notifyEdit.syslogEnabled}
                  value={c.syslog.enabled}
                  onChange={(v) => form.set("syslog", "enabled", v)}
                  error={form.errorFor("syslog.enabled")}
                  disabled={off}
                />
                <div className="form-row">
                  <TextField
                    label={t.notifyEdit.server}
                    value={c.syslog.server}
                    onChange={(v) => form.set("syslog", "server", v)}
                    error={form.errorFor("syslog.server")}
                    disabled={off}
                  />
                  <NumField
                    label={t.notifyEdit.port}
                    value={c.syslog.port}
                    onChange={(v) => form.set("syslog", "port", v)}
                    error={form.errorFor("syslog.port")}
                    placeholder="514"
                    disabled={off}
                  />
                </div>
                <SelectField
                  label={t.notifyEdit.minLevel}
                  value={c.syslog.min_level ?? "notice"}
                  options={LEVELS.map((l) => [l, l])}
                  onChange={(v) => form.set("syslog", "min_level", v)}
                  error={form.errorFor("syslog.min_level")}
                  hint={t.notifyEdit.minLevelHint}
                  disabled={off}
                />
              </div>
            </Card>
            <Card title={t.notify.snmp} span={6}>
              <div className="form">
                <Toggle
                  label={t.notifyEdit.snmpEnabled}
                  value={c.snmp.enabled}
                  onChange={(v) => form.set("snmp", "enabled", v)}
                  error={form.errorFor("snmp.enabled")}
                  disabled={off}
                />
                <TextField
                  label={t.notifyEdit.community}
                  value={c.snmp.community ?? null}
                  onChange={(v) => form.set("snmp", "community", v)}
                  error={form.errorFor("snmp.community")}
                  hint={c.snmp.community_set ? t.notifyEdit.communitySetHint : t.notifyEdit.communityUnsetHint}
                  secret
                  disabled={off}
                />
                <ListField
                  label={t.notifyEdit.allowFrom}
                  value={c.snmp.allow_from}
                  onChange={(v) => form.set("snmp", "allow_from", v)}
                  error={form.errorFor("snmp.allow_from")}
                  disabled={off}
                />
                <ListField
                  label={t.notifyEdit.listen}
                  value={c.snmp.listen}
                  onChange={(v) => form.set("snmp", "listen", v)}
                  error={form.errorFor("snmp.listen")}
                  hint={t.notifyEdit.listenHint}
                  disabled={off}
                />
              </div>
            </Card>
          </div>
          <ApplyBar form={form} />
        </>
      )}
    </FormLoad>
  );
}
