import { trimIndent } from "../../utils/trimIndent";
import { makeCrispSvg, parseSvgMeta, type SvgMeta } from "./renderUtils";
import {
  blockSize,
  contentHash,
  rememberBlockSize,
  type BlockSize,
} from "./blockSizes";

export type MermaidTheme = "dark" | "light";
type FlowchartRenderer = "dagre-wrapper" | "elk";

let mermaidInitializedConfig: {
  flowchartRenderer: FlowchartRenderer;
  signature: string;
} | null = null;
let mermaidElkAvailable: boolean | null = null;

const FALLBACK_FONT_STACK =
  'system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif';

const MERMAID_THEME_TOKENS = {
  primaryColor: {
    token: "--rf-surface-2",
    dark: "#1a1c22",
    light: "#eef1f5",
  },
  primaryTextColor: {
    token: "--rf-color-fg",
    dark: "#f5f7fb",
    light: "#1f2328",
  },
  primaryBorderColor: {
    token: "--rf-border-strong",
    dark: "#343946",
    light: "#c8d0dc",
  },
  lineColor: {
    token: "--rf-color-muted",
    dark: "#8b93a3",
    light: "#5f6772",
  },
  secondaryColor: {
    token: "--rf-surface-1",
    dark: "#14161b",
    light: "#f7f8fa",
  },
  tertiaryColor: { token: "--rf-bg", dark: "#0c0d0f", light: "#fcfcfd" },
  nodeTextColor: {
    token: "--rf-color-fg",
    dark: "#f5f7fb",
    light: "#1f2328",
  },
  mainBkg: { token: "--rf-surface-1", dark: "#14161b", light: "#f7f8fa" },
  nodeBorder: {
    token: "--rf-border-strong",
    dark: "#343946",
    light: "#c8d0dc",
  },
  clusterBkg: {
    token: "--rf-surface-2",
    dark: "#1a1c22",
    light: "#eef1f5",
  },
  clusterBorder: { token: "--rf-border", dark: "#282d38", light: "#d9dee7" },
  titleColor: {
    token: "--rf-color-fg",
    dark: "#f5f7fb",
    light: "#1f2328",
  },
  edgeLabelBackground: {
    token: "--rf-bg",
    dark: "#0c0d0f",
    light: "#fcfcfd",
  },
  noteBkgColor: {
    token: "--rf-surface-2",
    dark: "#1a1c22",
    light: "#eef1f5",
  },
  noteTextColor: {
    token: "--rf-color-fg",
    dark: "#f5f7fb",
    light: "#1f2328",
  },
  noteBorderColor: {
    token: "--rf-border-strong",
    dark: "#343946",
    light: "#c8d0dc",
  },
} as const;

function getThemeRoot(): Element | null {
  if (typeof document === "undefined") return null;

  return (
    document.querySelector("[data-radix-themes], .radix-themes") ??
    document.documentElement
  );
}

function isResolvedColor(value: string): boolean {
  const normalized = value.trim().toLowerCase();
  return (
    normalized !== "" &&
    !normalized.includes("var(") &&
    !normalized.includes("color-mix(")
  );
}

// Probes every token under one style recalculation. Probing them one at a
// time recalculated the whole document per token, for seconds in long chats.
function resolveTokenColors(
  requests: readonly { token: string; fallback: string }[],
): string[] {
  if (typeof window === "undefined" || typeof document === "undefined") {
    return requests.map(({ fallback }) => fallback);
  }

  const root = getThemeRoot();
  if (!root) return requests.map(({ fallback }) => fallback);

  const target = root instanceof HTMLElement ? root : document.documentElement;
  const probes = requests.map(({ token, fallback }) => {
    const probe = document.createElement("span");
    probe.style.color = `var(${token}, ${fallback})`;
    probe.style.display = "none";
    return probe;
  });
  target.append(...probes);
  const resolved = probes.map((probe) =>
    window.getComputedStyle(probe).color.trim(),
  );
  for (const probe of probes) probe.remove();

  let rootStyle: CSSStyleDeclaration | undefined;
  return requests.map(({ token, fallback }, index) => {
    if (isResolvedColor(resolved[index])) return resolved[index];
    rootStyle ??= window.getComputedStyle(root);
    const direct = rootStyle.getPropertyValue(token).trim();
    return isResolvedColor(direct) ? direct : fallback;
  });
}

