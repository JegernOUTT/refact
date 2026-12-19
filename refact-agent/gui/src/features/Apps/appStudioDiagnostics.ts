import { AppDocumentError, serializeForScript } from "./appDocument";
import { isRecord } from "../../utils/isRecord";

/**
 * Preview-only diagnostics for the App studio. The script runs inside the
 * credential-free `allow-scripts` sandbox before the SDK and app code, and
 * reports runtime errors plus an optional check pass (structure and
 * accessibility audit, a user-authored interaction script, then a generic
 * click pass) to the host. Reports carry counts, element descriptors such as
 * `button#save` and the user's own script text only; app content and state
 * never leave the frame.
 *
 * Everything here is App-reported: the draft runs in the same frame and could
 * alter or forge these messages, so results are evidence, not independent
 * verification. Nothing in this module touches host capabilities.
 */
export const APP_STUDIO_DIAGNOSTIC_TYPE = "refact-app-diagnostic";
export const APP_STUDIO_MAX_ERRORS = 20;

/** Bounds for user-authored interaction scripts. */
export const APP_STUDIO_SCRIPT_LIMITS = {
  maxSteps: 40,
  maxSourceChars: 8_000,
  maxSelectorChars: 200,
  maxTextChars: 500,
  defaultTimeoutMs: 1_000,
  maxTimeoutMs: 5_000,
  maxTotalWaitMs: 30_000,
} as const;

export type AppStudioScriptStep =
  | { action: "click"; selector: string; timeoutMs: number }
  | { action: "fill"; selector: string; value: string; timeoutMs: number }
  | { action: "expect_text"; text: string; timeoutMs: number }
  | { action: "expect_visible"; selector: string; timeoutMs: number }
  | {
      action: "expect_count";
      selector: string;
      count: number;
      timeoutMs: number;
    };

export type AppStudioDiagnosticsConfig = {
  channel: string;
  generation: number;
  smoke: boolean;
  maxControls: number;
  settleMs: number;
  stepMs: number;
  /** Structure and accessibility audit after the first settle (smoke only). */
  audit?: boolean;
  /** User-authored steps, run before the generic click pass (smoke only). */
  script?: AppStudioScriptStep[];
};

export type AppStudioErrorSource =
  | "error"
  | "rejection"
  | "csp"
  | "console"
  | "smoke";
export type AppStudioDiagnostic =
  | {
      kind: "error";
      source: AppStudioErrorSource;
      message: string;
      line?: number;
    }
  | {
      kind: "report";
      controls: number;
      clicked: number;
      elements: number;
      text: number;
    }
  | {
      kind: "step";
      index: number;
      ok: boolean;
      ms: number;
      detail?: string;
    }
  | {
      kind: "audit";
      width: number;
      height: number;
      scrollWidth: number;
      headings: number;
      landmarks: number;
      issues: AppStudioAuditIssue[];
    };

export const APP_STUDIO_AUDIT_RULES = [
  "img_alt",
  "control_name",
  "field_label",
  "duplicate_id",
  "tabindex_positive",
] as const;
export type AppStudioAuditRule = (typeof APP_STUDIO_AUDIT_RULES)[number];
export type AppStudioAuditIssue = {
  rule: AppStudioAuditRule;
  count: number;
  /** Structural descriptors (`tag#id` or `tag.class`), never text content. */
  examples: string[];
};

/** Host-side limit for one smoke pass, including load and settle time. */
export const APP_STUDIO_SMOKE_DEADLINE_MS = 8_000;
export const APP_STUDIO_SMOKE_DEFAULTS = {
  maxControls: 24,
  settleMs: 400,
  stepMs: 60,
} as const;

