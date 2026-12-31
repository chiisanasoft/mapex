import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
// フォントは同梱する（外部へリクエストを出さない）。欧文と数字だけで、日本語は端末のフォントを使う
import "@fontsource/ibm-plex-sans/latin-400.css";
import "@fontsource/ibm-plex-sans/latin-600.css";
import "@fontsource/ibm-plex-mono/latin-400.css";
import "./styles.css";
import { App } from "./App";

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <App />
  </StrictMode>,
);