function resolveAppFontFamily(): string {
  if (typeof window === "undefined") return FALLBACK_FONT_STACK;
  const root = getThemeRoot();
  if (!root) return FALLBACK_FONT_STACK;
  const family = window.getComputedStyle(root).fontFamily.trim();
  return family !== "" ? family : FALLBACK_FONT_STACK;
}

type MermaidColorToken = { token: string; dark: string; light: string };

const MERMAID_SERIES_TOKENS: readonly MermaidColorToken[] = [
  { token: "--rf-chart-1", dark: "#7f93d8", light: "#5566c4" },
  { token: "--rf-chart-2", dark: "#5fae8b", light: "#2f9e74" },
  { token: "--rf-chart-3", dark: "#cda04e", light: "#b8862f" },
  { token: "--rf-chart-4", dark: "#d8736d", light: "#cc5b54" },
  { token: "--rf-chart-5", dark: "#6cb6c9", light: "#3f93a8" },
  { token: "--rf-chart-6", dark: "#b08ad1", light: "#8f63b8" },
  { token: "--rf-chart-7", dark: "#d39a6a", light: "#c07a3f" },
  { token: "--rf-chart-8", dark: "#8fa3b8", light: "#5e7490" },
];

const MERMAID_PIE_TOKENS = {
  pieTitleTextColor: MERMAID_THEME_TOKENS.titleColor,
  pieLegendTextColor: MERMAID_THEME_TOKENS.primaryTextColor,
  pieStrokeColor: MERMAID_THEME_TOKENS.tertiaryColor,
  pieOuterStrokeColor: MERMAID_THEME_TOKENS.clusterBorder,
} as const;

// Mermaid colours up to twelve pie sections from pie1..pie12; past the chart palette they
// repeat it, so every label keeps the ink contrast below.
const MERMAID_PIE_SECTIONS = 12;

// Slice labels sit on the slices, so they take dark ink in both themes: light-theme slices
// keep Mermaid's 0.7 opacity over the light page, dark-theme slices are drawn opaque.
const MERMAID_PIE_SLICES: Record<
  MermaidTheme,
  { ink: MermaidColorToken; opacity: string }
> = {
  dark: { ink: MERMAID_THEME_TOKENS.tertiaryColor, opacity: "1" },
  light: { ink: MERMAID_THEME_TOKENS.primaryTextColor, opacity: "0.7" },
};

const MERMAID_XY_CHART_TOKENS = {
  backgroundColor: MERMAID_THEME_TOKENS.mainBkg,
  titleColor: MERMAID_THEME_TOKENS.titleColor,
  xAxisTitleColor: MERMAID_THEME_TOKENS.lineColor,
  xAxisLabelColor: MERMAID_THEME_TOKENS.lineColor,
  xAxisTickColor: MERMAID_THEME_TOKENS.primaryBorderColor,
  xAxisLineColor: MERMAID_THEME_TOKENS.primaryBorderColor,
  yAxisTitleColor: MERMAID_THEME_TOKENS.lineColor,
  yAxisLabelColor: MERMAID_THEME_TOKENS.lineColor,
  yAxisTickColor: MERMAID_THEME_TOKENS.primaryBorderColor,
  yAxisLineColor: MERMAID_THEME_TOKENS.primaryBorderColor,
} as const;

// Mermaid splits the chart palette on commas, so series colors are written as opaque hex.
function hexColor(color: string, fallback: string): string {
  const channels = /^rgba?\((\d+),\s*(\d+),\s*(\d+)(?:,\s*([\d.]+))?\)$/i.exec(
    color,
  );
  if (!channels) return /^#[0-9a-f]{6}$/i.test(color) ? color : fallback;
  const alpha = channels.at(4);
  if (alpha !== undefined && Number(alpha) < 1) return fallback;
  return `#${channels
    .slice(1, 4)
    .map((channel) => Number(channel).toString(16).padStart(2, "0"))
    .join("")}`;
}

