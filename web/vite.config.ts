import react from "@vitejs/plugin-react";
import { defineConfig } from "vitest/config";

// CSP allows script-src 'self' and style-src 'self' only:
// no inline scripts or styles may end up in the build.
export default defineConfig({
  plugins: [react()],
  build: {
    target: "es2022",
    sourcemap: false,
    modulePreload: { polyfill: false },
    assetsInlineLimit: 0,
    chunkSizeWarningLimit: 800,
  },
  server: {
    port: 5173,
    proxy: {
      "/api": "http://localhost:8080",
      "/healthz": "http://localhost:8080",
    },
  },
  test: {
    environment: "node",
  },
});
