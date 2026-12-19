import { afterEach, describe, expect, it, vi } from "vitest";
import { buildAppDocument } from "./appDocument";
import {
  APP_STUDIO_DIAGNOSTIC_TYPE,
  APP_STUDIO_SMOKE_DEADLINE_MS,
  appStudioCheckDeadlineMs,
  appStudioDiagnosticsRuntime,
  buildAppStudioDiagnosticsScript,
  formatAppStudioStep,
  parseAppStudioScript,
  parseStudioDiagnostic,
  type AppStudioDiagnostic,
  type AppStudioScriptStep,
} from "./appStudioDiagnostics";

const binding = { channel: "abcdef0123456789", generation: 1 };
const config = {
  ...binding,
  smoke: true,
  maxControls: 8,
  settleMs: 0,
  stepMs: 0,
};
const message = (fields: Record<string, unknown>) => ({
  type: APP_STUDIO_DIAGNOSTIC_TYPE,
  v: 1,
  ...binding,
  ...fields,
});

describe("diagnostics document", () => {
  it("injects host diagnostics before the SDK and the app inside the same CSP", () => {
    const doc = buildAppDocument({
      ...binding,
      html: "<body><button>Go</button></body>",
      diagnosticsScript: buildAppStudioDiagnosticsScript(config),
    });
    const csp = doc.indexOf("Content-Security-Policy");
    const diagnostics = doc.indexOf(APP_STUDIO_DIAGNOSTIC_TYPE);
    const sdk = doc.indexOf('refact-app"');
    expect(csp).toBeGreaterThan(0);
    expect(diagnostics).toBeGreaterThan(csp);
    expect(sdk).toBeGreaterThan(diagnostics);
    expect(doc.indexOf("<button>Go")).toBeGreaterThan(sdk);
    expect(doc.match(/<\/script>/g)).toHaveLength(2);
    expect(buildAppDocument({ ...binding, html: "" })).not.toContain(
      APP_STUDIO_DIAGNOSTIC_TYPE,
    );
  });

  it("refuses diagnostics that could break out of the script element", () => {
    expect(() =>
      buildAppDocument({
        ...binding,
        html: "",
        diagnosticsScript: "</script><script>alert(1)",
      }),
    ).toThrow(/unsafe/);
    expect(() =>
      buildAppDocument({ ...binding, html: "", diagnosticsScript: "<!--" }),
    ).toThrow(/unsafe/);
    expect(
      buildAppStudioDiagnosticsScript({ ...config, channel: "</script>" }),
    ).not.toMatch(/<\/script/i);
  });
});

describe("parseStudioDiagnostic", () => {
  it("accepts bounded errors and reports for the bound channel only", () => {
    expect(
      parseStudioDiagnostic(
        message({ kind: "error", source: "error", message: "boom", line: 3 }),
        binding,
      ),
    ).toEqual({ kind: "error", source: "error", message: "boom", line: 3 });
    expect(
      parseStudioDiagnostic(
        message({ kind: "error", source: "csp", message: "x".repeat(900) }),
        binding,
      ),
    ).toMatchObject({ message: "x".repeat(500) });
    expect(
      parseStudioDiagnostic(
        message({
          kind: "report",
          controls: 2,
          clicked: 5,
          elements: 4,
          text: 10,
        }),
        binding,
      ),
    ).toEqual({
      kind: "report",
      controls: 2,
      clicked: 2,
      elements: 4,
      text: 10,
    });
    for (const bad of [
      message({ kind: "error", source: "eval", message: "x" }),
      message({ kind: "error", source: "error" }),
      message({
        kind: "report",
        controls: -1,
        clicked: 0,
        elements: 0,
        text: 0,
      }),
      message({ kind: "noise" }),
      {
        ...message({ kind: "error", source: "error", message: "x" }),
        channel: "other-channel",
      },
      {
        ...message({ kind: "error", source: "error", message: "x" }),
        generation: 2,
      },
      {
        ...message({ kind: "error", source: "error", message: "x" }),
        type: "refact-app",
      },
      "boom",
    ])
      expect(parseStudioDiagnostic(bad, binding)).toBeNull();
  });
});