function createMermaidThemeVariables(theme: MermaidTheme) {
  const slices = MERMAID_PIE_SLICES[theme];
  const configs: MermaidColorToken[] = [
    ...MERMAID_SERIES_TOKENS,
    ...Object.values(MERMAID_THEME_TOKENS),
    ...Object.values(MERMAID_PIE_TOKENS),
    ...Object.values(MERMAID_XY_CHART_TOKENS),
    slices.ink,
  ];
  const resolved = resolveTokenColors(
    configs.map((config) => ({ token: config.token, fallback: config[theme] })),
  );
  const colors = new Map<MermaidColorToken, string>(
    configs.map((config, i) => [config, resolved[i]]),
  );
  const color = (config: MermaidColorToken) =>
    colors.get(config) ?? config[theme];
  const resolveTokens = (tokens: Record<string, MermaidColorToken>) =>
    Object.fromEntries(
      Object.entries(tokens).map(([key, config]) => [key, color(config)]),
    );
  const series = MERMAID_SERIES_TOKENS.map((config) =>
    hexColor(color(config), config[theme]),
  );
  return {
    ...resolveTokens(MERMAID_THEME_TOKENS),
    ...resolveTokens(MERMAID_PIE_TOKENS),
    pieSectionTextColor: color(slices.ink),
    pieOpacity: slices.opacity,
    ...Object.fromEntries(
      Array.from({ length: MERMAID_PIE_SECTIONS }, (_, index) => [
        `pie${index + 1}`,
        series[index % series.length],
      ]),
    ),
    xyChart: {
      ...resolveTokens(MERMAID_XY_CHART_TOKENS),
      plotColorPalette: series.join(","),
    },
  };
}

type ThemeSetup = {
  signature: string;
  variables: ReturnType<typeof createMermaidThemeVariables>;
  fontFamily: string;
  fontSize: string;
};

let themeSetup: ThemeSetup | null = null;

// Token values follow the theme root's classes and attributes; reading them
// does not recalculate styles.
function themeSignature(theme: MermaidTheme): string {
  const root = getThemeRoot();
  const attributes = root
    ? Array.from(root.attributes, ({ name, value }) => `${name}=${value}`)
    : [];
  return [theme, ...attributes].join("|");
}

function mermaidThemeSetup(theme: MermaidTheme): ThemeSetup {
  const signature = themeSignature(theme);
  if (themeSetup?.signature === signature) return themeSetup;
  const root = getThemeRoot();
  themeSetup = {
    signature,
    variables: createMermaidThemeVariables(theme),
    fontFamily: resolveAppFontFamily(),
    fontSize: root
      ? window.getComputedStyle(root).getPropertyValue("--rf-text-3").trim()
      : "",
  };
  return themeSetup;
}

const MERMAID_RENDER_TIMEOUT_MS = 15_000;

function withTimeout<T>(promise: Promise<T>, ms: number): Promise<T> {
  return new Promise<T>((resolve, reject) => {
    const timer = setTimeout(
      () => reject(new Error(`Mermaid render timed out after ${ms}ms`)),
      ms,
    );
    promise.then(
      (value) => {
        clearTimeout(timer);
        resolve(value);
      },
      (err: unknown) => {
        clearTimeout(timer);
        reject(err instanceof Error ? err : new Error(String(err)));
      },
    );
  });
}

function isRenderTimeout(error: unknown): boolean {
  return (
    error instanceof Error &&
    error.message.startsWith("Mermaid render timed out after ")
  );
}

function isFlowchart(
  mermaid: (typeof import("mermaid"))["default"],
  code: string,
): boolean {
  try {
    const type = mermaid.detectType(code);
    return (
      type === "flowchart" ||
      type === "flowchart-v2" ||
      type === "flowchart-elk"
    );
  } catch {
    return false;
  }
}

