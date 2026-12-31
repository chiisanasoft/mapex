// 時系列のグラフ（uPlot）。
import { useEffect, useRef } from "react";
import uPlot from "uplot";
import "uplot/dist/uPlot.min.css";

export interface Series {
  label: string;
  color: string;
  /** 破線にするときの、線と間隔の長さ。色に頼らずに系列を区別するために使う */
  dash?: number[];
  values: (number | null)[];
}

function clock(secs: number, withSeconds: boolean): string {
  const d = new Date(secs * 1000);
  const p = (n: number) => String(n).padStart(2, "0");
  return `${p(d.getHours())}:${p(d.getMinutes())}${withSeconds || d.getSeconds() !== 0 ? `:${p(d.getSeconds())}` : ""}`;
}

function cssVar(name: string): string {
  return getComputedStyle(document.documentElement).getPropertyValue(name).trim();
}

/** #rrggbb の色に、不透明度を付ける（それ以外の形式の色は、塗りなしにする） */
function alpha(color: string, opacity: number): string {
  if (!/^#[0-9a-f]{6}$/i.test(color)) return "transparent";
  return color + Math.round(opacity * 255).toString(16).padStart(2, "0");
}

export function Chart(props: {
  /** 時刻（UNIX 秒） */
  times: number[];
  series: Series[];
  format: (v: number) => string;
  /** 凡例の、時刻の見出し */
  timeLabel: string;
  /** 配色を読み直すための値（ライト・ダークの切り替え） */
  theme: string;
  height?: number;
}) {
  const host = useRef<HTMLDivElement>(null);
  const plot = useRef<uPlot | null>(null);
  const { format, theme } = props;
  const labels = props.series.map((s) => s.label + s.color + (s.dash ?? []).join(",")).join("|");
  const height = props.height ?? 220;

  useEffect(() => {
    const el = host.current;
    if (!el) return;
    const axis = cssVar("--text-3");
    const grid = cssVar("--border");
    const options: uPlot.Options = {
      width: Math.max(el.clientWidth, 200),
      height,
      cursor: { drag: { x: false, y: false } },
      // 凡例の印は、系列の色にする。実線の系列は塗り、破線の系列は破線の枠に薄い塗り
      legend: {
        live: true,
        markers: {
          dash: (u, i) => (u.series[i].dash?.length ? "dashed" : "solid"),
          stroke: (_u, i) => props.series[i - 1]?.color ?? "transparent",
          fill: (u, i) => {
            const color = props.series[i - 1]?.color;
            if (!color) return "transparent";
            return u.series[i].dash?.length ? alpha(color, 0.25) : color;
          },
        },
      },
      scales: { x: { time: true }, y: { range: (_u, _min, max) => [0, Math.max(max * 1.15, 1)] } },
      axes: [
        {
          stroke: axis,
          grid: { stroke: grid, width: 1 },
          ticks: { stroke: grid },
          values: (_u, ticks) => ticks.map((v) => clock(v, false)),
        },
        {
          stroke: axis,
          grid: { stroke: grid, width: 1 },
          ticks: { stroke: grid },
          size: 76,
          values: (_u, ticks) => ticks.map((v) => format(v)),
        },
      ],
      series: [
        { label: props.timeLabel, value: (_u: uPlot, v: number | null) => (v === null || v === undefined ? "—" : clock(v, true)) },
        ...props.series.map((s) => ({
          label: s.label,
          stroke: s.color,
          // 線の下を、系列の色で薄く塗る
          fill: alpha(s.color, 0.1),
          dash: s.dash,
          width: 2,
          points: { show: false },
          value: (_u: uPlot, v: number | null) => (v === null || v === undefined ? "—" : format(v)),
        })),
      ],
    };
    const u = new uPlot(options, [[], ...props.series.map(() => [])] as uPlot.AlignedData, el);
    plot.current = u;
    const observer = new ResizeObserver(() => {
      u.setSize({ width: Math.max(el.clientWidth, 200), height });
    });
    observer.observe(el);
    return () => {
      observer.disconnect();
      u.destroy();
      plot.current = null;
    };
    // 系列の構成・配色が変わったときだけ作り直す
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [labels, theme, height, format]);

  useEffect(() => {
    plot.current?.setData([props.times, ...props.series.map((s) => s.values)] as uPlot.AlignedData);
  });

  return <div className="chart" ref={host} />;
}
