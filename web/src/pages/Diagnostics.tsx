import { useState } from "react";
import type { FormEvent } from "react";
import { ApiError, api } from "../api";
import type { CommandResult, DnsResult } from "../api";
import { t } from "../ja";
import { Card, Page, errorText } from "../ui";

type Tool = "ping" | "traceroute" | "dns";
const tools: Tool[] = ["ping", "traceroute", "dns"];

function CommandOutput(props: { result: CommandResult }) {
  const r = props.result;
  if (!r.ok) {
    const message = r.error === "tool_missing" ? t.diag.toolMissing(r.tool ?? "") : t.diag.spawnFailed;
    return <div className="banner warn">{message}</div>;
  }
  return (
    <>
      {r.timed_out && <div className="banner warn">{t.diag.timeout(r.timeout_secs ?? 0)}</div>}
      <pre className="output">{r.output || " "}</pre>
      <p className="note mono" style={{ marginTop: 6 }}>
        {r.tool}・{t.diag.exit(r.exit_code)}・{t.diag.elapsed(r.elapsed_ms ?? 0)}
      </p>
    </>
  );
}

function DnsOutput(props: { result: DnsResult }) {
  const r = props.result;
  return (
    <>
      <p className="note mono">{t.diag.dnsServerUsed(r.server)}</p>
      {r.queries.map((q) => (
        <div key={q.type} style={{ marginTop: 10 }}>
          <strong className="mono">{q.type}</strong>{" "}
          {q.ok ? (
            <span className="note mono">
              {q.rcode}・{t.diag.elapsed(q.elapsed_ms ?? 0)}
            </span>
          ) : (
            <span className="note">{q.error}</span>
          )}
          {q.ok &&
            (q.records && q.records.length > 0 ? (
              <div className="table-wrap">
                <table>
                  <thead>
                    <tr>
                      <th>{t.diag.colName}</th>
                      <th>{t.diag.colType}</th>
                      <th className="num">{t.diag.colTtl}</th>
                      <th>{t.diag.colValue}</th>
                    </tr>
                  </thead>
                  <tbody>
                    {q.records.map((rec, i) => (
                      <tr key={i}>
                        <td className="mono">{rec.name}</td>
                        <td className="mono">{rec.type}</td>
                        <td className="num">{rec.ttl}</td>
                        <td className="mono wrap-any">{rec.value}</td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            ) : (
              <p className="muted">{t.diag.noRecords}</p>
            ))}
        </div>
      ))}
    </>
  );
}

export function Diagnostics() {
  const [tool, setTool] = useState<Tool>("ping");
  const [target, setTarget] = useState("");
  const [server, setServer] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [result, setResult] = useState<{ tool: Tool; data: CommandResult | DnsResult } | null>(null);

  // 宛先が空のまま実行しようとしたときに、必須であることを出す（ボタンは、空でも押せる状態にしておく）
  const [missing, setMissing] = useState(false);

  const run = (e: FormEvent) => {
    e.preventDefault();
    if (busy) return;
    if (target.trim() === "") {
      setMissing(true);
      return;
    }
    setBusy(true);
    setError(null);
    setResult(null);
    const body = tool === "dns" ? { target: target.trim(), server: server.trim() || undefined } : { target: target.trim() };
    const current = tool;
    api<CommandResult | DnsResult>(`diagnostics/${tool}`, { method: "POST", body })
      .then((data) => setResult({ tool: current, data }))
      .catch((err) => setError(err instanceof ApiError && err.code === "busy" ? t.diag.busy : errorText(err)))
      .finally(() => setBusy(false));
  };

  return (
    <Page title={t.diag.title} lead={t.diag.lead}>
      <div className="grid">
        <Card>
          <form onSubmit={run}>
            <div className="row">
              <div className="tabs" role="group">
                {tools.map((x) => (
                  <button
                    key={x}
                    type="button"
                    aria-pressed={x === tool}
                    disabled={busy}
                    onClick={() => {
                      setTool(x);
                      setResult(null);
                      setError(null);
                      setMissing(false);
                    }}
                  >
                    {t.diag[x]}
                  </button>
                ))}
              </div>
              <label className={missing ? "field grow invalid" : "field grow"}>
                {tool === "dns" ? t.diag.hostname : t.diag.target}
                <input
                  type="text"
                  aria-invalid={missing || undefined}
                  value={target}
                  maxLength={253}
                  spellCheck={false}
                  autoCapitalize="off"
                  autoComplete="off"
                  onChange={(e) => {
                    setTarget(e.target.value);
                    setMissing(false);
                  }}
                />
              </label>
              {tool === "dns" && (
                <label className="field grow">
                  {t.diag.server}
                  <input
                    type="text"
                    value={server}
                    maxLength={45}
                    spellCheck={false}
                    autoComplete="off"
                    onChange={(e) => setServer(e.target.value)}
                  />
                </label>
              )}
              <button type="submit" className="btn primary" disabled={busy}>
                {busy ? t.diag.running : t.diag.run}
              </button>
            </div>
            {missing && (
              <p className="field-error" role="alert" style={{ marginTop: 6 }}>
                {tool === "dns" ? t.diag.hostnameRequired : t.diag.targetRequired}
              </p>
            )}
          </form>
          <p className="note" style={{ marginTop: 10 }}>
            {tool === "ping" && `${t.diag.pingNote} `}
            {t.diag.routeNote}
          </p>
        </Card>
        {(error || result) && (
          <Card title={t.diag.output}>
            {error && <div className="banner err" role="alert" style={{ margin: 0 }}>{error}</div>}
            {result &&
              (result.tool === "dns" ? (
                <DnsOutput result={result.data as DnsResult} />
              ) : (
                <CommandOutput result={result.data as CommandResult} />
              ))}
          </Card>
        )}
      </div>
    </Page>
  );
}