describe("parseAppStudioScript", () => {
  it("parses every step kind with bounded default and explicit timeouts", () => {
    const parsed = parseAppStudioScript(
      [
        "# set up a row",
        'fill input[name="title"] "Ship \\"it\\""',
        "click form .actions > button#add",
        "",
        'expect text "Saved" within 2s',
        "expect visible li.row:first-child within 250ms",
        "expect count table tr.row 3 within 1500 ms",
      ].join("\n"),
    );
    expect(parsed).toEqual({
      ok: true,
      steps: [
        {
          action: "fill",
          selector: 'input[name="title"]',
          value: 'Ship "it"',
          timeoutMs: 1000,
        },
        {
          action: "click",
          selector: "form .actions > button#add",
          timeoutMs: 1000,
        },
        { action: "expect_text", text: "Saved", timeoutMs: 2000 },
        {
          action: "expect_visible",
          selector: "li.row:first-child",
          timeoutMs: 250,
        },
        {
          action: "expect_count",
          selector: "table tr.row",
          count: 3,
          timeoutMs: 1500,
        },
      ],
    });
    if (!parsed.ok) throw new Error("expected a valid script");
    expect(parsed.steps.map(formatAppStudioStep)).toEqual([
      'fill input[name="title"] "Ship \\"it\\""',
      "click form .actions > button#add",
      'expect text "Saved"',
      "expect visible li.row:first-child",
      "expect count table tr.row 3",
    ]);
    expect(parseAppStudioScript("  \n# only comments\n")).toEqual({
      ok: true,
      steps: [],
    });
  });

  it("rejects unknown, unbounded and malformed steps with the line number", () => {
    const error = (source: string, isSelector?: (value: string) => boolean) => {
      const parsed = parseAppStudioScript(source, isSelector);
      return parsed.ok ? "ok" : parsed.error;
    };
    expect(error("click #a\nhover #b")).toMatch(/^Line 2: unknown step\. Use/);
    expect(error("click")).toMatch(/^Line 1: unknown step/);
    expect(error("fill #name Ship")).toMatch(/^Line 1: unknown step/);
    expect(error("expect text Saved")).toBe(
      'Line 1: quote text as a JSON string, for example "Saved".',
    );
    expect(error('expect text "  "')).toBe("Line 1: expected text is empty.");
    expect(error("click #a within 6000ms")).toBe(
      "Line 1: timeouts are limited to 5000 ms.",
    );
    expect(error("click #a within 9s")).toBe(
      "Line 1: timeouts are limited to 5000 ms.",
    );
    expect(
      error(
        Array.from({ length: 7 }, () => "expect visible #a within 5s").join(
          "\n",
        ),
      ),
    ).toBe("Line 7: step timeouts add up to more than 30 s.");
    expect(
      error(Array.from({ length: 41 }, () => "click #a within 1ms").join("\n")),
    ).toBe("Line 41: scripts are limited to 40 steps.");
    expect(error(`click ${"a".repeat(201)}`)).toBe(
      "Line 1: selectors are limited to 200 characters.",
    );
    expect(error("click button[", () => false)).toBe(
      'Line 1: "button[" is not a valid CSS selector.',
    );
    expect(error("x".repeat(8_001))).toMatch(/longer than 8000 characters/);
  });

  it("checks selectors with the host selector engine by default", () => {
    // happy-dom accepts malformed selectors; browsers throw SyntaxError.
    const checked: string[] = [];
    vi.spyOn(document, "createDocumentFragment").mockReturnValue({
      querySelector: (selector: string) => {
        checked.push(selector);
        if (selector.endsWith("["))
          throw new DOMException("bad selector", "SyntaxError");
        return null;
      },
    } as unknown as DocumentFragment);
    expect(parseAppStudioScript("click button[")).toEqual({
      ok: false,
      line: 1,
      error: 'Line 1: "button[" is not a valid CSS selector.',
    });
    expect(parseAppStudioScript("click li:nth-child(2) > a")).toMatchObject({
      ok: true,
    });
    expect(checked).toEqual(["button[", "li:nth-child(2) > a"]);
    vi.restoreAllMocks();
  });

  it("extends the host deadline by the bounded script budget only", () => {
    const steps: AppStudioScriptStep[] = [
      { action: "click", selector: "#a", timeoutMs: 1000 },
      { action: "expect_text", text: "x", timeoutMs: 2000 },
    ];
    expect(appStudioCheckDeadlineMs()).toBe(APP_STUDIO_SMOKE_DEADLINE_MS);
    expect(appStudioCheckDeadlineMs(steps)).toBe(
      APP_STUDIO_SMOKE_DEADLINE_MS + 3000 + 2 * 160,
    );
  });

  it("serializes user script text safely into the sandbox document", () => {
    const source = buildAppStudioDiagnosticsScript({
      ...config,
      audit: true,
      script: [
        {
          action: "expect_text",
          text: "</script><!-- & <b>",
          timeoutMs: 100,
        },
      ],
    });
    expect(source).not.toMatch(/<\/script|<!--/i);
    expect(source).toContain('"audit":true');
  });
});

