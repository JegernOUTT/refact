import { runInNewContext } from "node:vm";
import { describe, expect, test } from "vitest";
import {
  clampPan,
  makeCrispSvg,
  maskIncompleteSpecialCodeFences,
  normalizeLatexDelimiters,
  parseSvgMeta,
  scalesToFit,
  stripExternalRefs,
  withoutLinks,
  wrapArtifactHtml,
} from "./renderUtils";

describe("scalesToFit", () => {
  test("accepts only a root drawing with a usable viewBox", () => {
    expect(scalesToFit('<svg viewBox="0 0 200 1600"></svg>')).toBe(true);
    expect(scalesToFit('<svg viewBox="0,0,20,10" width="2"></svg>')).toBe(true);
    expect(scalesToFit('<svg width="200" height="1600"></svg>')).toBe(false);
    expect(scalesToFit('<svg viewBox="0 0 0 10"></svg>')).toBe(false);
    expect(scalesToFit('<svg viewBox="0 0 x 10"></svg>')).toBe(false);
    expect(scalesToFit("<p>not a drawing</p>")).toBe(false);
  });
});

describe("withoutLinks", () => {
  test("unwraps every link and drops every href, keeping the drawing", () => {
    const out = withoutLinks(
      '<svg viewBox="0 0 10 10"><a xlink:href="#/settings"><g id="node"><rect width="4" height="4"></rect></g></a><use href="#node"></use><foreignObject><div><a href="/x">label</a></div></foreignObject></svg>',
    );
    const svg = new DOMParser()
      .parseFromString(out, "text/html")
      .querySelector("svg");
    expect(svg?.querySelector("g#node rect")).not.toBeNull();
    expect(svg?.querySelector("a")).toBeNull();
    expect(svg?.textContent).toContain("label");
    expect(
      [svg, ...(svg?.querySelectorAll("*") ?? [])].some((element) =>
        [...(element?.attributes ?? [])].some(
          (attribute) => attribute.localName === "href",
        ),
      ),
    ).toBe(false);
  });

  test("refuses output without an SVG root", () => {
    expect(() => withoutLinks("<p>not a drawing</p>")).toThrow();
  });
});

describe("normalizeLatexDelimiters", () => {
  test("keeps prose and code with lookalike characters unchanged", () => {
    const prose = "Look at A-B & C with $y$ and [a link](https://example.com).";
    expect(normalizeLatexDelimiters(prose)).toBe(prose);
    const mixed = "```rust\nlet x = 1;\n```\nThen \\(y\\) outside code.";
    expect(normalizeLatexDelimiters(mixed)).toBe(
      "```rust\nlet x = 1;\n```\nThen $y$ outside code.",
    );
  });

  test("leaves dollar-delimited math unchanged", () => {
    expect(normalizeLatexDelimiters("Inline $x$ remains.")).toBe(
      "Inline $x$ remains.",
    );
    expect(normalizeLatexDelimiters("$$\nx^2\n$$")).toBe("$$\nx^2\n$$");
  });

  test("normalizes inline LaTeX delimiters", () => {
    expect(normalizeLatexDelimiters("\\(z_{\\mathrm{detail}}\\)")).toBe(
      "$z_{\\mathrm{detail}}$",
    );
  });

  test("normalizes multiline display LaTeX delimiters", () => {
    const input = "Before\\[ \\frac{1}{K}\n\\sum_{m}p_m \\]after";
    expect(normalizeLatexDelimiters(input)).toBe(
      "Before\n$$\n \\frac{1}{K}\n\\sum_{m}p_m \n$$\nafter",
    );
  });

  test("leaves LaTeX delimiters inside fenced code unchanged", () => {
    const backtickFence = "```latex\n\\(x\\)\n\\[y\\]\n```";
    const tildeFence = "~~~latex\n\\(x\\)\n\\[y\\]\n~~~";
    expect(normalizeLatexDelimiters(backtickFence)).toBe(backtickFence);
    expect(normalizeLatexDelimiters(tildeFence)).toBe(tildeFence);
  });

  test("leaves LaTeX delimiters inside inline code unchanged", () => {
    const input = "`\\(x\\)` and ``\\[y\\] with ` inside``";
    expect(normalizeLatexDelimiters(input)).toBe(input);
  });

  test("leaves unmatched LaTeX delimiters unchanged", () => {
    expect(normalizeLatexDelimiters("Streaming \\(x")).toBe("Streaming \\(x");
    expect(normalizeLatexDelimiters("Streaming \\[\nx")).toBe(
      "Streaming \\[\nx",
    );
  });

  test("normalizes multiple formulas in one document", () => {
    const input = "First \\(x\\), then \\[y\\], finally \\(z\\).";
    expect(normalizeLatexDelimiters(input)).toBe(
      "First $x$, then \n$$\ny\n$$\n, finally $z$.",
    );
  });
});

