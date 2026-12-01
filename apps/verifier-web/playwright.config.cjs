const { defineConfig } = require("@playwright/test");
const path = require("node:path");
const externalBaseURL = process.env.CHITAOZINHO_WEB_BASE_URL;

module.exports = defineConfig({
  testDir: path.join(__dirname, "e2e"),
  testMatch: "**/*.pw.cjs",
  timeout: 30_000,
  workers: 1,
  projects: [
    { name: "default", grepInvert: /privacy: policy navigation/ },
    ...["chromium", "firefox", "webkit"].flatMap((browserName) =>
      [1280, 360].map((width) => ({
        name: `privacy-${browserName}-${width}`,
        testMatch: "**/privacy.pw.cjs",
        grep: /privacy: policy navigation/,
        use: {
          browserName,
          viewport: { width, height: width === 360 ? 800 : 900 },
          // Offline service-worker lifecycle is covered by verifier.pw.cjs.
          serviceWorkers: "block",
        },
      })),
    ),
  ],
  use: {
    baseURL: externalBaseURL ?? "http://127.0.0.1:4174",
    browserName: process.env.CHITAOZINHO_WEB_BROWSER ?? "chromium",
    headless: true,
    actionTimeout: 10_000,
    navigationTimeout: 10_000,
    trace: "retain-on-failure",
    screenshot: "only-on-failure",
    viewport: { width: 1280, height: 900 },
    ...(process.env.PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH
      ? {
          launchOptions: {
            executablePath: process.env.PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH,
          },
        }
      : {}),
  },
  ...(externalBaseURL
    ? {}
    : {
        webServer: {
          command: "pnpm exec vite preview --host 127.0.0.1 --port 4174",
          cwd: __dirname,
          url: "http://127.0.0.1:4174/",
          reuseExistingServer: false,
        },
      }),
});
