// ライト・ダークの切り替え。
// 配色は styles.css の CSS 変数で、<html> の data-theme で切り替わる。グラフは、描く色を CSS 変数から読む。
// そのため data-theme は、React が描画する前に書く（描画の後の useEffect で書くと、
// グラフが切り替えの前のテーマの色を読んでしまう）。

export type Theme = "light" | "dark";

const KEY = "mapex-theme";

/** 保存してあるテーマ。無ければ OS の設定 */
export function initialTheme(): Theme {
  const saved = localStorage.getItem(KEY);
  if (saved === "light" || saved === "dark") return saved;
  return window.matchMedia("(prefers-color-scheme: dark)").matches ? "dark" : "light";
}

/** テーマを画面に反映する。state の更新（描画）より前に呼ぶ */
export function applyTheme(theme: Theme): void {
  document.documentElement.dataset.theme = theme;
}

/** テーマを画面に反映して、保存する */
export function saveTheme(theme: Theme): void {
  applyTheme(theme);
  localStorage.setItem(KEY, theme);
}

/** CSS 変数の、現在のテーマでの値 */
export function cssVar(name: string): string {
  return getComputedStyle(document.documentElement).getPropertyValue(name).trim();
}
