// プロダクトのロゴ：ポートセットのマスを模した 3×3 の図形（塗ったマスは使用中、薄いマスは空き）。
// 形は web/public/favicon.svg・docs/logo.svg と同じにする。色は画面の配色（無彩色）に従う。

/** 使用中のマス（左上から右へ、上から下へ） */
const USED = [true, true, true, true, true, false, true, false, false];

export function Logo(props: { size?: number }) {
  const size = props.size ?? 20;
  return (
    <svg className="logo" width={size} height={size} viewBox="0 0 32 32" aria-hidden="true" focusable="false">
      {USED.map((used, i) => (
        <rect key={i} className={used ? "used" : "free"} x={2 + (i % 3) * 10} y={2 + Math.floor(i / 3) * 10} width={8} height={8} rx={1.5} />
      ))}
    </svg>
  );
}
