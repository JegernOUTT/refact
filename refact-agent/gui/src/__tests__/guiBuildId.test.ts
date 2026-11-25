import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import vm from "node:vm";
import { afterAll, beforeAll, describe, expect, it } from "vitest";
import {
  build,
  loadConfigFromFile,
  resolveConfig,
  type PluginOption,
  type Rollup,
} from "vite";
import {
  GUI_BUILD_ID_DEFINE,
  GUI_BUILD_ID_PLUGIN_NAME,
  GUI_BUILD_ID_PROPERTY,
  guiBuildId,
} from "../../vitePlugins/guiBuildId";

const buildMismatchModule = path.resolve(
  __dirname,
  "../components/BuildMismatchBanner/buildMismatch.ts",
);
const roots: string[] = [];

function fixture(withCss: boolean) {
  const root = mkdtempSync(path.join(os.tmpdir(), "gui-build-id-"));
  roots.push(root);
  writeFileSync(
    path.join(root, "global.css"),
    ":root{--sample-global:1}\nbody{margin:0}\n",
  );
  writeFileSync(
    path.join(root, "sample.module.css"),
    ".sample{display:flex}\n",
  );
  writeFileSync(
    path.join(root, "entry.ts"),
    [
      withCss ? 'import "./global.css";' : "",
      withCss ? 'import styles from "./sample.module.css";' : "",
      `export { detectBuildMismatch } from ${JSON.stringify(
        buildMismatchModule,
      )};`,
      `export const sampleClass = ${withCss ? "styles.sample" : '"none"'};`,
    ].join("\n"),
  );
  return root;
}

async function buildFixture(buildId: string, withCss = true) {
  const root = fixture(withCss);
  const result = await build({
    configFile: false,
    root,
    logLevel: "silent",
    plugins: [guiBuildId(buildId)],
    build: {
      write: false,
      lib: {
        entry: path.join(root, "entry.ts"),
        name: "Sample",
        formats: ["es", "umd"],
        fileName: "index",
      },
    },
  });
  const outputs = (
    Array.isArray(result) ? result : [result]
  ) as Rollup.RollupOutput[];
  const files = outputs.flatMap((output) => output.output);
  const chunks = files.filter(
    (file): file is Rollup.OutputChunk => file.type === "chunk",
  );
  const stylesheets = files.filter(
    (file): file is Rollup.OutputAsset =>
      file.type === "asset" && file.fileName.endsWith(".css"),
  );
  const umd = chunks.find((chunk) => chunk.fileName.includes(".umd."));
  if (!umd) throw new Error("fixture build produced no UMD chunk");
  const sheets = stylesheets.map((sheet) => String(sheet.source));
  return { chunks, sheets, umdCode: umd.code, css: sheets[0] ?? "" };
}

function loadBundle(code: string) {
  const exports: Record<string, unknown> = {};
  const factory = vm.runInThisContext(
    `(function (module, exports) {${code}\n})`,
  ) as (module: { exports: unknown }, exports: unknown) => void;
  factory({ exports }, exports);
  return exports as { detectBuildMismatch: () => boolean };
}

function withStylesheet<T>(css: string, run: () => T): T {
  const style = document.createElement("style");
  style.textContent = css;
  document.head.appendChild(style);
  try {
    return run();
  } finally {
    style.remove();
  }
}

type Built = Awaited<ReturnType<typeof buildFixture>>;
let alpha: Built;
let bravo: Built;

beforeAll(async () => {
  alpha = await buildFixture("gui-build-alpha");
  bravo = await buildFixture("gui-build-bravo");
}, 120_000);

afterAll(() => {
  for (const root of roots.splice(0))
    rmSync(root, { recursive: true, force: true });
});