function sourceRequestsElkLayout(code: string): boolean {
  const frontmatter =
    /^\s*---\s*\r?\n([\s\S]*?)\r?\n---\s*(?:\r?\n|$)/u.exec(code)?.[1] ?? "";
  const initDirective = /^\s*%%\{init:\s*(.*?)\s*\}%%/su.exec(code)?.[1] ?? "";

  return (
    /(?:^|\n)\s*flowchart-elk\b/imu.test(code) ||
    /\b(?:defaultRenderer|layout)\b[^,\n}]*\belk\b/iu.test(frontmatter) ||
    /\b(?:defaultRenderer|layout)\b[^,\n}]*\belk\b/iu.test(initDirective)
  );
}

async function canUseElkLayout(
  mermaid: (typeof import("mermaid"))["default"],
): Promise<boolean> {
  if (mermaidElkAvailable !== null) return mermaidElkAvailable;

  try {
    const elkLayouts = (
      await withTimeout(
        import("@mermaid-js/layout-elk"),
        MERMAID_RENDER_TIMEOUT_MS,
      )
    ).default;
    mermaid.registerLayoutLoaders(elkLayouts);
    mermaidElkAvailable = true;
  } catch {
    mermaidElkAvailable = false;
    return false;
  }

  return mermaidElkAvailable;
}

function initializeMermaid(
  mermaid: (typeof import("mermaid"))["default"],
  theme: MermaidTheme,
  flowchartRenderer: FlowchartRenderer,
): string {
  const setup = mermaidThemeSetup(theme);
  if (
    mermaidInitializedConfig?.flowchartRenderer === flowchartRenderer &&
    mermaidInitializedConfig.signature === setup.signature
  ) {
    return setup.signature;
  }

  mermaid.initialize({
    startOnLoad: false,
    // Mermaid would leave its own error drawing in the page.
    suppressErrorRendering: true,
    theme: theme === "dark" ? "dark" : "default",
    securityLevel: "strict",
    fontFamily: setup.fontFamily,
    themeVariables: {
      ...setup.variables,
      fontFamily: setup.fontFamily,
      ...(setup.fontSize ? { fontSize: setup.fontSize } : {}),
    },
    flowchart: {
      defaultRenderer: flowchartRenderer,
      curve: "linear",
      htmlLabels: false,
      nodeSpacing: 20,
      padding: 8,
      rankSpacing: 40,
      wrappingWidth: 240,
    },
  });
  mermaidInitializedConfig = { flowchartRenderer, signature: setup.signature };
  return setup.signature;
}

type RenderedMermaid = { svg: string; palette: string };

async function renderNow(
  theme: MermaidTheme,
  id: string,
  code: string,
): Promise<RenderedMermaid> {
  const mermaidModule = await withTimeout(
    import("mermaid"),
    MERMAID_RENDER_TIMEOUT_MS,
  );
  const mermaid = mermaidModule.default;
  const flowchart = isFlowchart(mermaid, code);
  const flowchartRenderer: FlowchartRenderer =
    flowchart && (await canUseElkLayout(mermaid)) ? "elk" : "dagre-wrapper";
  const retriesWithDagre =
    flowchartRenderer === "elk" && !sourceRequestsElkLayout(code);
  const draw = async (renderer: FlowchartRenderer) => {
    const palette = initializeMermaid(mermaid, theme, renderer);
    const { svg } = await withTimeout(
      mermaid.render(id, code),
      MERMAID_RENDER_TIMEOUT_MS,
    );
    return { svg, palette };
  };

  try {
    return await draw(flowchartRenderer);
  } catch (error) {
    if (!retriesWithDagre || isRenderTimeout(error)) throw error;
    return draw("dagre-wrapper");
  }
}

// Serializes mermaid.initialize + mermaid.render pairs. mermaid.initialize is
// global, so without serialization two blocks rendering concurrently after a
// theme change can race and render with the wrong theme variables. Each task
// is bounded by a timeout so one hung render cannot starve every later
// diagram in the queue. Diagrams on screen render before prerendered ones.
type RenderJob = () => Promise<void>;
const visibleJobs: RenderJob[] = [];
const prerenderJobs: { key: string; run: RenderJob }[] = [];
const prerendering = new Set<string>();
let rendering = false;
let idleScheduled = false;
let prerenderSeq = 0;