/* Serialized into the sandboxed preview document; must stay self-contained. */
export function appStudioDiagnosticsRuntime(
  config: AppStudioDiagnosticsConfig,
): void {
  const T = "refact-app-diagnostic";
  const parentWin = window.parent;
  let sent = 0;
  const post = (msg: Record<string, unknown>) => {
    if (sent >= 128) return;
    sent += 1;
    parentWin.postMessage(
      {
        type: T,
        v: 1,
        channel: config.channel,
        generation: config.generation,
        ...msg,
      },
      "*",
    );
  };
  const describe = (value: unknown): string => {
    if (value instanceof Error) return value.name + ": " + value.message;
    if (typeof value === "string") return value;
    try {
      // JSON.stringify yields undefined for functions and undefined values.
      const json = JSON.stringify(value) as string | undefined;
      return json ?? String(value);
    } catch {
      return String(value);
    }
  };
  const report = (source: string, message: unknown, line?: unknown) => {
    post({
      kind: "error",
      source,
      message: describe(message).slice(0, 500) || "Unknown error",
      line: typeof line === "number" && line > 0 ? line : undefined,
    });
  };
  window.addEventListener("error", (event: ErrorEvent) => {
    report(
      "error",
      event.error instanceof Error ? event.error : event.message,
      event.lineno,
    );
  });
  window.addEventListener(
    "unhandledrejection",
    (event: PromiseRejectionEvent) => {
      const reason: unknown = event.reason;
      // Host-side denials of preview capabilities are expected, not crashes.
      if (
        reason instanceof Error &&
        (reason as Error & { code?: unknown }).code === "preview_blocked"
      )
        return;
      report("rejection", reason);
    },
  );
  document.addEventListener(
    "securitypolicyviolation",
    (event: SecurityPolicyViolationEvent) => {
      let blocked = event.blockedURI;
      try {
        blocked = new URL(blocked).origin;
      } catch {
        // keywords such as "inline" or "eval" are not URLs
      }
      report(
        "csp",
        (event.effectiveDirective || event.violatedDirective) +
          " blocked " +
          (blocked || "resource"),
      );
    },
  );
  // Forward app console errors to the studio; the original still logs.
  // eslint-disable-next-line no-console
  const consoleError = console.error;
  // eslint-disable-next-line no-console
  console.error = function (...args: unknown[]) {
    report("console", args.map(describe).join(" "));
    consoleError.apply(console, args);
  };
  if (!config.smoke) return;
  const wait = (ms: number) =>
    new Promise<void>((resolve) => setTimeout(resolve, ms));
  const SELECTOR =
    'button, [role="button"], [role="tab"], [role="switch"], [role="checkbox"], [role="menuitem"], summary, input[type="checkbox"], input[type="radio"]';
  const usable = (el: Element): el is HTMLElement =>
    el instanceof HTMLElement &&
    !el.closest('[data-refact-smoke="skip"], a[href], [inert]') &&
    !(el as HTMLButtonElement).disabled &&
    el.getAttribute("aria-disabled") !== "true";
  const visible = (el: Element): boolean => {
    if (!el.isConnected) return false;
    const probe = (
      el as Element & { checkVisibility?: (options?: object) => boolean }
    ).checkVisibility;
    if (typeof probe === "function")
      return probe.call(el, {
        visibilityProperty: true,
        checkVisibilityCSS: true,
      });
    for (let node: Element | null = el; node; node = node.parentElement) {
      if (node instanceof HTMLElement && node.hidden) return false;
      const style = window.getComputedStyle(node);
      if (style.display === "none") return false;
      if (
        node === el &&
        (style.visibility === "hidden" || style.visibility === "collapse")
      )
        return false;
    }
    return true;
  };
  const describeEl = (el: Element): string => {
    let out = el.tagName.toLowerCase();
    if (el.id) out += "#" + el.id.slice(0, 40);
    else if (el.classList.length > 0) out += "." + el.classList[0].slice(0, 40);
    return out;
  };
  const named = (el: Element): boolean => {
    for (const attr of ["aria-label", "title"])
      if ((el.getAttribute(attr) ?? "").trim()) return true;
    const by = el.getAttribute("aria-labelledby");
    if (
      by &&
      by
        .split(/\s+/)
        .some((id) => (document.getElementById(id)?.textContent ?? "").trim())
    )
      return true;
    return false;
  };
  const audit = () => {
    const found = new Map<string, Element[]>();
    const add = (rule: string, el: Element) => {
      const list = found.get(rule);
      if (list) list.push(el);
      else found.set(rule, [el]);
    };
    for (const img of Array.from(document.querySelectorAll("img")))
      if (
        !img.hasAttribute("alt") &&
        img.getAttribute("role") !== "presentation" &&
        img.getAttribute("aria-hidden") !== "true" &&
        !named(img)
      )
        add("img_alt", img);
    const CONTROLS =
      'button, a[href], [role="button"], [role="link"], [role="tab"], [role="menuitem"], [role="switch"], [role="checkbox"]';
    for (const el of Array.from(document.querySelectorAll(CONTROLS))) {
      if (el instanceof HTMLInputElement) continue;
      const inner = Array.from(
        el.querySelectorAll("img[alt], [aria-label]"),
      ).some((child) =>
        (
          child.getAttribute("alt") ??
          child.getAttribute("aria-label") ??
          ""
        ).trim(),
      );
      if (!named(el) && !(el.textContent ?? "").trim() && !inner)
        add("control_name", el);
    }
    const labels = Array.from(document.querySelectorAll("label"));
    for (const el of Array.from(
      document.querySelectorAll("input, select, textarea"),
    )) {
      const type = (el.getAttribute("type") ?? "").toLowerCase();
      if (["hidden", "submit", "button", "reset", "image"].includes(type))
        continue;
      const labelled =
        el.closest("label") !== null ||
        (el.id !== "" && labels.some((label) => label.htmlFor === el.id)) ||
        named(el);
      if (!labelled) add("field_label", el);
    }
    const ids = new Map<string, number>();
    for (const el of Array.from(document.querySelectorAll("[id]"))) {
      const seen = (ids.get(el.id) ?? 0) + 1;
      ids.set(el.id, seen);
      if (el.id && seen === 2) add("duplicate_id", el);
    }
    for (const el of Array.from(document.querySelectorAll("[tabindex]")))
      if (Number.parseInt(el.getAttribute("tabindex") ?? "", 10) > 0)
        add("tabindex_positive", el);
    const root = document.documentElement;
    post({
      kind: "audit",
      width: Math.round(window.innerWidth || root.clientWidth),
      height: Math.round(window.innerHeight || root.clientHeight),
      scrollWidth: Math.round(root.scrollWidth),
      headings: document.querySelectorAll(
        'h1, h2, h3, h4, h5, h6, [role="heading"]',
      ).length,
      landmarks: document.querySelectorAll(
        'main, nav, header, footer, aside, [role="main"], [role="navigation"], [role="banner"], [role="contentinfo"], [role="complementary"], [role="region"]',
      ).length,
      issues: Array.from(found.entries()).map(([rule, list]) => ({
        rule,
        count: list.length,
        examples: list.slice(0, 3).map(describeEl),
      })),
    });
  };
  const poll = async (timeoutMs: number, check: () => boolean) => {
    const until = Date.now() + timeoutMs;
    for (;;) {
      if (check()) return true;
      const left = until - Date.now();
      if (left <= 0) return false;
      await wait(Math.min(40, left));
    }
  };
  const all = (selector: string) =>
    Array.from(document.querySelectorAll(selector));
  const quote = (value: string) => JSON.stringify(value.slice(0, 80));
  const bodyText = () => {
    const body = document.body as HTMLElement | null;
    if (!body) return "";
    return typeof body.innerText === "string"
      ? body.innerText
      : body.textContent ?? "";
  };
  type Step = NonNullable<AppStudioDiagnosticsConfig["script"]>[number];
  // Returns a failure explanation, or null when the step passed.
  const runStep = async (step: Step): Promise<string | null> => {
    const ms = step.timeoutMs;
    if (step.action === "expect_text")
      return (await poll(ms, () => bodyText().includes(step.text)))
        ? null
        : "Text " + quote(step.text) + " was not visible within " + ms + " ms.";
    if (step.action === "expect_count") {
      let last = 0;
      const met = await poll(ms, () => {
        last = all(step.selector).length;
        return last === step.count;
      });
      return met
        ? null
        : "Expected " +
            step.count +
            " matches for " +
            quote(step.selector) +
            ", found " +
            last +
            " after " +
            ms +
            " ms.";
    }
    const target: { el: Element | null } = { el: null };
    const located = await poll(ms, () => {
      target.el = all(step.selector).find(visible) ?? null;
      return target.el !== null;
    });
    const el = target.el;
    if (!located || !el) {
      const total = all(step.selector).length;
      return total === 0
        ? "No element matches " + quote(step.selector) + " after " + ms + " ms."
        : (total === 1 ? "1 element matches " : total + " elements match ") +
            quote(step.selector) +
            " but none is visible after " +
            ms +
            " ms.";
    }
    if (step.action === "expect_visible") return null;
    if (
      (el as { disabled?: boolean }).disabled === true ||
      el.getAttribute("aria-disabled") === "true"
    )
      return describeEl(el) + " is disabled.";
    if (step.action === "click") {
      if (!(el instanceof HTMLElement))
        return describeEl(el) + " cannot be clicked.";
      el.click();
      await wait(config.stepMs);
      return null;
    }
    const value = step.value;
    if (el instanceof HTMLSelectElement) {
      if (!Array.from(el.options).some((option) => option.value === value))
        return (
          describeEl(el) + " has no option with value " + quote(value) + "."
        );
    } else if (el instanceof HTMLInputElement) {
      if (
        [
          "checkbox",
          "radio",
          "file",
          "button",
          "submit",
          "reset",
          "image",
        ].includes(el.type)
      )
        return (
          describeEl(el) +
          " (type " +
          el.type +
          ") cannot be filled; use click."
        );
      if (el.readOnly) return describeEl(el) + " is read-only.";
    } else if (el instanceof HTMLTextAreaElement) {
      if (el.readOnly) return describeEl(el) + " is read-only.";
    } else if (!(el instanceof HTMLElement && el.isContentEditable)) {
      return (
        describeEl(el) + " is not a text field, select or editable element."
      );
    }
    if (el instanceof HTMLElement) el.focus();
    if (
      el instanceof HTMLInputElement ||
      el instanceof HTMLTextAreaElement ||
      el instanceof HTMLSelectElement
    ) {
      // Prototype setter so framework-tracked inputs see the change.
      const proto = Object.getPrototypeOf(el) as object;
      if (!Reflect.set(proto, "value", value, el)) el.value = value;
    } else {
      el.textContent = value;
    }
    el.dispatchEvent(new Event("input", { bubbles: true }));
    el.dispatchEvent(new Event("change", { bubbles: true }));
    await wait(config.stepMs);
    return null;
  };
  const runScript = async () => {
    const steps = config.script ?? [];
    for (let index = 0; index < steps.length; index++) {
      const started = Date.now();
      let failure: string | null;
      try {
        failure = await runStep(steps[index]);
      } catch (err) {
        failure = "Step threw " + describe(err);
      }
      post({
        kind: "step",
        index,
        ok: failure === null,
        ms: Math.max(0, Date.now() - started),
        ...(failure !== null && { detail: failure.slice(0, 300) }),
      });
      // Later steps depend on earlier ones; stop at the first failure.
      if (failure !== null) return;
    }
  };
  const run = async () => {
    await wait(config.settleMs);
    if (config.audit) {
      try {
        audit();
      } catch (err) {
        report("smoke", err);
      }
    }
    await runScript();
    const controls = Array.from(document.querySelectorAll(SELECTOR)).filter(
      usable,
    );
    let clicked = 0;
    for (const el of controls.slice(0, config.maxControls)) {
      if (!el.isConnected) continue;
      try {
        el.click();
        clicked += 1;
      } catch (err) {
        report("smoke", err);
      }
      await wait(config.stepMs);
    }
    await wait(config.settleMs);
    const body = document.body as HTMLElement | null;
    post({
      kind: "report",
      controls: controls.length,
      clicked,
      elements: body ? body.getElementsByTagName("*").length : 0,
      text: body ? body.innerText.trim().length : 0,
    });
  };
  const start = () => {
    run().catch((err: unknown) => report("smoke", err));
  };
  if (document.readyState === "complete") start();
  else window.addEventListener("load", start, { once: true });
}