describe("GUI build id plugin", () => {
  it("replaces the JS define with the build id in every output format", () => {
    expect(alpha.chunks).toHaveLength(2);
    for (const chunk of alpha.chunks) {
      expect(chunk.code).toContain('"gui-build-alpha"');
      expect(chunk.code).not.toContain(GUI_BUILD_ID_DEFINE);
    }
  });

  it("ships the same id as a :root custom property in every CSS bundle that holds the component CSS", () => {
    expect(alpha.sheets.length).toBeGreaterThan(0);
    for (const sheet of alpha.sheets) {
      expect(sheet).toContain("display:flex");
      expect(sheet).toContain("--sample-global:1");
      expect(sheet).toContain(
        `:root{${GUI_BUILD_ID_PROPERTY}:"gui-build-alpha"}`,
      );
      expect(sheet.match(new RegExp(GUI_BUILD_ID_PROPERTY, "g"))).toHaveLength(
        1,
      );
    }
  });

  it("gives different builds different ids in both channels", () => {
    for (const sheet of bravo.sheets) {
      expect(sheet).toContain(`${GUI_BUILD_ID_PROPERTY}:"gui-build-bravo"`);
      expect(sheet).not.toContain("gui-build-alpha");
    }
    expect(bravo.umdCode).toContain('"gui-build-bravo"');
    expect(bravo.umdCode).not.toContain("gui-build-alpha");
  });

  it("lets the bundle accept its own stylesheet", () => {
    const bundle = loadBundle(alpha.umdCode);
    expect(withStylesheet(alpha.css, () => bundle.detectBuildMismatch())).toBe(
      false,
    );
  });

  it("lets the bundle reject a stylesheet from another build", () => {
    const bundle = loadBundle(alpha.umdCode);
    expect(withStylesheet(bravo.css, () => bundle.detectBuildMismatch())).toBe(
      true,
    );
  });

  it("lets the bundle reject a stylesheet without the property", () => {
    const bundle = loadBundle(alpha.umdCode);
    const stale = alpha.css.replace(
      `:root{${GUI_BUILD_ID_PROPERTY}:"gui-build-alpha"}`,
      "",
    );
    expect(stale).not.toContain(GUI_BUILD_ID_PROPERTY);
    expect(withStylesheet(stale, () => bundle.detectBuildMismatch())).toBe(
      true,
    );
    expect(bundle.detectBuildMismatch()).toBe(true);
  });

  it("fails the build when no CSS asset can carry the id", async () => {
    await expect(buildFixture("gui-build-gamma", false)).rejects.toThrow(
      /no CSS asset/,
    );
  });

  it("defines the id only for production builds", async () => {
    const root = fixture(true);
    const inline = {
      configFile: false as const,
      root,
      logLevel: "silent" as const,
      plugins: [guiBuildId("gui-build-alpha")],
    };
    const serve = await resolveConfig(inline, "serve");
    const production = await resolveConfig(inline, "build");
    expect(serve.define?.[GUI_BUILD_ID_DEFINE]).toBeUndefined();
    expect(production.define).toMatchObject({
      [GUI_BUILD_ID_DEFINE]: '"gui-build-alpha"',
    });
  });

  it("generates a fresh random id per plugin instance", async () => {
    const root = fixture(true);
    const ids = await Promise.all(
      [guiBuildId(), guiBuildId()].map(async (plugin) => {
        const config = await resolveConfig(
          { configFile: false, root, logLevel: "silent", plugins: [plugin] },
          "build",
        );
        return String(config.define?.[GUI_BUILD_ID_DEFINE]);
      }),
    );
    expect(ids[0]).toMatch(/^"[0-9a-f]{16}"$/);
    expect(ids[1]).toMatch(/^"[0-9a-f]{16}"$/);
    expect(ids[0]).not.toBe(ids[1]);
  });

  it.each(["", 'a"b', "a b", "a}b", "a;b", "a\\b"])(
    "rejects the build id %j because it cannot be a safe CSS string",
    (buildId) => {
      expect(() => guiBuildId(buildId)).toThrow(/build id/i);
    },
  );
});

const guiRoot = path.resolve(__dirname, "../..");

function pluginNames(options: PluginOption[] | undefined): string[] {
  const names: string[] = [];
  const visit = (option: PluginOption) => {
    if (Array.isArray(option)) {
      option.forEach(visit);
    } else if (option && "name" in option) {
      names.push(option.name);
    }
  };
  options?.forEach(visit);
  return names;
}

async function configuredPluginNames(
  configFile: string,
  command: "build" | "serve",
): Promise<string[]> {
  const loaded = await loadConfigFromFile(
    { command, mode: command === "build" ? "production" : "development" },
    path.join(guiRoot, configFile),
    guiRoot,
  );
  if (!loaded) throw new Error(`could not load ${configFile}`);
  return pluginNames(loaded.config.plugins);
}

describe("GUI build id wiring in the vite configs", () => {
  it("builds the browser bundle with exactly one build id plugin", async () => {
    const names = await configuredPluginNames("vite.config.ts", "build");
    expect(
      names.filter((name) => name === GUI_BUILD_ID_PLUGIN_NAME),
    ).toHaveLength(1);
  }, 60_000);

  it("leaves the node events build without a build id", async () => {
    const names = await configuredPluginNames("vite.node.config.ts", "build");
    expect(names).not.toContain(GUI_BUILD_ID_PLUGIN_NAME);
  }, 60_000);

  it("leaves the dev server without a build id", async () => {
    const names = await configuredPluginNames("vite.config.ts", "serve");
    expect(names).not.toContain(GUI_BUILD_ID_PLUGIN_NAME);
  }, 60_000);
});
