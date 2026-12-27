import { cloudflareTest } from "@cloudflare/vitest-plugin";
import { defineConfig } from "vitest/config";

export default defineConfig({
  plugins: [
    cloudflareTest({
      main: "./test/worker.ts",
      miniflare: {
        compatibilityDate: "2026-08-01",
        compatibilityFlags: ["nodejs_compat"],
        r2Buckets: ["BUCKET"],
        durableObjects: { SERVER: { className: "TestServer", useSQLite: true } },
        bindings: {
          MODE: "sleep",
          CHECK_MINUTES: "5",
          SLIM_EMAIL_KEY: "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=",
          SETUP_PASSWORD: "correct horse battery",
          SLIM_EMAIL_OPENS_URL: "https://o.example",
        },
      },
    }),
  ],
});
