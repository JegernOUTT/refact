// Launch the real packaged page without a Vite server, service workers or request mocks.
const fs = require("node:fs");
const path = require("node:path");
const crypto = require("node:crypto");
const { createRequire } = require("node:module");

async function main() {
  const [guiDir, runDir] = process.argv.slice(2);
  if (!guiDir || !runDir) throw new Error("Usage: node attach.cjs <absolute-gui-dir> <absolute-run-dir>");
  const requireGui = createRequire(path.resolve(guiDir, "package.json"));
  const { chromium } = requireGui("@playwright/test");
  const read = (...parts) => JSON.parse(fs.readFileSync(path.join(...parts), "utf8"));
  const info = read(runDir, "daemon", "daemon.json");
  const { url } = read(runDir, "private", "ui.json");
  const target = new URL(url);
  if (info.bind !== "127.0.0.1" || !info.auth_token ||
      target.origin !== `http://127.0.0.1:${info.port}` ||
      !/^\/p\/[^/]+\/$/.test(target.pathname) || target.searchParams.get("daemon_token") !== info.auth_token) {
    throw new Error("Not the isolated authenticated project URL");
  }
  const manifest = read(guiDir, "dist", "gui-artifact.json");
  const expected = new Map(manifest.artifacts.filter((entry) => entry.kind === "file")
    .map((entry) => [entry.path, entry.sha256]));
  const browser = await chromium.launch({ headless: false, downloadsPath: path.join(runDir, "tmp") });
  const stop = () => { void browser.close().catch(() => {}); };
  process.once("SIGINT", stop);
  process.once("SIGTERM", stop);
  try {
    const context = await browser.newContext({ serviceWorkers: "block", acceptDownloads: false });
    const page = await context.newPage();
    const checks = [];
    function observe(response) {
      const asset = new URL(response.url());
      const prefix = "/dist/chat/";
      if (asset.origin !== target.origin || !asset.pathname.startsWith(prefix) ||
          !/\.(?:[cm]?js|css)$/.test(asset.pathname)) return;
      const relative = decodeURIComponent(asset.pathname.slice(prefix.length));
      checks.push((async () => {
        try {
          const digest = crypto.createHash("sha256").update(await response.body()).digest("hex");
          return { path: relative, digest, matched: response.ok() && expected.get(relative) === digest };
        } catch {
          return { path: relative, matched: false };
        }
      })());
    }
    page.on("response", observe);
    const response = await page.goto(target.href, { waitUntil: "load", timeout: 30000 });
    const landed = new URL(page.url());
    if (!response?.ok() || landed.origin !== target.origin || landed.pathname !== target.pathname || landed.search) {
      throw new Error("Project navigation failed or did not strip authentication query");
    }
    const loaded = await Promise.all(checks);
    if (!loaded.some((entry) => /\.[cm]?js$/.test(entry.path)) || loaded.some((entry) => !entry.matched)) {
      throw new Error("Browser-loaded bootstrap JS/CSS missing or different from the candidate manifest");
    }
    fs.writeFileSync(path.join(runDir, "evidence", "assets.json"), JSON.stringify(loaded, null, 2) + "\n", { mode: 0o600 });
    // Keep checking lazy-loaded assets during interaction. Missing or stale chunks fail at close.
    console.log("Packaged project page and bootstrap assets verified. Close the tab or press Ctrl-C to finish.");
    if (!page.isClosed()) await new Promise((resolve) => page.once("close", resolve));
    page.off("response", observe);
    const all = await Promise.all(checks);
    fs.writeFileSync(path.join(runDir, "evidence", "assets.json"), JSON.stringify(all, null, 2) + "\n", { mode: 0o600 });
    if (all.some((entry) => !entry.matched)) throw new Error("A lazy GUI JS/CSS asset did not match the candidate manifest");
  } finally {
    await browser.close();
  }
}

// Playwright exceptions can embed the original URL. Do not print exception details.
main().catch(() => {
  console.error("Packaged browser check failed. Review sanitized bootstrap/asset status and isolated daemon readiness locally.");
  process.exitCode = 1;
});
