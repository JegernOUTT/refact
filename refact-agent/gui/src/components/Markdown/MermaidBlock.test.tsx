import { beforeEach, describe, expect, test, vi } from "vitest";
const mermaidMock = vi.hoisted(() => ({
  render: vi.fn((id: string) =>
    Promise.resolve({
      svg: `<svg id="${id}" viewBox="0 0 400 200" width="400" height="200"><defs><marker id="${id}-end"></marker></defs><path d="M0 0L9 9" marker-end="url(#${id}-end)"></path></svg>`,
    }),
  ),
  initialize: vi.fn(),
  registerLayoutLoaders: vi.fn(),
  detectType: vi.fn(() => "flowchart-v2"),
}));

vi.mock("mermaid", () => ({ default: mermaidMock }));
vi.mock("@mermaid-js/layout-elk", () => ({ default: { layouts: [] } }));

import { render, screen, waitFor } from "../../utils/test-utils";
import diagramStyles from "./DiagramBlock.module.css";
import { MermaidBlock } from "./MermaidBlock";
import { blockSize, clearBlockSizes, rememberBlockSize } from "./blockSizes";
import {
  clearMermaidRenders,
  mermaidRenderKey,
  mermaidSources,
  prerenderMermaid,
  reservedMermaidSize,
} from "./mermaidRender";

const SOURCE = "flowchart LR\n  A --> B";
const THEMES = ["light", "dark"] as const;

function withIdleCallbacks() {
  const pending: IdleRequestCallback[] = [];
  const original = window.requestIdleCallback;
  Object.defineProperty(window, "requestIdleCallback", {
    configurable: true,
    writable: true,
    value: (callback: IdleRequestCallback) => pending.push(callback),
  });
  return {
    pending,
    restore: () =>
      Object.defineProperty(window, "requestIdleCallback", {
        configurable: true,
        writable: true,
        value: original,
      }),
  };
}