export function buildAppStudioDiagnosticsScript(
  config: AppStudioDiagnosticsConfig,
): string {
  const src = `"use strict";(${appStudioDiagnosticsRuntime.toString()})(${serializeForScript(
    config,
  )});`;
  if (/<\/script|<!--/i.test(src))
    throw new AppDocumentError("diagnostics source contains unsafe sequence");
  return src;
}

/** Host-side limit for a check run with the given script. */
export function appStudioCheckDeadlineMs(
  steps: readonly AppStudioScriptStep[] = [],
): number {
  return steps.reduce(
    (total, step) =>
      total + step.timeoutMs + APP_STUDIO_SMOKE_DEFAULTS.stepMs + 100,
    APP_STUDIO_SMOKE_DEADLINE_MS,
  );
}

export type AppStudioScriptParse =
  | { ok: true; steps: AppStudioScriptStep[] }
  | { ok: false; line: number; error: string };

/** True when the host's own selector engine accepts `selector`. */
export function isValidCssSelector(selector: string): boolean {
  if (typeof document === "undefined") return true;
  try {
    document.createDocumentFragment().querySelector(selector);
    return true;
  } catch {
    return false;
  }
}

const SCRIPT_SYNTAX =
  'Use click <selector>, fill <selector> "<value>", expect text "<text>", expect visible <selector> or expect count <selector> <number>, optionally followed by within <ms>ms.';