const PRERENDER_LIMIT = 16;
const PRERENDER_FALLBACK_DELAY_MS = 200;
// A layout blocks the page for up to a few hundred milliseconds.
const PRERENDER_QUIET_MS = 400;
let lastScrollAt: number | undefined;

function noteScroll() {
  lastScrollAt = performance.now();
}

function runJob(job: RenderJob) {
  rendering = true;
  void job().finally(() => {
    rendering = false;
    pumpRenders();
  });
}

function pumpRenders() {
  if (rendering) return;
  const visible = visibleJobs.shift();
  if (visible) {
    runJob(visible);
    return;
  }
  if (prerenderJobs.length > 0) schedulePrerender();
}

function schedulePrerender() {
  if (idleScheduled) return;
  idleScheduled = true;
  if (lastScrollAt === undefined) {
    // The scroll that brought the first diagram near has already gone by.
    noteScroll();
    window.addEventListener("scroll", noteScroll, {
      capture: true,
      passive: true,
    });
  }
  const start = () => {
    idleScheduled = false;
    if (rendering || visibleJobs.length > 0) return;
    const wait = (lastScrollAt ?? 0) + PRERENDER_QUIET_MS - performance.now();
    if (wait > 0) {
      idleScheduled = true;
      setTimeout(() => {
        idleScheduled = false;
        schedulePrerender();
      }, wait);
      return;
    }
    // The most recently requested rows are nearest the reader.
    const job = prerenderJobs.pop();
    if (job) runJob(job.run);
  };
  if (typeof window.requestIdleCallback === "function")
    window.requestIdleCallback(start);
  else setTimeout(start, PRERENDER_FALLBACK_DELAY_MS);
}

export function renderMermaid(
  theme: MermaidTheme,
  id: string,
  code: string,
): Promise<RenderedMermaid> {
  return new Promise((resolve, reject) => {
    visibleJobs.push(() => renderNow(theme, id, code).then(resolve, reject));
    pumpRenders();
  });
}

export type MermaidDiagram = {
  svg: string;
  crisp: string | null;
  meta: SvgMeta | null;
};

type StoredDiagram = MermaidDiagram & {
  source: string;
  renderId: string;
  palette: string;
};

// Rendered diagrams survive virtualization unmounts: a row scrolled back into
// view draws at its final size at once, without running the layout again.
const RENDER_CACHE_LIMIT = 120;
const renders = new Map<string, StoredDiagram>();

export function mermaidRenderKey(
  theme: MermaidTheme,
  inert: boolean,
  source: string,
): string {
  return `mermaid:${theme}:${inert ? "inert" : "live"}:${contentHash(source)}`;
}

export function rememberMermaidRender(
  key: string,
  source: string,
  renderId: string,
  { svg, palette }: RenderedMermaid,
): MermaidDiagram {
  const meta = parseSvgMeta(svg);
  const diagram = {
    svg,
    crisp: meta ? makeCrispSvg(svg, meta.viewBox) : null,
    meta,
  };
  renders.delete(key);
  renders.set(key, { ...diagram, source, renderId, palette });
  while (renders.size > RENDER_CACHE_LIMIT) {
    const oldest = renders.keys().next().value;
    if (oldest === undefined) break;
    renders.delete(oldest);
  }
  if (meta) rememberBlockSize(key, { width: meta.width, height: meta.height });
  return diagram;
}

// A diagram's colors are fixed when it is drawn.
function storedRender(theme: MermaidTheme, key: string, source: string) {
  const stored = renders.get(key);
  return stored?.source === source && stored.palette === themeSignature(theme)
    ? stored
    : undefined;
}

// Mermaid scopes a diagram's styles and markers by its render id, so each
// mounted copy gets its own.
export function takeMermaidRender(
  theme: MermaidTheme,
  key: string,
  source: string,
  renderId: string,
): MermaidDiagram | null {
  const stored = storedRender(theme, key, source);
  if (!stored) return null;
  renders.delete(key);
  renders.set(key, stored);
  const own = (text: string) => text.split(stored.renderId).join(renderId);
  return {
    svg: own(stored.svg),
    crisp: stored.crisp === null ? null : own(stored.crisp),
    meta: stored.meta,
  };
}

