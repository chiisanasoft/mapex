import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";
import { licenses } from "./dev/licenses.ts";
import { mockApi } from "./dev/mock.ts";

// MAPEX_MOCK=1 のときは、仮の API（dev/mock.ts）で画面だけを動かす。
// 開発時は、API を testbed などで動かした mapex serve へ中継する（例：MAPEX_API=https://192.168.1.1:8443）
const api = process.env.MAPEX_API;

export default defineConfig({
  plugins: [react(), licenses(), ...(process.env.MAPEX_MOCK === "1" ? [mockApi()] : [])],
  build: {
    outDir: "dist",
    emptyOutDir: true,
    // 画面は外部へリクエストを出さない。ファイルはすべて同梱する
    assetsInlineLimit: 0,
    chunkSizeWarningLimit: 800,
  },
  // MAPEX_MOCK=1 npm run preview：mapex serve と同じ CSP で、ビルドした画面を確認する
  preview: {
    headers: {
      "content-security-policy":
        "default-src 'self'; img-src 'self' data:; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'",
      "x-content-type-options": "nosniff",
    },
  },
  server: api ? { proxy: { "/api": { target: api, secure: false, changeOrigin: false } } } : undefined,
});