describe("MermaidBlock", () => {
  beforeEach(() => {
    clearMermaidRenders();
    clearBlockSizes();
    mermaidMock.render.mockClear();
    mermaidMock.initialize.mockClear();
    mermaidMock.detectType.mockReturnValue("flowchart-v2");
  });

  test("a diagram drawn before mounts drawn, under its own id, without a new layout", async () => {
    const first = render(<MermaidBlock code={SOURCE} />);
    const drawn = await screen.findByTestId("mermaid-canvas");
    const firstId = drawn.querySelector("svg")?.id;
    first.unmount();

    render(<MermaidBlock code={SOURCE} />);
    const again = screen.getByTestId("mermaid-canvas");
    expect(screen.queryByTestId("mermaid-placeholder")).toBeNull();
    expect(mermaidMock.render).toHaveBeenCalledTimes(1);
    const id = again.querySelector("svg")?.id;
    expect(id).toBeTruthy();
    expect(id).not.toBe(firstId);
    expect(again.querySelector("marker")?.id).toBe(`${id}-end`);
    expect(again.querySelector("path")?.getAttribute("marker-end")).toBe(
      `url(#${id}-end)`,
    );
  });

  test("draws a diagram again when the page's colors have changed", async () => {
    const { rerender } = render(<MermaidBlock key="first" code={SOURCE} />);
    await screen.findByTestId("mermaid-canvas");
    rerender(<MermaidBlock key="same colors" code={SOURCE} />);
    expect(screen.getByTestId("mermaid-canvas")).toBeInTheDocument();

    document
      .querySelector(".radix-themes")
      ?.setAttribute("data-accent-color", "red");
    rerender(<MermaidBlock key="new colors" code={SOURCE} />);
    expect(screen.queryByTestId("mermaid-canvas")).toBeNull();
    await screen.findByTestId("mermaid-canvas");
    expect(mermaidMock.render).toHaveBeenCalledTimes(2);
  });

  test("reserves a diagram's remembered box while it renders, then remembers the drawn size", async () => {
    for (const theme of THEMES)
      rememberBlockSize(mermaidRenderKey(theme, false, SOURCE), {
        width: 640,
        height: 480,
      });
    render(<MermaidBlock code={SOURCE} />);
    const placeholder = screen.getByTestId("mermaid-placeholder");
    const box = placeholder.firstElementChild as HTMLElement;
    expect(box.style.width).toBe("640px");
    expect(box.style.aspectRatio).toBe("640 / 480");
    expect(placeholder).toHaveClass(diagramStyles.diagram_fit);
    expect(box.style.getPropertyValue("--diagram-ratio")).toBe(
      String(640 / 480),
    );

    await screen.findByTestId("mermaid-canvas");
    expect(
      THEMES.map((theme) => blockSize(mermaidRenderKey(theme, false, SOURCE))),
    ).toContainEqual({ width: 400, height: 200 });
  });

  test("fits an unzoomed tall diagram in its box and scrolls it only when zoomed in", async () => {
    expect(diagramStyles.diagram_fit).toBeTruthy();
    mermaidMock.render.mockImplementationOnce((id: string) =>
      Promise.resolve({
        svg: `<svg id="${id}" viewBox="0 0 200 1600" width="200" height="1600"><rect width="200" height="1600"></rect></svg>`,
      }),
    );
    const { user } = render(<MermaidBlock code={"flowchart TD\n  A --> B"} />);
    const canvas = await screen.findByTestId("mermaid-canvas");
    const drawing = canvas.firstElementChild as HTMLElement;
    expect(canvas).toHaveClass(diagramStyles.diagram_fit);
    expect(drawing.style.getPropertyValue("--diagram-ratio")).toBe("0.125");
    expect(drawing.style.getPropertyValue("--diagram-scale")).toBe("1");

    await user.click(screen.getByRole("button", { name: "Zoom in" }));
    expect(canvas).not.toHaveClass(diagramStyles.diagram_fit);
    expect(drawing.style.getPropertyValue("--diagram-scale")).toBe("1.4");

    await user.click(screen.getByRole("button", { name: "Zoom out" }));
    expect(canvas).toHaveClass(diagramStyles.diagram_fit);
    await user.click(screen.getByRole("button", { name: "Zoom out" }));
    expect(canvas).toHaveClass(diagramStyles.diagram_fit);

    await user.click(
      screen.getByRole("button", { name: "Reset zoom to 100%" }),
    );
    expect(canvas).toHaveClass(diagramStyles.diagram_fit);
    expect(drawing.style.getPropertyValue("--diagram-scale")).toBe("1");
  });

  test("draws a diagram again once an edit that broke it is undone", async () => {
    // Flowcharts retry a failed layout with another engine.
    mermaidMock.detectType.mockReturnValue("sequence");
    const { rerender } = render(
      <MermaidBlock code={SOURCE} reportErrors={false} />,
    );
    await screen.findByTestId("mermaid-canvas");

    mermaidMock.render.mockRejectedValueOnce(new Error("Parse error"));
    rerender(<MermaidBlock code={`${SOURCE} --`} reportErrors={false} />);
    await waitFor(() =>
      expect(screen.queryByTestId("mermaid-canvas")).toBeNull(),
    );

    rerender(<MermaidBlock code={SOURCE} reportErrors={false} />);
    expect(await screen.findByTestId("mermaid-canvas")).toBeInTheDocument();
  });

  test("a prerendered diagram mounts drawn", async () => {
    const idle = withIdleCallbacks();
    try {
      for (const theme of THEMES) prerenderMermaid(SOURCE, theme);
      // The newest request renders first.
      for (const theme of [...THEMES].reverse()) {
        await waitFor(() => {
          idle.pending.shift()?.({
            didTimeout: false,
            timeRemaining: () => 50,
          });
          expect(
            blockSize(mermaidRenderKey(theme, false, SOURCE)),
          ).toBeDefined();
        });
      }
      render(<MermaidBlock code={SOURCE} />);
      expect(screen.getByTestId("mermaid-canvas")).toBeInTheDocument();
      expect(mermaidMock.render).toHaveBeenCalledTimes(THEMES.length);
    } finally {
      idle.restore();
    }
  });

  test("draws a diagram ahead again when the page's colors have changed", async () => {
    const idle = withIdleCallbacks();
    const root = document.documentElement;
    const settle = (renders: number) =>
      waitFor(() => {
        idle.pending.shift()?.({ didTimeout: false, timeRemaining: () => 50 });
        expect(mermaidMock.render).toHaveBeenCalledTimes(renders);
        expect(
          blockSize(mermaidRenderKey("light", false, SOURCE)),
        ).toBeDefined();
      });
    try {
      prerenderMermaid(SOURCE, "light");
      await settle(1);
      prerenderMermaid(SOURCE, "light");
      expect(idle.pending).toHaveLength(0);

      root.setAttribute("data-accent-color", "red");
      prerenderMermaid(SOURCE, "light");
      await settle(2);
    } finally {
      root.removeAttribute("data-accent-color");
      idle.restore();
    }
  });

  test.each([
    { scroll: "that brought the first diagram near", later: false },
    { scroll: "that came after it was requested", later: true },
  ])("keeps a prerender out of a scroll $scroll", async ({ later }) => {
    const idle = withIdleCallbacks();
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "performance"] });
    try {
      prerenderMermaid(SOURCE, "light");
      expect(idle.pending).toHaveLength(1);
      if (later) {
        vi.advanceTimersByTime(1000);
        document.dispatchEvent(new Event("scroll"));
      }
      idle.pending.shift()?.({ didTimeout: false, timeRemaining: () => 50 });
      expect(idle.pending).toHaveLength(0);
      vi.advanceTimersByTime(399);
      expect(idle.pending).toHaveLength(0);
      vi.advanceTimersByTime(1);
      expect(idle.pending).toHaveLength(1);
      expect(mermaidMock.render).not.toHaveBeenCalled();
      idle.pending.shift()?.({ didTimeout: false, timeRemaining: () => 50 });
      await vi.waitFor(() =>
        expect(mermaidMock.render).toHaveBeenCalledTimes(1),
      );
    } finally {
      vi.useRealTimers();
      idle.restore();
    }
  });

  test("tries a diagram that cannot be drawn ahead only once", async () => {
    mermaidMock.detectType.mockReturnValue("sequence");
    mermaidMock.render.mockRejectedValueOnce(new Error("Parse error"));
    const idle = withIdleCallbacks();
    try {
      prerenderMermaid(SOURCE, "light");
      await vi.waitFor(() => {
        idle.pending.shift()?.({ didTimeout: false, timeRemaining: () => 50 });
        expect(mermaidMock.render).toHaveBeenCalledTimes(1);
      });
      await Promise.resolve();
      prerenderMermaid(SOURCE, "light");
      expect(idle.pending).toHaveLength(0);
    } finally {
      idle.restore();
    }
  });

  test("resolves theme tokens in one batch, once, while diagrams switch renderers", async () => {
    const isProbe = (element: Element) =>
      element instanceof HTMLSpanElement && element.style.display === "none";
    const resolve = window.getComputedStyle.bind(window);
    const attached: number[] = [];
    const computed = vi
      .spyOn(window, "getComputedStyle")
      .mockImplementation((element, pseudo) => {
        if (isProbe(element))
          attached.push(
            [...document.querySelectorAll("span")].filter(isProbe).length,
          );
        return resolve(element, pseudo);
      });
    try {
      render(<MermaidBlock code={SOURCE} />);
      await screen.findByTestId("mermaid-canvas");
      const probes = attached.length;
      expect(probes).toBeGreaterThan(0);
      // Every probe was attached at once: a single style recalculation.
      expect(new Set(attached)).toEqual(new Set([probes]));

      mermaidMock.detectType.mockReturnValue("sequence");
      render(<MermaidBlock code={"sequenceDiagram\nA->>B: hi"} />);
      await waitFor(() => expect(mermaidMock.render).toHaveBeenCalledTimes(2));
      expect(
        mermaidMock.initialize.mock.calls.map(
          ([config]) =>
            (config as { flowchart?: { defaultRenderer?: string } }).flowchart
              ?.defaultRenderer,
        ),
      ).toEqual(["elk", "dagre-wrapper"]);
      expect(attached).toHaveLength(probes);
    } finally {
      computed.mockRestore();
    }
  });

  test("estimates a longer diagram as taller", () => {
    const sequence = (messages: number) =>
      [
        "sequenceDiagram",
        "participant A",
        "participant B",
        ...Array.from({ length: messages }, (_, i) => `A->>B: step ${i}`),
      ].join("\n");
    const height = (source: string) =>
      reservedMermaidSize("not drawn yet", source).height;
    expect(height(sequence(20))).toBeGreaterThan(height(sequence(2)));
    expect(height('pie\n"a" : 1')).toBeGreaterThan(0);
  });

  test("finds diagram fences as the Markdown renderer hands them over", () => {
    expect(
      mermaidSources(
        [
          "Intro",
          "",
          "```mermaid",
          "flowchart TD",
          "  A --> B",
          "```",
          "",
          "- item",
          "",
          "  ```MERMAID",
          "  pie",
          '    "a" : 1',
          "  ```",
          "",
          "```ts",
          "const mermaid = 1;",
          "```",
        ].join("\n"),
      ),
    ).toEqual(["flowchart TD\n  A --> B", 'pie\n  "a" : 1']);
  });
});