describe("maskIncompleteSpecialCodeFences", () => {
  test("masks an unterminated mermaid fence to a safe language", () => {
    const input = "```mermaid\nflowchart LR\nA --> B";
    expect(maskIncompleteSpecialCodeFences(input)).toBe(
      "```text\nflowchart LR\nA --> B",
    );
  });

  test("masks unterminated html and svg fences", () => {
    expect(maskIncompleteSpecialCodeFences("```html\n<div>")).toBe(
      "```text\n<div>",
    );
    expect(maskIncompleteSpecialCodeFences("```svg\n<svg>")).toBe(
      "```text\n<svg>",
    );
  });

  test("masks uppercase fence info strings", () => {
    expect(maskIncompleteSpecialCodeFences("```MERMAID\nflowchart")).toBe(
      "```text\nflowchart",
    );
  });

  test("masks tilde fences", () => {
    expect(maskIncompleteSpecialCodeFences("~~~html\n<div>")).toBe(
      "~~~text\n<div>",
    );
  });

  test("leaves closed special fences untouched", () => {
    const input = "```mermaid\nflowchart LR\nA --> B\n```";
    expect(maskIncompleteSpecialCodeFences(input)).toBe(input);
  });

  test("leaves non-special unterminated fences untouched", () => {
    const input = "```python\nprint('hi')";
    expect(maskIncompleteSpecialCodeFences(input)).toBe(input);
  });

  test("ignores special fences that already closed before regular text", () => {
    const input = "```html\n<div></div>\n```\nplain text after";
    expect(maskIncompleteSpecialCodeFences(input)).toBe(input);
  });
});

describe("makeCrispSvg", () => {
  test("rewrites sizing on the root svg only, keeping child attributes", () => {
    const input =
      '<svg xmlns="http://www.w3.org/2000/svg" width="100" height="50" style="border:1px" viewBox="0 0 100 50">' +
      '<rect width="10" height="5" style="fill:red"/></svg>';
    const out = makeCrispSvg(input, "0 0 100 50");

    expect(out).toMatch(/<svg[^>]*width="100%"/);
    expect(out).toMatch(/<svg[^>]*height="100%"/);
    expect(out).toMatch(/<svg[^>]*viewBox="0 0 100 50"/);
    expect(out).not.toMatch(/<svg[^>]*style=/);

    expect(out).toMatch(/<rect[^>]*width="10"/);
    expect(out).toMatch(/<rect[^>]*height="5"/);
    expect(out).toMatch(/<rect[^>]*style="fill:red"/);
  });

  test("returns input unchanged when the root element is not svg", () => {
    const input = "<div>not an svg</div>";
    expect(makeCrispSvg(input, "0 0 1 1")).toBe(input);
  });
});

describe("parseSvgMeta", () => {
  test("derives dimensions from absolute width/height attributes", () => {
    const meta = parseSvgMeta('<svg width="120" height="60"></svg>');
    expect(meta).not.toBeNull();
    expect(meta?.width).toBe(120);
    expect(meta?.height).toBe(60);
    expect(meta?.viewBox).toBe("0 0 120 60");
  });

  test("returns null when no usable dimensions exist", () => {
    expect(parseSvgMeta('<svg width="100%" height="100%"></svg>')).toBeNull();
  });

  test("returns null for non-svg content", () => {
    expect(parseSvgMeta("<div></div>")).toBeNull();
  });
});

describe("clampPan", () => {
  test("keeps part of the content visible when panning far left/up", () => {
    expect(clampPan(-5000, 500, 1000)).toBe(48 - 1000);
  });

  test("keeps part of the content visible when panning far right/down", () => {
    expect(clampPan(5000, 500, 1000)).toBe(500 - 48);
  });

  test("passes through in-range pan values", () => {
    expect(clampPan(10, 500, 1000)).toBe(10);
  });

  test("degrades gracefully when the canvas is smaller than the margin", () => {
    expect(clampPan(5000, 30, 1000)).toBe(0);
    expect(clampPan(-5000, 30, 1000)).toBe(30 - 1000);
  });
});