/**
 * Parses a user-authored interaction script, one step per line; blank lines
 * and lines starting with `#` are ignored. Selectors are CSS selectors and
 * quoted values are JSON strings. Every step is bounded by a timeout.
 */
export function parseAppStudioScript(
  source: string,
  isSelector: (selector: string) => boolean = isValidCssSelector,
): AppStudioScriptParse {
  const limits = APP_STUDIO_SCRIPT_LIMITS;
  if (source.length > limits.maxSourceChars)
    return {
      ok: false,
      line: 0,
      error: `The script is longer than ${limits.maxSourceChars} characters.`,
    };
  const steps: AppStudioScriptStep[] = [];
  let waits = 0;
  const lines = source.split(/\r?\n/);
  for (let index = 0; index < lines.length; index++) {
    const line = index + 1;
    let text = lines[index].trim();
    if (!text || text.startsWith("#")) continue;
    const fail = (error: string): AppStudioScriptParse => ({
      ok: false,
      line,
      error: `Line ${line}: ${error}`,
    });
    if (steps.length >= limits.maxSteps)
      return fail(`scripts are limited to ${limits.maxSteps} steps.`);
    let timeoutMs: number = limits.defaultTimeoutMs;
    const within = /\s+within\s+(\d+)\s*(ms|s)$/i.exec(text);
    if (within) {
      timeoutMs =
        Number(within[1]) * (within[2].toLowerCase() === "s" ? 1000 : 1);
      if (!Number.isSafeInteger(timeoutMs) || timeoutMs > limits.maxTimeoutMs)
        return fail(`timeouts are limited to ${limits.maxTimeoutMs} ms.`);
      text = text.slice(0, within.index).trim();
    }
    const selector = (raw: string): string | AppStudioScriptParse => {
      const value = raw.trim();
      if (!value) return fail("a CSS selector is missing.");
      if (value.length > limits.maxSelectorChars)
        return fail(
          `selectors are limited to ${limits.maxSelectorChars} characters.`,
        );
      if (!isSelector(value))
        return fail(`${JSON.stringify(value)} is not a valid CSS selector.`);
      return value;
    };
    const quoted = (raw: string): string | AppStudioScriptParse => {
      let value: unknown;
      try {
        value = JSON.parse(raw);
      } catch {
        value = undefined;
      }
      if (typeof value !== "string")
        return fail('quote text as a JSON string, for example "Saved".');
      if (value.length > limits.maxTextChars)
        return fail(`text is limited to ${limits.maxTextChars} characters.`);
      return value;
    };
    let step: AppStudioScriptStep | AppStudioScriptParse;
    let match: RegExpExecArray | null;
    if ((match = /^click\s+(.+)$/i.exec(text))) {
      const sel = selector(match[1]);
      step =
        typeof sel === "string"
          ? { action: "click", selector: sel, timeoutMs }
          : sel;
    } else if ((match = /^fill\s+(.+?)\s+("(?:[^"\\]|\\.)*")$/i.exec(text))) {
      const sel = selector(match[1]);
      const value = quoted(match[2]);
      step =
        typeof sel !== "string"
          ? sel
          : typeof value !== "string"
            ? value
            : { action: "fill", selector: sel, value, timeoutMs };
    } else if ((match = /^expect\s+text\s+(.+)$/i.exec(text))) {
      const value = quoted(match[1]);
      step =
        typeof value !== "string"
          ? value
          : value.trim()
            ? { action: "expect_text", text: value, timeoutMs }
            : fail("expected text is empty.");
    } else if ((match = /^expect\s+visible\s+(.+)$/i.exec(text))) {
      const sel = selector(match[1]);
      step =
        typeof sel === "string"
          ? { action: "expect_visible", selector: sel, timeoutMs }
          : sel;
    } else if ((match = /^expect\s+count\s+(.+?)\s+(\d+)$/i.exec(text))) {
      const sel = selector(match[1]);
      const count = Number(match[2]);
      step =
        typeof sel !== "string"
          ? sel
          : count > 10_000
            ? fail("counts are limited to 10000.")
            : { action: "expect_count", selector: sel, count, timeoutMs };
    } else {
      return fail(`unknown step. ${SCRIPT_SYNTAX}`);
    }
    if ("ok" in step) return step;
    waits += timeoutMs;
    if (waits > limits.maxTotalWaitMs)
      return fail(
        `step timeouts add up to more than ${limits.maxTotalWaitMs / 1000} s.`,
      );
    steps.push(step);
  }
  return { ok: true, steps };
}

