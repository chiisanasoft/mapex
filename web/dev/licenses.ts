// 画面に同梱する依存のライセンスの表示。
// node_modules の package.json と LICENSE から、一覧（__THIRD_PARTY__）と全文のファイル（licenses/<名前>.txt）を作る。
// 全文は web/dist に入り、mapex の実行ファイルに埋め込まれる（画面の「システム」→「ライセンス」から開く）。
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import type { Plugin } from "vite";

/** 画面のファイルに入る依存（開発用の依存は入らないので、対象にしない） */
const PACKAGES: { name: string; pkg: string; slug: string }[] = [
  { name: "React", pkg: "react", slug: "react" },
  { name: "React DOM", pkg: "react-dom", slug: "react-dom" },
  { name: "Scheduler（React DOM が使う）", pkg: "scheduler", slug: "scheduler" },
  { name: "uPlot", pkg: "uplot", slug: "uplot" },
  { name: "IBM Plex Sans（フォント）", pkg: "@fontsource/ibm-plex-sans", slug: "ibm-plex-sans" },
  { name: "IBM Plex Mono（フォント）", pkg: "@fontsource/ibm-plex-mono", slug: "ibm-plex-mono" },
];

export interface ThirdParty {
  name: string;
  version: string;
  license: string;
  copyright: string;
  /** 全文のファイル（画面のファイルの場所からの相対パス） */
  file: string;
}

function load(): { list: ThirdParty[]; texts: Map<string, string> } {
  const texts = new Map<string, string>();
  const list = PACKAGES.map(({ name, pkg, slug }) => {
    const dir = fileURLToPath(new URL(`../node_modules/${pkg}/`, import.meta.url));
    const meta = JSON.parse(readFileSync(`${dir}package.json`, "utf8")) as { version: string; license: string };
    const text = readFileSync(`${dir}LICENSE`, "utf8");
    const copyright = text.split("\n").find((l) => l.startsWith("Copyright"));
    // 著作権表示の行が見つからないまま、表示を欠いた画面を作らない
    if (!copyright || !meta.license) throw new Error(`${pkg}: ライセンスか著作権表示を読めない`);
    const file = `licenses/${slug}.txt`;
    texts.set(file, text);
    return { name, version: meta.version, license: meta.license, copyright: copyright.trim(), file };
  });
  return { list, texts };
}

export function licenses(): Plugin {
  const { list, texts } = load();
  return {
    name: "mapex-licenses",
    config: () => ({ define: { __THIRD_PARTY__: JSON.stringify(list) } }),
    generateBundle() {
      for (const [fileName, source] of texts) this.emitFile({ type: "asset", fileName, source });
    },
    // 開発用のサーバーでも、同じ場所で全文を返す
    configureServer(server) {
      server.middlewares.use((req, res, next) => {
        const text = texts.get((req.url ?? "").replace(/^\//, "").split("?")[0]);
        if (text === undefined) return next();
        res.setHeader("content-type", "text/plain; charset=utf-8");
        res.end(text);
      });
    },
  };
}