describe("stripExternalRefs", () => {
  test("removes external href values but keeps internal and data refs", () => {
    const input =
      '<svg xmlns="http://www.w3.org/2000/svg">' +
      '<use href="#icon"/>' +
      '<image href="https://example.com/x.png"/>' +
      '<image href="data:image/png;base64,AAA"/>' +
      "</svg>";
    const out = stripExternalRefs(input);

    expect(out).toContain('href="#icon"');
    expect(out).toContain('href="data:image/png;base64,AAA"');
    expect(out).not.toContain("example.com");
  });

  test("removes external url(...) references in paint and filter attributes", () => {
    const input =
      '<svg xmlns="http://www.w3.org/2000/svg">' +
      '<rect fill="url(https://evil.example/p.svg#x)" stroke="url(#grad)"/>' +
      '<circle filter="url(//evil.example/f)"/>' +
      '<path clip-path="url(#clip)" mask="url(&quot;https://evil.example&quot;)"/>' +
      "</svg>";
    const out = stripExternalRefs(input);

    expect(out).not.toContain("evil.example");
    expect(out).toContain('stroke="url(#grad)"');
    expect(out).toContain('clip-path="url(#clip)"');
  });

  test("removes external url(...) references in style attributes", () => {
    const input =
      '<svg xmlns="http://www.w3.org/2000/svg">' +
      "<rect style=\"fill:url('https://evil.example/x')\"/>" +
      '<circle style="fill:url(#ok)"/>' +
      "</svg>";
    const out = stripExternalRefs(input);

    expect(out).not.toContain("evil.example");
    expect(out).toContain("url(#ok)");
  });
});

describe("artifact resize reporting", () => {
  function startResizeReporter(initialWidth = 600) {
    const out = wrapArtifactHtml("<p>x</p>");
    const script = Array.from(
      out.matchAll(/<script data-refact-artifact>([\s\S]*?)<\/script>/g),
      (match) => match[1],
    ).find((body) => body.includes("refact-artifact-resize"));
    if (!script) throw new Error("resize script missing");
    const size = { content: 400, horizontalBar: 0 };
    const posted: number[] = [];
    const widths: number[] = [];
    const observers: (() => void)[] = [];
    const listeners = new Map<string, () => void>();
    const fakeWindow = {
      innerWidth: initialWidth,
      innerHeight: 300,
      parent: {
        postMessage: (data: { height: number; width: number }) => {
          posted.push(data.height);
          widths.push(data.width);
        },
      },
      addEventListener: (type: string, listener: () => void) =>
        listeners.set(type, listener),
    };
    const fakeDocument = {
      body: {
        get scrollHeight() {
          return size.content;
        },
        offsetHeight: 0,
      },
      documentElement: {
        get scrollHeight() {
          return Math.max(this.clientHeight, size.content);
        },
        offsetHeight: 0,
        get clientHeight() {
          return fakeWindow.innerHeight - size.horizontalBar;
        },
      },
    };
    class FakeResizeObserver {
      constructor(callback: () => void) {
        observers.push(callback);
      }
      observe() {
        return undefined;
      }
    }
    runInNewContext(script, {
      window: fakeWindow,
      document: fakeDocument,
      ResizeObserver: FakeResizeObserver,
      setTimeout: (callback: () => void) => {
        callback();
        return 0;
      },
      clearTimeout: () => undefined,
    });
    const relayout = (content: number, horizontalBar = 0) => {
      size.content = content;
      size.horizontalBar = horizontalBar;
      observers.forEach((callback) => callback());
    };
    const resizeFrame = (height: number, content: number, width?: number) => {
      fakeWindow.innerHeight = height;
      if (width !== undefined) fakeWindow.innerWidth = width;
      size.content = content;
      listeners.get("resize")?.();
      observers.forEach((callback) => callback());
    };
    const load = () => listeners.get("load")?.();
    return { posted, widths, relayout, resizeFrame, load };
  }

  test("waits for the host to size the frame before reporting", () => {
    const { posted, widths, resizeFrame, load } = startResizeReporter(0);
    load();
    expect(posted).toEqual([]);
    resizeFrame(200, 194, 1038);
    expect(posted).toEqual([194]);
    expect(widths).toEqual([1038]);
  });

  test("reports again at a new width even when the height barely moves", () => {
    const { posted, widths, resizeFrame } = startResizeReporter(300);
    expect(posted).toEqual([400]);
    resizeFrame(300, 398, 1038);
    expect(posted).toEqual([400, 398]);
    expect(widths).toEqual([300, 1038]);
  });

  test("reports every growth so the frame never scrolls itself", () => {
    const { posted, relayout } = startResizeReporter();
    expect(posted).toEqual([400]);
    relayout(403);
    expect(posted).toEqual([400, 403]);
    relayout(404);
    expect(posted).toEqual([400, 403, 404]);
  });

  test("ignores small shrinks but reports large ones", () => {
    const { posted, relayout } = startResizeReporter();
    relayout(398);
    expect(posted).toEqual([400]);
    relayout(380);
    expect(posted).toEqual([400, 380]);
  });

  test("shrinks a short preview even when the viewport is taller than its content", () => {
    const { posted, relayout } = startResizeReporter();
    relayout(48);
    expect(posted).toEqual([400, 48]);
  });

  test("includes a horizontal scrollbar in the reported height", () => {
    const { posted, relayout } = startResizeReporter();
    relayout(400, 15);
    expect(posted).toEqual([400, 415]);
  });

  test("does not chase small growth that follows its own frame height", () => {
    const { posted, relayout, resizeFrame } = startResizeReporter();
    resizeFrame(400, 403);
    resizeFrame(400, 403);
    expect(posted).toEqual([400]);
    relayout(443);
    expect(posted).toEqual([400, 443]);
    resizeFrame(443, 446);
    expect(posted).toEqual([400, 443]);
  });

  test("stops chasing content that keeps growing with its own frame", () => {
    const { posted, resizeFrame } = startResizeReporter();
    resizeFrame(400, 448);
    resizeFrame(448, 496);
    resizeFrame(496, 544);
    resizeFrame(496, 544);
    expect(posted).toEqual([400, 448, 496]);
  });

  test("still reports one large growth that matches a frame resize", () => {
    const { posted, resizeFrame } = startResizeReporter();
    resizeFrame(400, 500);
    resizeFrame(500, 500);
    resizeFrame(500, 600);
    expect(posted).toEqual([400, 500, 600]);
  });

  test("reports small growth when only the frame width changed", () => {
    const { posted, resizeFrame } = startResizeReporter();
    resizeFrame(300, 403);
    expect(posted).toEqual([400, 403]);
  });
});

