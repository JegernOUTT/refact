import { extname } from "node:path";
import { build, defineConfig, send, type UserConfig } from "vite";
import baseConfig from "../../vite.config";

const entries = [
  "tests/e2e/route-showcase.html",
  "tests/e2e/image-editor.html",
  "tests/e2e/plugin-connection.html",
  "tests/e2e/trajectory-large.html",
  "tests/e2e/trajectory-selection.html",
];
const contentTypes: Record<string, string> = {
  ".html": "text/html; charset=utf-8",
  ".js": "text/javascript",
  ".css": "text/css",
  ".woff2": "font/woff2",
  ".woff": "font/woff",
  ".ttf": "font/ttf",
};

// Use the development config once, not thousands of module requests per navigation.
async function bundleFixtures(base: UserConfig) {
  const result = await build({
    ...base,
    configFile: false,
    publicDir: false,
    build: {
      write: false,
      assetsDir: "__showcase",
      minify: false,
      target: "esnext",
      reportCompressedSize: false,
      rollupOptions: { input: entries },
    },
  });
  if (!("output" in result)) throw new Error("Expected a single fixture build");
  const files = new Map<string, Buffer>();
  for (const file of result.output) {
    const content = file.type === "chunk" ? file.code : file.source;
    files.set(`/${file.fileName}`, Buffer.from(content));
  }
  for (const entry of entries) {
    if (!files.has(`/${entry}`)) throw new Error(`Missing fixture: ${entry}`);
  }
  return files;
}

export default defineConfig(async (env): Promise<UserConfig> => {
  if (
    env.command !== "serve" ||
    env.mode !== "development" ||
    process.env.NODE_ENV !== "development"
  )
    throw new Error("Playwright fixtures require a development server");
  const base = baseConfig(env);
  const files = await bundleFixtures(base);
  return {
    ...base,
    plugins: [
      ...(base.plugins ?? []),
      {
        name: "playwright-fixtures",
        configureServer(server) {
          server.middlewares.use((req, res, next) => {
            const path = req.url?.split("?", 1)[0] ?? "";
            const content = files.get(path);
            if (!content || (req.method !== "GET" && req.method !== "HEAD"))
              return next();
            const type =
              contentTypes[extname(path)] ?? "application/octet-stream";
            send(req, res, content, type, {});
          });
        },
      },
    ],
  };
});
