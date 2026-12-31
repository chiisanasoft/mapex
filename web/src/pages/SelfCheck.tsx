import { useCallback, useEffect, useRef, useState } from "react";
import { ApiError, api } from "../api";
import type { CheckItem, CheckLevel, CheckResult, SelfCheck } from "../api";
import { t } from "../ja";
import { Card, Page, StatusText, dateTime, errorText } from "../ui";
import type { Tone } from "../ui";

export const levelTone: Record<CheckLevel, Tone> = { ok: "ok", warn: "warn", err: "err", unknown: "off" };

/** 結果の中で、最も重い状態（異常→注意→確認できない→正常）。 */
export function worstLevel(r: CheckResult): CheckLevel {
  if (r.counts.err > 0) return "err";
  if (r.counts.warn > 0) return "warn";
  if (r.counts.unknown > 0) return "unknown";
  return "ok";
}

/** 理由と対処を、最初から開いておく項目（注意・異常）。 */
function openByDefault(r: CheckResult): Set<string> {
  const ids = r.groups.flatMap((g) => g.items.filter((i) => i.level === "warn" || i.level === "err").map((i) => i.id));
  return new Set(ids);
}

function Detail(props: { item: CheckItem }) {
  const { item } = props;
  return (
    <div className="check-detail">
      <div className="stat-label">{t.selfcheck.reasons}</div>
      <ul className="check-reasons">
        {item.reasons.map((r, i) => (
          <li key={i}>
            {r.level !== "ok" && <span className={`check-mark ${r.level}`}>{t.selfcheck.level[r.level]}</span>}
            {r.text}
          </li>
        ))}
      </ul>
      {item.actions.length > 0 && (
        <>
          <div className="stat-label" style={{ marginTop: 10 }}>{t.selfcheck.actions}</div>
          <ul className="check-reasons">
            {item.actions.map((a, i) => (
              <li key={i}>{a}</li>
            ))}
          </ul>
        </>
      )}
    </div>
  );
}

export function SelfCheckPage() {
  const [result, setResult] = useState<CheckResult | null>(null);
  const [running, setRunning] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [open, setOpen] = useState<Set<string>>(new Set());
  const alive = useRef(true);

  const show = useCallback((r: CheckResult | null) => {
    if (!alive.current) return;
    setResult(r);
    if (r) setOpen(openByDefault(r));
  }, []);

  // ほかの実行（別の画面、開き直す前の実行）が終わるのを待って、その結果を表示する
  const wait = useCallback(async () => {
    for (;;) {
      await new Promise((resolve) => window.setTimeout(resolve, 1000));
      if (!alive.current) return;
      const s = await api<SelfCheck>("selfcheck", { background: true });
      if (!s.running) {
        show(s.result);
        return;
      }
    }
  }, [show]);

  const run = useCallback(async () => {
    setRunning(true);
    setError(null);
    try {
      const s = await api<SelfCheck>("selfcheck", { method: "POST" });
      show(s.result);
    } catch (e) {
      if (e instanceof ApiError && e.code === "busy") {
        try {
          await wait();
        } catch (e2) {
          if (alive.current) setError(errorText(e2));
        }
      } else if (alive.current) {
        setError(errorText(e));
      }
    } finally {
      if (alive.current) setRunning(false);
    }
  }, [show, wait]);

  // 画面を開いたら、1 回実行する
  useEffect(() => {
    alive.current = true;
    void run();
    return () => {
      alive.current = false;
    };
  }, [run]);

  const toggle = (id: string) =>
    setOpen((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  const allIds = result ? result.groups.flatMap((g) => g.items.map((i) => i.id)) : [];
  const allOpen = allIds.length > 0 && allIds.every((id) => open.has(id));

  return (
    <Page
      title={t.selfcheck.title}
      lead={t.selfcheck.lead}
      actions={
        <>
          {result && (
            <>
              <a className="btn" href="/api/v1/selfcheck/report?format=text" download="mapex-selfcheck.txt">
                {t.selfcheck.downloadText}
              </a>
              <a className="btn" href="/api/v1/selfcheck/report?format=json" download="mapex-selfcheck.json">
                {t.selfcheck.downloadJson}
              </a>
            </>
          )}
          <button type="button" className="btn primary" onClick={() => void run()} disabled={running}>
            {running ? t.selfcheck.running : t.selfcheck.rerun}
          </button>
        </>
      }
    >
      {error && <div className="banner err">{error}</div>}
      {!result && running && <div className="banner">{t.selfcheck.firstRun}</div>}
      {!result && !running && !error && <div className="banner">{t.selfcheck.noResult}</div>}
      {result && (
        <div className="grid">
          <Card span={12}>
            <div className="check-counts" role="status">
              {(["err", "warn", "unknown", "ok"] as CheckLevel[]).map((l) => (
                <div key={l}>
                  <div className="stat-label">
                    <StatusText tone={levelTone[l]}>{t.selfcheck.level[l]}</StatusText>
                  </div>
                  <div className="stat-value">{result.counts[l]}</div>
                </div>
              ))}
            </div>
            <p className="note" style={{ marginTop: 8 }}>
              {t.selfcheck.ranAt(dateTime(result.ran_at_unix * 1000), (result.elapsed_ms / 1000).toFixed(1))}
              {running && `・${t.selfcheck.rerunning}`}
            </p>
            {result.timed_out && (
              <div className="banner warn" style={{ marginTop: 10, marginBottom: 0 }}>
                {t.selfcheck.timedOut(result.limit_secs)}
              </div>
            )}
          </Card>

          {result.groups.map((g, gi) => (
            <Card
              key={g.id}
              title={g.title}
              span={12}
              flush
              actions={
                gi === 0 ? (
                  <button
                    type="button"
                    className="btn quiet"
                    onClick={() => setOpen(allOpen ? new Set() : new Set(allIds))}
                  >
                    {allOpen ? t.selfcheck.closeAll : t.selfcheck.openAll}
                  </button>
                ) : undefined
              }
            >
              <div className="table-wrap">
                <table className="check-table">
                  <thead>
                    <tr>
                      <th>{t.selfcheck.colLevel}</th>
                      <th>{t.selfcheck.colItem}</th>
                      <th>{t.selfcheck.colSummary}</th>
                      <th />
                    </tr>
                  </thead>
                  <tbody>
                    {g.items.map((item) => {
                      const isOpen = open.has(item.id);
                      return [
                        <tr key={item.id} className={isOpen ? "check-open" : undefined}>
                          <td>
                            <StatusText tone={levelTone[item.level]}>{t.selfcheck.level[item.level]}</StatusText>
                          </td>
                          <td className="check-title">{item.title}</td>
                          <td>{item.summary}</td>
                          <td className="num">
                            <button
                              type="button"
                              className="btn quiet"
                              aria-expanded={isOpen}
                              aria-controls={`check-${item.id}`}
                              onClick={() => toggle(item.id)}
                            >
                              {isOpen ? t.selfcheck.close : t.selfcheck.detail}
                            </button>
                          </td>
                        </tr>,
                        isOpen && (
                          <tr key={`${item.id}-detail`} id={`check-${item.id}`} className="check-detail-row">
                            <td />
                            <td colSpan={3}>
                              <Detail item={item} />
                            </td>
                          </tr>
                        ),
                      ];
                    })}
                  </tbody>
                </table>
              </div>
            </Card>
          ))}
          <p className="note c12">{t.selfcheck.note}</p>
        </div>
      )}
    </Page>
  );
}