describe("parseStudioDiagnostic for checks", () => {
  it("accepts bounded step results and keeps detail for failures only", () => {
    expect(
      parseStudioDiagnostic(
        message({
          kind: "step",
          index: 2,
          ok: false,
          ms: 40,
          detail: "y".repeat(400),
        }),
        binding,
      ),
    ).toEqual({
      kind: "step",
      index: 2,
      ok: false,
      ms: 40,
      detail: "y".repeat(300),
    });
    expect(
      parseStudioDiagnostic(
        message({ kind: "step", index: 0, ok: true, ms: 3, detail: "noise" }),
        binding,
      ),
    ).toEqual({ kind: "step", index: 0, ok: true, ms: 3 });
    for (const bad of [
      message({ kind: "step", index: -1, ok: true, ms: 0 }),
      message({ kind: "step", index: 0, ok: "yes", ms: 0 }),
      message({ kind: "step", index: 0, ok: true }),
    ])
      expect(parseStudioDiagnostic(bad, binding)).toBeNull();
  });

  it("accepts known audit rules once with short structural examples", () => {
    expect(
      parseStudioDiagnostic(
        message({
          kind: "audit",
          width: 360,
          height: 240,
          scrollWidth: 512,
          headings: 1,
          landmarks: 0,
          issues: [
            {
              rule: "img_alt",
              count: 2,
              examples: ["img.logo", 7, "x".repeat(200), "a", "b"],
            },
            { rule: "img_alt", count: 9, examples: [] },
            { rule: "eval", count: 1, examples: [] },
            { rule: "field_label", count: 0, examples: ["input#q"] },
            { rule: "duplicate_id", count: 1 },
          ],
        }),
        binding,
      ),
    ).toEqual({
      kind: "audit",
      width: 360,
      height: 240,
      scrollWidth: 512,
      headings: 1,
      landmarks: 0,
      issues: [
        {
          rule: "img_alt",
          count: 2,
          examples: ["img.logo", "x".repeat(120), "a"],
        },
        { rule: "duplicate_id", count: 1, examples: [] },
      ],
    });
    expect(
      parseStudioDiagnostic(
        message({
          kind: "audit",
          width: 1,
          height: 1,
          scrollWidth: 1,
          headings: 0,
          landmarks: 0,
          issues: "none",
        }),
        binding,
      ),
    ).toBeNull();
  });
});

