import path from "node:path";
import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";
import wasm from "vite-plugin-wasm";

const repoRoot = path.resolve(import.meta.dirname, "../..");
const appWebPkgEnv = process.env.SR2_APP_WEB_PKG;
const appWebPkg = appWebPkgEnv
  ? path.resolve(repoRoot, appWebPkgEnv)
  : path.resolve(repoRoot, "crates/app-web/pkg");

export default defineConfig({
  plugins: [react(), wasm()],
  build: {
    target: "esnext",
  },
  resolve: {
    alias: {
      "@sr2/app-web": path.resolve(appWebPkg, "sr2_app_web.js"),
      "@sr2/app-web-pkg": appWebPkg,
    },
  },
  server: {
    fs: {
      allow: [repoRoot],
    },
  },
  optimizeDeps: {
    exclude: ["@sr2/app-web"],
  },
});