// Renders a diagram ahead of its row while the page is idle, so it mounts at
// its final size. One that fails is left to the block that shows it: its key
// stays, so that scrolling past does not lay it out again.
export function prerenderMermaid(code: string, theme: MermaidTheme) {
  const source = code.trim();
  if (!source) return;
  const key = mermaidRenderKey(theme, false, source);
  if (prerendering.has(key) || storedRender(theme, key, source)) return;
  prerendering.add(key);
  prerenderJobs.push({
    key,
    run: async () => {
      if (!storedRender(theme, key, source)) {
        const id = `mermaid_prerender_${++prerenderSeq}`;
        const rendered = await renderNow(theme, id, source).catch(() => null);
        if (!rendered) return;
        rememberMermaidRender(key, source, id, rendered);
      }
      prerendering.delete(key);
    },
  });
  while (prerenderJobs.length > PRERENDER_LIMIT) {
    const dropped = prerenderJobs.shift();
    if (dropped) prerendering.delete(dropped.key);
  }
  pumpRenders();
}

const MERMAID_FENCE =
  /^([ \t]*)(`{3,}|~{3,})[ \t]*mermaid\b[^\n]*\n([\s\S]*?)\n[ \t]*\2[ \t]*$/gim;

// The fence bodies as the Markdown renderer hands them to a diagram block.
export function mermaidSources(markdown: string): string[] {
  const sources: string[] = [];
  for (const [, indent, , body] of markdown.matchAll(MERMAID_FENCE)) {
    const unfenced = indent
      ? body
          .split("\n")
          .map((line) =>
            line.slice(
              Math.min(indent.length, line.length - line.trimStart().length),
            ),
          )
          .join("\n")
      : body;
    const source = trimIndent(unfenced);
    if (source) sources.push(source);
  }
  return sources;
}

export function clearMermaidRenders() {
  renders.clear();
  prerenderJobs.length = 0;
  prerendering.clear();
  lastScrollAt = undefined;
  themeSetup = null;
  mermaidInitializedConfig = null;
}

const lineCount = (lines: string[], pattern: RegExp) =>
  lines.filter((line) => pattern.test(line)).length;

// A first guess at the drawing's size from its source, until a render is known.
function estimateMermaidSize(source: string): BlockSize {
  const lines = source
    .split("\n")
    .map((line) => line.trim())
    .filter((line) => line && !line.startsWith("%%"));
  const header = lines[0] ?? "";
  const kind = header.split(/\s+/)[0]?.toLowerCase() ?? "";
  const body = Math.max(1, lines.length - 1);
  switch (kind) {
    case "sequencediagram": {
      const actors = Math.max(2, lineCount(lines, /^(participant|actor)\b/));
      const messages = lineCount(lines, /-[->)x]|--[>)x]/);
      return { width: actors * 170, height: 140 + messages * 46 };
    }
    case "gantt":
      return { width: 960, height: 90 + lineCount(lines, /:/) * 26 };
    case "pie":
      return { width: 620, height: 400 };
    case "journey":
      return { width: 900, height: 160 + body * 26 };
    case "timeline":
      return { width: 1000, height: 260 + body * 30 };
    case "gitgraph":
      return { width: 900, height: 100 + lineCount(lines, /^branch\b/) * 60 };
    case "mindmap":
      return { width: 900, height: 140 + body * 34 };
    case "erdiagram":
    case "classdiagram":
      return { width: 960, height: 180 + lineCount(lines, /\{$/) * 140 };
    case "statediagram":
    case "statediagram-v2":
      return { width: 620, height: 120 + body * 46 };
    default: {
      const edges = Math.max(1, lineCount(lines, /--|==|-\./));
      return /\b(LR|RL)\b/.test(header)
        ? { width: 1100, height: 120 + edges * 24 }
        : { width: 900, height: 120 + edges * 52 };
    }
  }
}

export function reservedMermaidSize(key: string, source: string): BlockSize {
  return blockSize(key) ?? estimateMermaidSize(source);
}