describe("appStudioDiagnosticsRuntime", () => {
  // The runtime wraps console.error like it does inside the sandbox.
  // eslint-disable-next-line no-console
  const consoleError = console.error;
  afterEach(() => {
    // eslint-disable-next-line no-console
    console.error = consoleError;
    document.body.innerHTML = "";
    vi.restoreAllMocks();
  });

  it("clicks usable controls only, reports counts and forwards errors without content", async () => {
    document.body.innerHTML = `
      <main>
        <p>Secret customer text</p>
        <button id="ok">Increment</button>
        <div role="button" id="role">Toggle</div>
        <button id="disabled" disabled>Disabled</button>
        <button id="aria" aria-disabled="true">Aria disabled</button>
        <div data-refact-smoke="skip"><button id="skip">Delete all</button></div>
        <a href="https://example.com"><button id="link">Leave</button></a>
        <input type="checkbox" id="check" />
      </main>`;
    const clicks: string[] = [];
    for (const id of [
      "ok",
      "role",
      "disabled",
      "aria",
      "skip",
      "link",
      "check",
    ])
      document.getElementById(id)?.addEventListener("click", () => {
        clicks.push(id);
      });
    document.getElementById("role")?.addEventListener("click", () => {
      // eslint-disable-next-line no-console
      console.error("handler failed", { code: 7 });
    });
    const own = {
      channel: `isolated${Math.random().toString(36).slice(2)}`,
      generation: 1,
    };
    const posted: unknown[] = [];
    vi.spyOn(window.parent, "postMessage").mockImplementation(
      (data: unknown) => {
        posted.push(data);
      },
    );
    appStudioDiagnosticsRuntime({ ...config, ...own });
    await vi.waitFor(() =>
      expect(
        posted.some(
          (item) => parseStudioDiagnostic(item, own)?.kind === "report",
        ),
      ).toBe(true),
    );
    expect(clicks.sort()).toEqual(["check", "ok", "role"]);
    const parsed = posted.map((item) => parseStudioDiagnostic(item, own));
    expect(parsed).toContainEqual({
      kind: "error",
      source: "console",
      message: 'handler failed {"code":7}',
    });
    const report = parsed.find((item) => item?.kind === "report");
    expect(report).toMatchObject({ kind: "report", controls: 3, clicked: 3 });
    if (report?.kind !== "report") throw new Error("missing report");
    expect(report.elements).toBeGreaterThan(5);
    expect(report.text).toBeGreaterThan(0);
    expect(JSON.stringify(posted)).not.toContain("Secret customer text");
  });

  const collect = () => {
    const own = {
      channel: `isolated${Math.random().toString(36).slice(2)}`,
      generation: 1,
    };
    const posted: unknown[] = [];
    vi.spyOn(window.parent, "postMessage").mockImplementation(
      (data: unknown) => {
        posted.push(data);
      },
    );
    const parsed = () =>
      posted
        .map((item) => parseStudioDiagnostic(item, own))
        .filter((item): item is AppStudioDiagnostic => item !== null);
    const done = () =>
      vi.waitFor(() =>
        expect(parsed().some((item) => item.kind === "report")).toBe(true),
      );
    return { own, posted, parsed, done };
  };

  it("runs user scripts in order with waits, stops at the first failure and explains it", async () => {
    document.body.innerHTML = `
      <main>
        <label>Title <input name="title" /></label>
        <select id="kind"><option value="bug">Bug</option><option value="task">Task</option></select>
        <button id="add">Add</button>
        <ul id="rows"></ul>
        <div hidden><span class="ghost">Ghost</span></div>
      </main>`;
    const input = document.querySelector("input");
    const select = document.querySelector("select");
    if (!input || !select) throw new Error("fixture missing");
    const typed: string[] = [];
    input.addEventListener("input", () => typed.push(input.value));
    let adds = 0;
    document.getElementById("add")?.addEventListener("click", () => {
      adds += 1;
      // Rows render late, like an async app update.
      setTimeout(() => {
        const row = document.createElement("li");
        row.className = "row";
        row.textContent = `${select.value}: ${input.value}`;
        document.getElementById("rows")?.appendChild(row);
      }, 30);
    });
    const script = parseAppStudioScript(
      [
        'fill input[name="title"] "Ship it"',
        'fill #kind "task"',
        "click #add",
        'expect text "task: Ship it" within 500ms',
        "expect count li.row 1",
        "expect visible li.row",
        "expect visible .ghost within 100ms",
        "click #never",
      ].join("\n"),
    );
    if (!script.ok) throw new Error(script.error);
    const run = collect();
    appStudioDiagnosticsRuntime({
      ...config,
      ...run.own,
      maxControls: 0,
      script: script.steps,
    });
    await run.done();
    const steps = run
      .parsed()
      .flatMap((item) => (item.kind === "step" ? [item] : []));
    expect(steps.map((item) => [item.index, item.ok])).toEqual([
      [0, true],
      [1, true],
      [2, true],
      [3, true],
      [4, true],
      [5, true],
      [6, false],
    ]);
    expect(steps[6]?.detail).toBe(
      '1 element matches ".ghost" but none is visible after 100 ms.',
    );
    expect(typed).toEqual(["Ship it"]);
    expect(select.value).toBe("task");
    expect(adds).toBe(1);
    expect(run.parsed().some((item) => item.kind === "audit")).toBe(false);
  });

  it("explains missing, disabled and unfillable targets and wrong counts", async () => {
    document.body.innerHTML = `
      <button id="off" disabled>Off</button>
      <input type="checkbox" id="box" />
      <p class="row">One</p>`;
    const cases: [string, string][] = [
      [
        "click #missing within 50ms",
        'No element matches "#missing" after 50 ms.',
      ],
      ["click #off", "button#off is disabled."],
      [
        'fill #box "x"',
        "input#box (type checkbox) cannot be filled; use click.",
      ],
      [
        'fill p.row "x"',
        "p.row is not a text field, select or editable element.",
      ],
      [
        "expect count .row 2 within 60ms",
        'Expected 2 matches for ".row", found 1 after 60 ms.',
      ],
      [
        'expect text "Two" within 40ms',
        'Text "Two" was not visible within 40 ms.',
      ],
    ];
    for (const [line, detail] of cases) {
      const script = parseAppStudioScript(line);
      if (!script.ok) throw new Error(script.error);
      const run = collect();
      appStudioDiagnosticsRuntime({
        ...config,
        ...run.own,
        maxControls: 0,
        script: script.steps,
      });
      await run.done();
      expect(run.parsed()).toContainEqual(
        expect.objectContaining({ kind: "step", index: 0, ok: false, detail }),
      );
      vi.restoreAllMocks();
    }
  });

  it("audits structure and accessibility with descriptors, never text content", async () => {
    document.body.innerHTML = `
      <header><h1>Report</h1></header>
      <main>
        <img class="logo" />
        <img alt="" />
        <img role="presentation" />
        <button id="icon"></button>
        <button aria-label="Close"></button>
        <button><img alt="Save" /></button>
        <input id="q" />
        <label for="named">Name</label><input id="named" />
        <label>Wrapped <input /></label>
        <input type="hidden" />
        <span id="dup">Secret A</span><span id="dup">Secret B</span>
        <div tabindex="3">Secret jump</div>
        <div tabindex="0">Fine</div>
      </main>`;
    const run = collect();
    appStudioDiagnosticsRuntime({
      ...config,
      ...run.own,
      maxControls: 0,
      audit: true,
    });
    await run.done();
    const audit = run.parsed().find((item) => item.kind === "audit");
    expect(audit).toMatchObject({
      kind: "audit",
      headings: 1,
      landmarks: 2,
      issues: [
        { rule: "img_alt", count: 1, examples: ["img.logo"] },
        { rule: "control_name", count: 1, examples: ["button#icon"] },
        { rule: "field_label", count: 1, examples: ["input#q"] },
        { rule: "duplicate_id", count: 1, examples: ["span#dup"] },
        { rule: "tabindex_positive", count: 1, examples: ["div"] },
      ],
    });
    if (audit?.kind !== "audit") throw new Error("missing audit");
    expect(audit.width).toBeGreaterThan(0);
    expect(JSON.stringify(run.posted)).not.toContain("Secret");
  });

  it("forwards uncaught errors and rejections but not preview refusals", () => {
    // Window listeners outlive a test; a fresh channel isolates this run.
    const own = {
      channel: `isolated${Math.random().toString(36).slice(2)}`,
      generation: 1,
    };
    const posted: unknown[] = [];
    vi.spyOn(window.parent, "postMessage").mockImplementation(
      (data: unknown) => {
        posted.push(data);
      },
    );
    appStudioDiagnosticsRuntime({ ...config, ...own, smoke: false });
    window.dispatchEvent(
      new ErrorEvent("error", {
        message: "x is not defined",
        error: new ReferenceError("x is not defined"),
        lineno: 12,
      }),
    );
    const refusal = Object.assign(new Error("blocked"), {
      code: "preview_blocked",
    });
    for (const reason of [new Error("network down"), refusal]) {
      const event = new Event("unhandledrejection");
      Object.defineProperty(event, "reason", { value: reason });
      window.dispatchEvent(event);
    }
    const parsed = posted
      .map((item) => parseStudioDiagnostic(item, own))
      .filter(Boolean);
    expect(parsed).toEqual([
      {
        kind: "error",
        source: "error",
        message: "ReferenceError: x is not defined",
        line: 12,
      },
      { kind: "error", source: "rejection", message: "Error: network down" },
    ]);
  });
});
