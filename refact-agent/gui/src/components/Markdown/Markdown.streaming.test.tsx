import { describe, expect, it } from "vitest";
import { render } from "../../utils/test-utils";
import { Markdown } from "./Markdown";

const richPrefix = Array.from(
  { length: 22 },
  (_, i) =>
    `### Finding ${i}\n\nSome **formatted prose** with [a link](https://example.com/page).\n\n- First item\n- Second item\n\n`,
).join("");

function expectSameMarkup(stream: HTMLElement, full: HTMLElement) {
  expect(stream.querySelector('[class*="markdown"]')?.innerHTML).toEqual(
    full.querySelector('[class*="markdown"]')?.innerHTML,
  );
}

describe("streaming assistant Markdown", () => {
  it.each([false, true])(
    "renders unadorned prose identically (interactive: %s)",
    (interactive) => {
      const text =
        '   Plain prose with a comma, a dash - and a quote "here".   ';
      const stream = render(
        <Markdown isStreaming canHaveInteractiveElements={interactive}>
          {text}
        </Markdown>,
      );
      const full = render(
        <Markdown canHaveInteractiveElements={interactive}>{text}</Markdown>,
      );
      expectSameMarkup(stream.container, full.container);
    },
  );

  it.each([
    ["A link to www", ".example.com", 'a[href="http://www.example.com"]'],
    ["Contact support", "@example.com", 'a[href="mailto:support@example.com"]'],
    ["Hello there", " **bold**", "strong"],
    ["Heading", "\n=======", "h1"],
    ["A quote", "\n\n> quoted", "blockquote"],
    ["Formula", " \\(x^2\\)", ".katex"],
    ["Safer as text", " <img src=x>", null],
  ])(
    "uses the full parser when a later delta adds syntax: %s",
    (initial, suffix, selector) => {
      const stream = render(<Markdown isStreaming>{initial}</Markdown>);
      const next = initial + suffix;
      stream.rerender(<Markdown isStreaming>{next}</Markdown>);
      expectSameMarkup(
        stream.container,
        render(<Markdown>{next}</Markdown>).container,
      );
      if (selector)
        expect(stream.container.querySelector(selector)).not.toBeNull();
      else expect(stream.container.querySelector("img")).toBeNull();
    },
  );

  it("keeps completed DOM nodes mounted as the tail grows", () => {
    const initial = richPrefix + "Tail paragraph.\n\nLast paragraph.";
    const view = render(<Markdown isStreaming>{initial}</Markdown>);
    const first = view.getByRole("heading", { name: /^Finding 0$/ });
    const next = initial + " More incoming text.";
    view.rerender(<Markdown isStreaming>{next}</Markdown>);
    expect(view.getByRole("heading", { name: /^Finding 0$/ })).toBe(first);
    expect(
      view.getByText("Last paragraph. More incoming text."),
    ).toBeInTheDocument();
    const full = render(<Markdown>{next}</Markdown>);
    expectSameMarkup(view.container, full.container);
  });

  it("keeps every rendered node when a reply stops streaming or arrives finished", () => {
    const text =
      richPrefix +
      "```ts\nconst late = 1;\n```\n\nA closing paragraph.\n\nTail.";
    // The finished reply can lose the blank lines it streamed at the end.
    const view = render(<Markdown isStreaming>{text + "\n\n"}</Markdown>);
    const [link] = view.getAllByRole("link", { name: "a link" });
    const late = view.getByRole("heading", { name: /^Finding 21$/ });
    const code = view.container.querySelector("code");
    const prose = view.getByText("A closing paragraph.");
    expect(code?.textContent).toContain("const late = 1;");

    view.rerender(<Markdown>{text}</Markdown>);
    expect(view.getAllByRole("link", { name: "a link" })[0]).toBe(link);
    expect(view.getByRole("heading", { name: /^Finding 21$/ })).toBe(late);
    expect(view.container.querySelector("code")).toBe(code);
    expect(view.getByText("A closing paragraph.")).toBe(prose);

    const finished = text + " Finished after a pause.\n\nOne more line.";
    view.rerender(<Markdown>{finished}</Markdown>);
    expect(view.getByRole("heading", { name: /^Finding 21$/ })).toBe(late);
    expect(view.container.querySelector("code")).toBe(code);
    expect(view.getByText("One more line.")).toBeInTheDocument();
  });

  it("renders a finished reply like the whole document after it streamed", () => {
    const text = richPrefix + "A closing paragraph.\n\nTail.";
    const view = render(<Markdown isStreaming>{text}</Markdown>);
    const finished = text + " Done.\n\n- one\n- two";
    view.rerender(<Markdown>{finished}</Markdown>);
    expectSameMarkup(
      view.container,
      render(<Markdown>{finished}</Markdown>).container,
    );
  });

  it.each([
    { change: "replaced", from: "One.\n\nTwo.", to: "- A second item" },
    { change: "cut short", from: "-draft\n\nTail.", to: "-" },
  ])(
    "reparses the whole reply when the text after a finished block is $change",
    ({ from, to }) => {
      const item = "- " + "A long first item. ".repeat(60).trim() + "\n\n";
      const view = render(<Markdown isStreaming>{item + from}</Markdown>);
      const revised = item + to;
      view.rerender(<Markdown isStreaming>{revised}</Markdown>);
      expectSameMarkup(
        view.container,
        render(<Markdown>{revised}</Markdown>).container,
      );
    },
  );

  it("reparses document-wide definitions, including ones added after the prefix", () => {
    const initial = "A [forward link][later].\n\n" + richPrefix + "End.";
    const view = render(<Markdown isStreaming>{initial}</Markdown>);
    expect(
      view.queryByRole("link", { name: "forward link" }),
    ).not.toBeInTheDocument();
    const next = initial + "\n\n[later]: https://example.com/target\n";
    view.rerender(<Markdown isStreaming>{next}</Markdown>);
    expect(view.getByRole("link", { name: "forward link" })).toHaveAttribute(
      "href",
      "https://example.com/target",
    );
    expectSameMarkup(
      view.container,
      render(<Markdown>{next}</Markdown>).container,
    );
  });

  it.each([
    [
      "loose lists and lazy quote lines",
      "- first\n\n  continuation\n\n- second\n\n> quote\nlazy continuation\n\n",
    ],
    [
      "setext headings and GFM tables",
      "A heading\n---------\n\n| name | value |\n| --- | --- |\n| x | y |\n\n",
    ],
    [
      "math and fenced blocks with internal blank lines",
      "$$\nx^2\n$$\n\n~~~text\n# Not a heading\n\n- not a list\n~~~\n\n",
    ],
    ["CRLF input", "One\r\n\r\nTwo\r\n\r\n"],
  ])("matches whole-document markup for %s", (_name, construct) => {
    const text = richPrefix + construct + "A closing paragraph.\n\nTail.";
    const stream = render(<Markdown isStreaming>{text}</Markdown>);
    expectSameMarkup(
      stream.container,
      render(<Markdown>{text}</Markdown>).container,
    );
  });

  it("keeps incomplete special fences inert, and accepts replacement text or a final revision", () => {
    const view = render(
      <Markdown isStreaming>
        {richPrefix + "```mermaid\ngraph LR\n\nA --> B"}
      </Markdown>,
    );
    expect(view.container.querySelector("code")?.textContent).toContain(
      "A --> B",
    );
    for (const svg of view.container.querySelectorAll("svg")) {
      expect(svg.closest("a")).toHaveAttribute(
        "href",
        "https://example.com/page",
      );
      expect(svg).toHaveAttribute("aria-hidden", "true");
    }
    expect(view.queryByTestId("mermaid-canvas")).toBeNull();
    expect(view.queryByText("Rendering…")).toBeNull();
    view.rerender(<Markdown isStreaming>{"Replacement text"}</Markdown>);
    expect(view.queryByRole("heading")).not.toBeInTheDocument();
    expect(view.getByText("Replacement text")).toBeInTheDocument();
    view.rerender(<Markdown>{"Final **text**"}</Markdown>);
    expect(view.container.querySelector("strong")?.textContent).toBe("text");
  });
});
