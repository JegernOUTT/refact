import { beforeEach, describe, it, expect, vi } from "vitest";
const mermaidMock = vi.hoisted(() => ({
  render: vi.fn(() =>
    Promise.resolve({
      svg: '<svg viewBox="0 0 10 10" width="10" height="10"></svg>',
    }),
  ),
  initialize: vi.fn(),
  registerLayoutLoaders: vi.fn(),
  detectType: vi.fn(() => "pie"),
}));

const reportError = vi.hoisted(() => vi.fn());

vi.mock("mermaid", () => ({ default: mermaidMock }));
vi.mock("@mermaid-js/layout-elk", () => ({ default: { layouts: [] } }));
vi.mock("./reportBuddyFrontendError", async (importOriginal) => ({
  ...(await importOriginal<typeof import("./reportBuddyFrontendError")>()),
  reportBuddyFrontendError: reportError,
}));

import { render, screen, waitFor } from "../../utils/test-utils";
import { clearBlockSizes } from "../../components/Markdown/blockSizes";
import { clearMermaidRenders } from "../../components/Markdown/mermaidRender";
import { BuddyArtifactBody } from "./BuddyArtifactBody";

describe("Buddy artifact body", () => {
  beforeEach(() => {
    clearMermaidRenders();
    clearBlockSizes();
  });

  it("fences machine payload lines into a code block", () => {
    const { container } = render(
      <BuddyArtifactBody
        body={
          "### Retained source signal\nmemory_pulse total=22184 orphan=5\nmemory_orphan key=memory:orphan:batch:79a9 count=5\n\nPlain closing sentence."
        }
      />,
    );
    expect(container.querySelector("pre")?.textContent).toContain(
      "memory_pulse total=22184",
    );
    expect(screen.getByText("Plain closing sentence.").tagName).toBe("P");
  });

  it("keeps chat inline-code typography but renders report links inert", () => {
    const { container } = render(
      <BuddyArtifactBody
        body={"Use `npm test` and see [docs](https://example.com)."}
      />,
    );
    expect(container.querySelector("code")?.className).toMatch(/code_inline/);
    expect(screen.getByText("docs").tagName).toBe("SPAN");
    expect(container.querySelector("a[href]")).toBeNull();
  });

  it("demotes Markdown headings while preserving their text and order", () => {
    const { container } = render(
      <BuddyArtifactBody
        body={
          "# Stored H1\n\n## Stored H2\n\n### Stored H3\n\n#### Stored H4\n\n##### Stored H5\n\n###### Stored H6"
        }
      />,
    );
    const headings = [...container.querySelectorAll("h1, h2, h3, h4, h5, h6")];
    expect(headings.map((heading) => heading.tagName)).toEqual([
      "H4",
      "H4",
      "H4",
      "H4",
      "H4",
      "H4",
    ]);
    expect(headings.map((heading) => heading.textContent)).toEqual([
      "Stored H1",
      "Stored H2",
      "Stored H3",
      "Stored H4",
      "Stored H5",
      "Stored H6",
    ]);
    expect(
      headings.every((heading) => Number(heading.tagName.slice(1)) >= 4),
    ).toBe(true);
  });

  it("renders readable reports without allowing embedded actions, images or executable HTML", () => {
    const { container } = render(
      <BuddyArtifactBody
        body={
          "## Findings\n- **Authentication** failed\n\n[External](https://external.invalid/collect)\n\n[Execute](refact://run/action)\n\n![private](https://external.invalid/track)\n\n<script>alert(1)</script>\n\n```html\n<button>apply</button>\n```"
        }
      />,
    );
    expect(screen.getByRole("heading", { name: "Findings" })).toBeTruthy();
    expect(screen.getByText("Authentication")).toBeTruthy();
    expect(screen.getByText("Image omitted: private")).toBeTruthy();
    expect(container.querySelector("a,img,script,iframe,button")).toBeNull();
    expect(container.querySelector("img[src]")).toBeNull();
    expect(container.querySelector("pre")?.textContent).toContain(
      "<button>apply</button>",
    );
  });

  it("draws an inert Mermaid chart with the chart palette and keeps SVG as code", async () => {
    mermaidMock.render.mockClear();
    const { container } = render(
      <BuddyArtifactBody
        body={
          '```mermaid\npie title Runs\n"ok" : 3\n"failed" : 1\n```\n\n```svg\n<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><rect width="10" height="10"/></svg>\n```'
        }
      />,
    );
    await waitFor(() => expect(mermaidMock.render).toHaveBeenCalledTimes(1));
    expect(mermaidMock.render.mock.calls[0]).toEqual([
      expect.any(String),
      'pie title Runs\n"ok" : 3\n"failed" : 1',
    ]);
    expect(await screen.findByTestId("mermaid-canvas")).toBeTruthy();
    const theme = mermaidMock.initialize.mock.calls.at(-1)?.[0] as
      | { themeVariables: Record<string, unknown> }
      | undefined;
    const variables = theme?.themeVariables ?? {};
    const pie = [1, 2, 3, 4, 5, 6, 7, 8].map(
      (index) => variables[`pie${index}`],
    );
    const palette = (
      variables.xyChart as { plotColorPalette?: string } | undefined
    )?.plotColorPalette?.split(",");
    expect(palette).toEqual(pie);
    expect(new Set(pie).size).toBe(8);
    expect(pie.every((color) => /^#[0-9a-f]{6}$/.test(String(color)))).toBe(
      true,
    );
    expect(container.querySelector("svg rect")).toBeNull();
    expect(
      [...container.querySelectorAll("pre")].some(
        (pre) => pre.textContent?.includes('<rect width="10" height="10"/>'),
      ),
    ).toBe(true);
  });

  it("keeps every pie label readable in both themes", async () => {
    const channels = (color: string) => {
      const hex = /^#([0-9a-f]{6})$/i.exec(color)?.[1];
      if (!hex) throw new Error(`not an opaque hex colour: ${color}`);
      return [0, 2, 4].map((at) => parseInt(hex.slice(at, at + 2), 16));
    };
    const luminance = (rgb: number[]) => {
      const [r, g, b] = rgb.map((channel) => {
        const value = channel / 255;
        return value <= 0.04045
          ? value / 12.92
          : ((value + 0.055) / 1.055) ** 2.4;
      });
      return 0.2126 * r + 0.7152 * g + 0.0722 * b;
    };
    const page = { light: "#fcfcfd", dark: "#0c0d0f" };
    for (const appearance of ["light", "dark"] as const) {
      mermaidMock.initialize.mockClear();
      const { unmount } = render(
        <BuddyArtifactBody body={'```mermaid\npie\n"a" : 1\n```'} />,
        {
          preloadedState: {
            config: {
              lspPort: 8001,
              host: "vscode" as const,
              themeProps: { appearance },
            },
          },
        },
      );
      await waitFor(() => expect(mermaidMock.initialize).toHaveBeenCalled());
      const variables =
        (
          mermaidMock.initialize.mock.calls.at(-1)?.[0] as
            | { themeVariables: Record<string, unknown> }
            | undefined
        )?.themeVariables ?? {};
      const opacity = Number(variables.pieOpacity);
      const ink = luminance(channels(String(variables.pieSectionTextColor)));
      const background = channels(page[appearance]);
      for (let index = 1; index <= 12; index += 1) {
        const slice = channels(String(variables[`pie${index}`])).map(
          (channel, at) => channel * opacity + background[at] * (1 - opacity),
        );
        const [light, dark] = [luminance(slice), ink].sort((a, b) => b - a);
        expect(
          (light + 0.05) / (dark + 0.05),
          `${appearance} pie${index}`,
        ).toBeGreaterThanOrEqual(4.5);
      }
      unmount();
    }
  });

  it("leaves each Mermaid block that could reach the network or the page as code", async () => {
    const unsafe = [
      "%%{init: {'themeCSS': '@import url(https://evil.invalid/x.css);'}}%%\npie\n\"a\" : 1",
      '---\nconfig:\n  themeCSS: x\n---\npie\n"a" : 1',
      'flowchart LR\nA@{ img: "https://evil.invalid/p.png" }',
      "flowchart LR\nA-->B\nstyle A fill:#f00",
      "flowchart LR\nA-->B\nclick A call alert()",
      'flowchart LR\nA-->B; click A "#/settings"',
      "flowchart LR\nA[\"<img src='/x.png'>\"]-->B",
      'flowchart LR\nA["#lt;img src=x#gt;"]-->B',
      "flowchart LR\nsubgraph s\nA\nend style A fill:red",
      'flowchart LR\nsubgraph s\nA\nend click A "#/settings"',
      "flowchart LR\nA-->B\naccDescr {\nnote\n} style A fill:red",
      `pie\n${'"a" : 1\n'.repeat(250)}`,
      "flowchart LR\nA[\\75 rl]-->B",
      "gantt\ntodayMarker stroke-width:5px\nsection A\nTask :a1, 2024-01-01, 1d",
      "classDiagram\nclass A",
      `pie\n${'"a" : 1\n'.repeat(1000)}`,
    ];
    for (const code of unsafe) {
      mermaidMock.render.mockClear();
      const { container, unmount } = render(
        <BuddyArtifactBody body={"```mermaid\n" + code + "\n```"} />,
      );
      await new Promise((resolve) => setTimeout(resolve, 150));
      expect(mermaidMock.render, code).not.toHaveBeenCalled();
      expect(screen.queryByTestId("mermaid-canvas"), code).toBeNull();
      expect(container.querySelectorAll("pre"), code).toHaveLength(1);
      unmount();
    }
  });

  it("keeps a failed report diagram out of diagnostics and shows its source", async () => {
    reportError.mockClear();
    mermaidMock.render.mockImplementationOnce(() =>
      Promise.reject(new Error("Parse error on line 2")),
    );
    const { container } = render(
      <BuddyArtifactBody body={'```mermaid\npie\n"a" : 1\n```'} />,
    );
    await waitFor(() => expect(container.textContent).toContain('"a" : 1'));
    expect(screen.queryByTestId("mermaid-canvas")).toBeNull();
    expect(reportError).not.toHaveBeenCalled();
  });

  it("removes links from a drawn diagram", async () => {
    mermaidMock.render.mockClear();
    mermaidMock.render.mockImplementationOnce(() =>
      Promise.resolve({
        svg: '<svg viewBox="0 0 10 10" width="10" height="10"><a xlink:href="#/settings" href="#/settings"><rect width="10" height="10"></rect></a></svg>',
      }),
    );
    const { container } = render(
      <BuddyArtifactBody
        body={'```mermaid\nflowchart LR\nA["one<br>two"]-->B\n```'}
      />,
    );
    const canvas = await screen.findByTestId("mermaid-canvas");
    expect(canvas.querySelector("rect")).not.toBeNull();
    expect(canvas.querySelector("a")).toBeNull();
    expect(
      [...container.querySelectorAll("*")].some((element) =>
        [...element.attributes].some(
          (attribute) => attribute.localName === "href",
        ),
      ),
    ).toBe(false);
  });

  it("draws no diagram when a report holds more than four, wherever they are nested", async () => {
    const diagram = (label: string) =>
      '```mermaid\npie\n"' + label + '" : 1\n```';
    mermaidMock.render.mockClear();
    const { container, unmount } = render(
      <BuddyArtifactBody
        body={[
          ...["a", "b", "c", "d"].map(diagram),
          "> " + diagram("quoted").split("\n").join("\n> "),
        ].join("\n\n")}
      />,
    );
    await new Promise((resolve) => setTimeout(resolve, 200));
    expect(mermaidMock.render).not.toHaveBeenCalled();
    expect(container.querySelectorAll("pre")).toHaveLength(5);
    unmount();

    mermaidMock.render.mockClear();
    render(
      <BuddyArtifactBody
        body={[
          "````text\n" +
            ["a", "b", "c", "d", "e"].map(diagram).join("\n") +
            "\n````",
          diagram("drawn"),
        ].join("\n\n")}
      />,
    );
    await waitFor(() => expect(mermaidMock.render).toHaveBeenCalledTimes(1));
  });

  it("keeps authored fences intact around machine-looking lines", () => {
    const { container } = render(
      <BuddyArtifactBody
        body={"````text\n~~~\nkey=value other=1\n```\n````\n\nAfter the block."}
      />,
    );
    expect(container.querySelectorAll("pre")).toHaveLength(1);
    expect(container.querySelector("pre")?.textContent).toBe(
      "~~~\nkey=value other=1\n```",
    );
    expect(screen.getByText("After the block.").tagName).toBe("P");
  });

  it("keeps line breaks and gives report sections a visible hierarchy", () => {
    const { container } = render(
      <BuddyArtifactBody
        body={
          "# Weekly report\n\n### Follow-ups\n\nRun incomplete.\nError: no report was saved."
        }
      />,
    );
    expect(container.querySelector("p br")).not.toBeNull();
    const section = screen.getByRole("heading", { name: "Weekly report" });
    const subsection = screen.getByRole("heading", { name: "Follow-ups" });
    expect([section.tagName, subsection.tagName]).toEqual(["H4", "H4"]);
    expect(section.className).not.toBe(subsection.className);
  });
});