/** Human-readable form of one step, close to the script syntax. */
export function formatAppStudioStep(step: AppStudioScriptStep): string {
  const quote = (value: string) => JSON.stringify(value);
  switch (step.action) {
    case "click":
      return `click ${step.selector}`;
    case "fill":
      return `fill ${step.selector} ${quote(step.value)}`;
    case "expect_text":
      return `expect text ${quote(step.text)}`;
    case "expect_visible":
      return `expect visible ${step.selector}`;
    case "expect_count":
      return `expect count ${step.selector} ${step.count}`;
  }
}

const SOURCES: readonly AppStudioErrorSource[] = [
  "error",
  "rejection",
  "csp",
  "console",
  "smoke",
];
const count = (value: unknown): value is number =>
  typeof value === "number" && Number.isSafeInteger(value) && value >= 0;

/** Accepts only well-formed diagnostics for the expected preview binding. */
export function parseStudioDiagnostic(
  data: unknown,
  binding: { channel: string; generation: number },
): AppStudioDiagnostic | null {
  if (
    !isRecord(data) ||
    data.type !== APP_STUDIO_DIAGNOSTIC_TYPE ||
    data.v !== 1 ||
    data.channel !== binding.channel ||
    data.generation !== binding.generation
  )
    return null;
  if (data.kind === "error") {
    const source = SOURCES.find((item) => item === data.source);
    if (!source || typeof data.message !== "string") return null;
    return {
      kind: "error",
      source,
      message: data.message.slice(0, 500) || "Unknown error",
      ...(count(data.line) && data.line > 0 && { line: data.line }),
    };
  }
  if (
    data.kind === "report" &&
    count(data.controls) &&
    count(data.clicked) &&
    count(data.elements) &&
    count(data.text)
  )
    return {
      kind: "report",
      controls: data.controls,
      clicked: Math.min(data.clicked, data.controls),
      elements: data.elements,
      text: data.text,
    };
  if (
    data.kind === "step" &&
    count(data.index) &&
    typeof data.ok === "boolean" &&
    count(data.ms)
  )
    return {
      kind: "step",
      index: data.index,
      ok: data.ok,
      ms: data.ms,
      ...(!data.ok &&
        typeof data.detail === "string" && {
          detail: data.detail.slice(0, 300),
        }),
    };
  if (
    data.kind === "audit" &&
    count(data.width) &&
    count(data.height) &&
    count(data.scrollWidth) &&
    count(data.headings) &&
    count(data.landmarks) &&
    Array.isArray(data.issues)
  ) {
    const issues: AppStudioAuditIssue[] = [];
    for (const item of data.issues.slice(0, APP_STUDIO_AUDIT_RULES.length)) {
      if (!isRecord(item) || !count(item.count) || item.count === 0) continue;
      const rule = APP_STUDIO_AUDIT_RULES.find((name) => name === item.rule);
      if (!rule || issues.some((issue) => issue.rule === rule)) continue;
      const examples = Array.isArray(item.examples)
        ? item.examples
            .filter((value): value is string => typeof value === "string")
            .slice(0, 3)
            .map((value) => value.slice(0, 120))
        : [];
      issues.push({ rule, count: item.count, examples });
    }
    return {
      kind: "audit",
      width: data.width,
      height: data.height,
      scrollWidth: data.scrollWidth,
      headings: data.headings,
      landmarks: data.landmarks,
      issues,
    };
  }
  return null;
}
