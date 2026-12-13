/// <reference types="vitest" />
import path from "path";
import { Plugin, UserConfig, createFilter, defineConfig } from "vite";
import react from "@vitejs/plugin-react-swc";
import { existsSync } from "node:fs";

import { configDefaults, coverageConfigDefaults } from "vitest/config";
import dts from "vite-plugin-dts";

import { execSync, spawnSync } from "node:child_process";
import { bundledLicenses } from "./vitePlugins/bundledLicenses";
import { guiBuildId } from "./vitePlugins/guiBuildId";

function resolveCommitHash(): string {
  const envSha =
    process.env.GITHUB_SHA ??
    process.env.CI_COMMIT_SHA ??
    process.env.VERCEL_GIT_COMMIT_SHA ??
    process.env.BUILD_VCS_NUMBER;

  if (envSha && envSha.length >= 7) return envSha.slice(0, 7);

  try {
    return execSync("git rev-parse --short HEAD", {
      stdio: ["ignore", "pipe", "ignore"],
    })
      .toString()
      .trim();
  } catch {
    return "unknown";
  }
}

const commitHash = resolveCommitHash();

function lintBuildSources(): Plugin {
  const matches = createFilter(
    ["**/*.js", "**/*.jsx", "**/*.ts", "**/*.tsx", "**/*.vue", "**/*.svelte"],
    ["**/node_modules/**", "**/virtual:/**", "**/src/features/Buddy/**"],
  );
  const files = new Set<string>();

  return {
    name: "refact-build-eslint",
    buildStart() {
      files.clear();
    },
    transform(_code, id) {
      const filename = id.split("?", 1)[0];
      if (matches(filename) && existsSync(filename)) files.add(filename);
    },
    buildEnd(error) {
      if (error) return;
      if (files.size === 0) return;
      const result = spawnSync(
        process.execPath,
        [
          "-e",
          `const { readFileSync } = require("node:fs");
          const { ESLint } = require("eslint");
          async function run() {
            const eslint = new ESLint({ errorOnUnmatchedPattern: false });
            const paths = JSON.parse(readFileSync(0, "utf8"));
            const files = [];
            for (const path of paths) {
              if (!(await eslint.isPathIgnored(path))) files.push(path);
            }
            if (!files.length) return;
            const results = await eslint.lintFiles(files);
            const formatter = await eslint.loadFormatter("stylish");
            const output = formatter.format(results);
            if (output) process.stderr.write(output);
            if (results.some((r) => r.errorCount || r.warningCount)) process.exitCode = 1;
          }
          run().catch((error) => {
            console.error(error);
            process.exitCode = 1;
          });`,
        ],
        {
          input: JSON.stringify([...files]),
          stdio: ["pipe", "inherit", "inherit"],
        },
      );
      if (result.error) this.error(result.error);
      if (result.status !== 0) {
        this.error(`ESLint failed (${result.signal ?? result.status})`);
      }
    },
  };
}

// TODO: remove extra compile step when vscode can run esmodules  https://github.com/microsoft/vscode/issues/130367

// https://vitejs.dev/config/
/** @type {import('vite').UserConfig} */
function makeConfig(library: "browser" | "node") {
  return defineConfig(({ command, mode }) => {
    const OUT_DIR = library === "browser" ? "dist/chat" : "dist/events";
    const CONFIG: UserConfig = {
      // Build the webpage
      define: {
        "process.env.NODE_ENV": JSON.stringify(mode),
        __REFACT_CHAT_VERSION__: JSON.stringify({
          semver: process.env.npm_package_version,
          commit: commitHash,
        }),
        "process.env.DEBUG": JSON.stringify(process.env.DEBUG),
        __REFACT_LSP_PORT__: process.env.REFACT_LSP_PORT,
      },
      mode,
      resolve: {
        dedupe: [
          "@radix-ui/react-dismissable-layer",
          "@radix-ui/react-focus-scope",
        ],
      },
      build: {
        emptyOutDir: true,
        outDir: OUT_DIR,
        copyPublicDir: false,
        sourcemap: library === "browser" ? "hidden" : false,
        rollupOptions: {
          // TODO: remove when this issue is closed https://github.com/vitejs/vite/issues/15012
          onwarn(warning, defaultHandler) {
            if (warning.code === "SOURCEMAP_ERROR") {
              return;
            }

            defaultHandler(warning);
          },
        },
      },
      plugins: [react()],
      optimizeDeps: {
        include: [
          "shiki/core",
          "shiki/engine/oniguruma",
          "shiki/wasm",
          "shiki/themes/github-light.mjs",
          "shiki/themes/github-dark.mjs",
        ],
      },
      server: {
        host: process.env.REFACT_OFFLINE_NETNS ? "127.0.0.1" : undefined,
        proxy: {
          "/v1": process.env.REFACT_LSP_URL ?? "http://127.0.0.1:8001",
        },
      },
      test: {
        retry: 2,
        environment: "happy-dom",
        exclude: [...configDefaults.exclude, "tests/e2e/**", "**/*.spec.ts"],
        coverage: {
          exclude: coverageConfigDefaults.exclude.concat(
            "**/*.stories.@(js|jsx|mjs|ts|tsx)",
          ),
        },
        setupFiles: ["./src/utils/test-setup.ts"],
        pool: "forks",
        poolOptions: {
          forks: {
            execArgv: [
              "--max-old-space-size=4096",
              ...(process.env.REFACT_OFFLINE_NETNS
                ? [
                    "--require",
                    path.resolve(
                      __dirname,
                      "../../tools/dev/offline_network.cjs",
                    ),
                  ]
                : []),
            ],
            maxForks: 4,
            minForks: 1,
          },
        },
      },
      css: {
        modules: {},
      },
    };

    if (command !== "serve") {
      if (library === "browser") {
        CONFIG.plugins?.push(bundledLicenses(__dirname));
        CONFIG.plugins?.push(guiBuildId());
      }
      CONFIG.mode = "production";
      CONFIG.define = {
        ...CONFIG.define,
        "process.env.NODE_ENV": "'production'",
      };

      CONFIG.plugins?.push(lintBuildSources());

      CONFIG.plugins?.push([
        dts({
          outDir: OUT_DIR,
          rollupTypes: true,
          insertTypesEntry: true,
        }),
      ]);

      CONFIG.build = {
        ...CONFIG.build,
        lib: {
          entry:
            library === "browser"
              ? path.resolve(__dirname, "src/lib/index.ts")
              : path.resolve(__dirname, "src/events/index.ts"),
          name: "RefactChat",
          fileName: "index",
        },
      };
    }

    return CONFIG;
  });
}

export default makeConfig("browser");

export const nodeConfig = makeConfig("node");