describe("wrapArtifactHtml", () => {
  test("wraps snippets into a complete themable document", () => {
    const out = wrapArtifactHtml("<div>hi</div>");

    expect(out.startsWith("<!DOCTYPE html>")).toBe(true);
    expect(out).toContain("<div>hi</div>");
    expect(out).toContain("refact-artifact-resize");
    expect(out).toContain("refact-artifact-theme");
    expect(out).toContain(":where(html:not([data-artifact-styled]) body)");
    // Theme must arrive via postMessage, never baked into the markup, so
    // appearance flips do not rewrite srcDoc and reload the iframe.
    expect(out).not.toMatch(/<html[^>]+data-refact-theme/);
  });

  test("injects defaults before author styles in complete documents", () => {
    const doc =
      "<!DOCTYPE html><html><head><style>body{background:red}</style></head>" +
      "<body><p>x</p></body></html>";
    const out = wrapArtifactHtml(doc);

    const injected = out.indexOf("data-refact-artifact");
    const author = out.indexOf("background:red");
    expect(injected).toBeGreaterThan(-1);
    expect(author).toBeGreaterThan(-1);
    expect(injected).toBeLessThan(author);
    expect(out).toContain("<script data-refact-artifact");
  });

  test("installs error handlers before author scripts run", () => {
    const doc =
      "<!DOCTYPE html><html><head></head>" +
      "<body><script>throw new Error('boom')</script></body></html>";
    const out = wrapArtifactHtml(doc);

    const bootstrap = out.indexOf("window.onerror");
    const author = out.indexOf("throw new Error('boom')");
    expect(bootstrap).toBeGreaterThan(-1);
    expect(author).toBeGreaterThan(-1);
    expect(bootstrap).toBeLessThan(author);
  });

  test("installs error handlers before snippet content", () => {
    const out = wrapArtifactHtml("<script>boom()</script>");

    expect(out.indexOf("window.onerror")).toBeLessThan(out.indexOf("boom()"));
  });

  test("does not mistake <header> for <head>", () => {
    const doc =
      "<!DOCTYPE html><html><body><header>h</header><p>x</p></body></html>";
    const out = wrapArtifactHtml(doc);

    expect(out.indexOf("data-refact-artifact")).toBeLessThan(
      out.indexOf("<header>"),
    );
  });

  test("appends scripts when the document has no closing body tag", () => {
    const doc = "<html><body><p>x</p>";
    const out = wrapArtifactHtml(doc);
    expect(out).toContain("refact-artifact-resize");
  });
});
