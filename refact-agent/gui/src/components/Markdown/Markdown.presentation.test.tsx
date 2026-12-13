import { describe, expect, it, vi } from "vitest";
import { render, screen } from "../../utils/test-utils";
import { Markdown } from "./Markdown";
import { ToolMarkdown } from "./ToolMarkdown";

const prose = [
  "First paragraph.",
  "Next with `width`.",
  "| Format | Size |\n| :--- | ---: |\n| PNG | 42 |",
  "```ts\nconst width = 640;\n```",
].join("\n\n");

describe("Markdown presentation", () => {
  it.each(["assistant", "tool"])(
    "uses native prose, a scrollable table and a single code surface in %s output",
    (kind) => {
      const { container } = render(
        kind === "assistant" ? (
          <Markdown canHaveInteractiveElements>{prose}</Markdown>
        ) : (
          <ToolMarkdown>{prose}</ToolMarkdown>
        ),
      );
      expect(screen.getByText("First paragraph.").tagName).toBe("P");
      expect(screen.getByText("width").closest("p")).not.toBeNull();
      expect(screen.getByRole("table").parentElement).toBe(
        screen.getByRole("region", { name: "Table" }),
      );
      expect(screen.getByRole("cell", { name: "42" }).style.textAlign).toBe(
        "right",
      );
      expect(container.querySelectorAll("pre")).toHaveLength(1);
      expect(container.querySelector("pre code")).toHaveTextContent(
        "const width = 640;",
      );
    },
  );

  it("keeps HTML interactive without transcript chrome, and preserves source, copy, reload and collapse", async () => {
    const copy = vi.fn();
    const code = "<button>Run</button>";
    const { container, user } = render(
      <Markdown onCopyClick={copy}>{"```html\n" + code + "\n```"}</Markdown>,
    );
    const frame = await screen.findByTitle("HTML Preview");
    expect(frame.closest("pre, [data-transcript-item]")).toBeNull();
    expect(frame).toHaveAttribute("sandbox", "allow-scripts");
    expect(frame).toHaveAttribute("referrerpolicy", "no-referrer");
    const button = (name: string) => screen.getByRole("button", { name });
    await user.click(button("Re-run preview"));
    expect(screen.getByTitle("HTML Preview")).not.toBe(frame);
    await user.click(button("Show source"));
    expect(screen.queryByTitle("HTML Preview")).toBeNull();
    expect(container.querySelector("pre code")?.textContent).toBe(code);
    expect(button("Re-run preview")).toBeDisabled();
    await user.click(button("Copy HTML source"));
    expect(copy).toHaveBeenCalledExactlyOnceWith(code);
    await user.click(button("Show preview"));
    await user.click(button("Collapse preview"));
    expect(screen.queryByTitle("HTML Preview")).toBeNull();
    expect(button("Expand preview")).toHaveAttribute("aria-expanded", "false");
    expect(button("Expand preview")).toHaveFocus();
    await user.click(button("Expand preview"));
    expect(screen.getByTitle("HTML Preview")).toBeInTheDocument();
  });

  it("renders sanitized drawings inline and preserves the original source", async () => {
    const code =
      '<svg viewBox="0 0 90 50"><title>Map</title><path d="M0 0L1 1"/><script>bad()</script></svg>';
    const copy = vi.fn();
    const { container, user } = render(
      <Markdown onCopyClick={copy}>{"```svg\n" + code + "\n```"}</Markdown>,
    );
    const drawing = container.querySelector("svg title")?.closest("svg");
    expect(drawing?.getAttribute("viewBox")).toBe("0 0 90 50");
    expect(drawing?.querySelector("title")).toHaveTextContent("Map");
    expect(drawing?.querySelector("script")).toBeNull();
    expect(container.querySelector("pre")).toBeNull();
    await user.click(screen.getByRole("button", { name: "Show source" }));
    expect(container.querySelector("pre code")?.textContent).toBe(code);
    await user.click(screen.getByRole("button", { name: "Copy SVG source" }));
    expect(copy).toHaveBeenCalledWith(code);
    await user.click(screen.getByRole("button", { name: "Show rendered" }));
    expect(container.querySelector("pre")).toBeNull();
  });

  it("retains an empty unlabelled fence as a block between paragraphs", () => {
    const { container } = render(
      <Markdown>{"Before\n\n```\n```\n\nAfter"}</Markdown>,
    );
    expect(container.querySelectorAll("pre")).toHaveLength(1);
    expect(container.querySelector("pre code")).toBeEmptyDOMElement();
    expect(screen.getByText("After").tagName).toBe("P");
  });

  it("retains preformatted text when the allowlist unwraps code", () => {
    const { container } = render(
      <ToolMarkdown allowedElements={["pre"]} unwrapDisallowed>
        {"```html\n  first\n  second\n```"}
      </ToolMarkdown>,
    );
    expect(container.querySelector("pre")?.textContent).toBe(
      "  first\n  second\n",
    );
    expect(container.querySelector("iframe, code")).toBeNull();
  });

  it.each(["assistant", "tool"])(
    "preserves mixed-case web and mail URLs but rejects unsafe links in %s output",
    (kind) => {
      const links =
        "[Read](HTTPS://example.org/Path) [Write](Mailto:Someone@example.org) [Unsafe](javascript:alert(1))";
      render(
        kind === "assistant" ? (
          <Markdown>{links}</Markdown>
        ) : (
          <ToolMarkdown>{links}</ToolMarkdown>
        ),
      );
      const read = screen.getByRole("link", { name: "Read" });
      expect(read).toHaveAttribute("href", "HTTPS://example.org/Path");
      expect(read).toHaveAttribute("target", "_blank");
      expect(read).toHaveAttribute("rel", "noopener noreferrer");
      const write = screen.getByRole("link", { name: "Write" });
      expect(write).toHaveAttribute("href", "Mailto:Someone@example.org");
      expect(write).not.toHaveAttribute("target");
      expect(screen.getByText("Unsafe").closest("a")).toBeNull();
    },
  );

  it("does not nest a viewer button inside a linked image", () => {
    render(
      <Markdown>
        {
          "[![Chart](https://example.org/chart.png)](https://example.org/report)"
        }
      </Markdown>,
    );
    const link = screen.getByRole("link", { name: "Chart" });
    expect(link).toHaveAttribute("href", "https://example.org/report");
    expect(link.querySelector("img")).toHaveAttribute("alt", "Chart");
    expect(link.querySelector("button")).toBeNull();
  });

  it("copies code as source, without an extra pre, actions or language heading in the selection", async () => {
    const copy = vi.fn();
    const code = "const n = 1;\n\nconsole.log(n);";
    const { container, user } = render(
      <Markdown onCopyClick={copy}>{"```js\n" + code + "\n```"}</Markdown>,
    );
    const pre = container.querySelector("pre");
    expect(pre?.querySelector("pre,button")).toBeNull();
    expect(pre?.textContent).toBe(code);
    await user.click(screen.getByRole("button", { name: "Copy code" }));
    expect(copy).toHaveBeenCalledExactlyOnceWith(code);
  });
});
