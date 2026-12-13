import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { act } from "react-dom/test-utils";
import { Provider } from "react-redux";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { setUpStore } from "../../app/store";
import chatStyles from "../../components/ChatContent/ChatContent.module.css";
import avatarStyles from "../../components/ui/Avatar/Avatar.module.css";
import * as shiki from "../../hooks/useShiki";
import { PublicShareRoutes } from "./PublicShareRoutes";

const origin = window.location.origin;
const previous = window.location.href;
const code = "a1".repeat(32);
const other = "b2".repeat(32);
const mount = "/p/atlas/";
const fetchMock = vi.fn<typeof fetch>();
const workspace = vi.fn(() => <button>Send</button>);
const message = { role: "user", author: "Lin", text: "Selected", atMs: 123456 };
const snapshot = { kind: "message", mode: "snapshot", messages: [message] };
const app = {
  kind: "app",
  title: "Report",
  html: "<main><h2>Published</h2><p>42</p></main>",
};

function response(data: unknown) {
  return new Response(JSON.stringify(data), { status: 200 });
}

beforeEach(() => {
  vi.useFakeTimers();
  vi.stubGlobal("fetch", fetchMock.mockReset());
  workspace.mockClear();
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
  window.history.replaceState(null, "", previous);
});

async function tick(ms = 0) {
  await act(async () => {
    await vi.advanceTimersByTimeAsync(ms);
  });
}

async function open(hash = `#/share/${code}`) {
  window.history.replaceState(null, "", `${mount}?chat=private${hash}`);
  const Workspace = workspace;
  render(
    <PublicShareRoutes>
      <Workspace />
    </PublicShareRoutes>,
  );
  await tick();
}

async function openWithCode() {
  window.history.replaceState(null, "", `${mount}#/share/${code}`);
  const Workspace = workspace;
  render(
    <Provider store={setUpStore()}>
      <PublicShareRoutes>
        <Workspace />
      </PublicShareRoutes>
    </Provider>,
  );
  await tick();
}

describe("anonymous public views", () => {
  it("uses only the scoped mount, no credentials or workspace, and inert text even for a signed-in browser", async () => {
    const text =
      '<img src="https://example.org/x"> [run](refact://chat/secret)';
    fetchMock.mockResolvedValueOnce(
      response({ ...snapshot, messages: [{ ...message, text }] }),
    );
    await open();
    expect(workspace).not.toHaveBeenCalled();
    expect(fetchMock).toHaveBeenCalledTimes(1);
    const [url, init] = fetchMock.mock.calls[0];
    expect(url).toBe(`${origin}${mount}v1/shared/${code}`);
    expect(init).toMatchObject({
      method: "GET",
      mode: "same-origin",
      credentials: "omit",
      redirect: "error",
      cache: "no-store",
      referrerPolicy: "no-referrer",
    });
    expect(init?.headers).toBeUndefined();
    expect(init?.body).toBeUndefined();
    expect(screen.getByRole("heading")).toHaveTextContent("Shared message");
    expect(screen.getByRole("article")).toHaveTextContent("Lin");
    expect(screen.getByRole("article")).toHaveTextContent(
      '<img src="https://example.org/x"> run',
    );
    expect(screen.getByText("run").closest("[href]")).toBeNull();
    expect(
      document.querySelector("a, img, button, form, input, iframe"),
    ).toBeNull();
    expect(document.body.innerHTML).not.toContain(code);
  });

  it("renders the chat bubble, byline and assistant Markdown without enabling actions", async () => {
    const text = [
      "## Forecast",
      "",
      "- [x] Compare `rain`",
      "- [ ] Check [tomorrow](https://example.org)",
      "",
      "| Day | Chance |",
      "| --- | --- |",
      "| Tue | 35% |",
      "",
      "```ts",
      "const day = 'Tue';",
      "```",
      "",
      "![Map](https://example.org/map)",
      "",
      "[File](refact://artifact/chat/file.txt)",
      "",
      "```html",
      "<button>Run</button>",
      "```",
    ].join("\n");
    fetchMock.mockResolvedValueOnce(
      response({
        kind: "chat",
        mode: "snapshot",
        messages: [
          { ...message, text: "**Which day?**" },
          { role: "assistant", text },
        ],
      }),
    );
    await openWithCode();
    const [user, assistant] = screen.getAllByRole("article");
    expect(
      user.querySelector(`.${chatStyles.userInput} strong`),
    ).toHaveTextContent("Which day?");
    expect(user.querySelector(`.${avatarStyles.person}`)).toBeInTheDocument();
    expect(
      user.querySelector(`.${chatStyles.userInput}[data-author-tone] bdi`),
    ).toHaveTextContent("Lin");
    expect(user.querySelector("time")).toHaveAttribute(
      "datetime",
      new Date(message.atMs).toISOString(),
    );
    expect(assistant.querySelector("time")).toBeNull();
    expect(assistant.querySelector("h2")).toHaveTextContent("Forecast");
    expect(assistant.querySelector("li code")).toHaveTextContent("rain");
    expect(assistant.querySelector("ul")).toHaveTextContent(
      "☑ Compare rain ☐ Check tomorrow",
    );
    expect(screen.getByRole("cell", { name: "35%" })).toBeInTheDocument();
    expect(assistant.querySelector("pre code")).toHaveTextContent(
      "const day = 'Tue';",
    );
    expect(assistant).toHaveTextContent("<button>Run</button>");
    expect(assistant).toHaveTextContent("Map (https://example.org/map)");
    expect(screen.getByText("File")).toBeInTheDocument();
    expect(
      document.body.querySelector(
        "[href], img, input, button, form, iframe, [data-editable]",
      ),
    ).toBeNull();
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(workspace).not.toHaveBeenCalled();
  });

  it("lets readers unfold a long shared user message locally without enabling its links", async () => {
    const text =
      "Long message. ".repeat(100) + "[File](refact://artifact/chat/file.txt)";
    fetchMock.mockResolvedValueOnce(
      response({ ...snapshot, messages: [{ ...message, text }] }),
    );
    await open();
    const more = screen.getByRole("button", { name: "Show more" });
    expect(more).toHaveAttribute("aria-expanded", "false");
    fireEvent.click(more);
    expect(screen.getByRole("button", { name: "Show less" })).toHaveAttribute(
      "aria-expanded",
      "true",
    );
    expect(screen.getByText("File").closest("[href]")).toBeNull();
    expect(screen.getAllByRole("button")).toHaveLength(1);
    expect(fetchMock).toHaveBeenCalledOnce();
    expect(workspace).not.toHaveBeenCalled();
  });

  it("replaces highlighted code immediately when a live message changes", async () => {
    const highlight = vi
      .fn()
      .mockResolvedValueOnce({
        html: "<pre><code><span>old()</span></code></pre>",
        language: "ts",
      })
      .mockResolvedValueOnce({
        html: "<pre><code><span>next()</span></code></pre>",
        language: "ts",
      });
    vi.spyOn(shiki, "useShiki").mockReturnValue({ highlight, isReady: true });
    const edited = (text: string) =>
      response({
        kind: "message",
        mode: "live",
        messages: [
          { role: "assistant", text: ["```ts", text, "```"].join("\n") },
        ],
      });
    fetchMock
      .mockResolvedValueOnce(edited("old()"))
      .mockResolvedValueOnce(edited("next()"))
      .mockResolvedValueOnce(edited("next()"));
    await openWithCode();
    await tick(1000);
    expect(document.querySelector("code span")).toHaveTextContent("old()");
    await tick(2000);
    expect(document.querySelector("pre code")).toHaveTextContent("next()");
    await tick(1000);
    const highlighted = document.querySelector("code span");
    expect(highlighted).toHaveTextContent("next()");
    await tick(3000);
    expect(fetchMock).toHaveBeenCalledTimes(3);
    expect(document.querySelector("code span")).toBe(highlighted);
    expect(highlight).toHaveBeenCalledTimes(2);
  });

  it.each([
    "#/share",
    "#/share/",
    "#/share/..",
    "#/share/%2e%2e",
    `#/share/${code}/other`,
    `#/share/${code}?project=other`,
    `#/share/${code.toUpperCase()}`,
  ])(
    "rejects a malformed share route without falling through: %s",
    async (hash) => {
      await open(hash);
      expect(screen.getByRole("alert")).toHaveTextContent(
        "This link is unavailable.",
      );
      expect(fetchMock).not.toHaveBeenCalled();
      expect(workspace).not.toHaveBeenCalled();
    },
  );

  it.each([
    {
      ...snapshot,
      messages: [message, { role: "assistant", text: "Adjacent" }],
    },
    { ...snapshot, messages: [] },
    { ...snapshot, messages: [{ role: "tool", text: "Output" }] },
    { ...snapshot, messages: [{ ...message, atMs: 1e18 }] },
    { ...snapshot, mode: "write" },
    { ...app, bindings: ["secret"] },
  ])("refuses expanded or malformed projections", async (value) => {
    fetchMock.mockResolvedValueOnce(response(value));
    await open();
    expect(screen.getByRole("alert")).toBeInTheDocument();
    expect(document.querySelector("article, iframe")).toBeNull();
    expect(workspace).not.toHaveBeenCalled();
  });

  it.each(["snapshot", "live"])(
    "rechecks %s views and removes them on revocation",
    async (mode) => {
      fetchMock
        .mockResolvedValueOnce(response({ ...snapshot, mode }))
        .mockResolvedValueOnce(
          response({
            ...snapshot,
            mode,
            messages: [{ ...message, text: "Edited" }],
          }),
        )
        .mockResolvedValueOnce(
          new Response("private details", { status: 404 }),
        );
      await open();
      expect(screen.getByText("Selected")).toBeInTheDocument();
      await tick(3000);
      expect(screen.getByRole("article")).toHaveTextContent(
        mode === "snapshot" ? "Selected" : "Edited",
      );
      await tick(3000);
      expect(screen.queryByRole("article")).toBeNull();
      expect(screen.getByRole("alert")).toHaveTextContent(
        "This link is unavailable.",
      );
      expect(document.body.innerHTML).not.toContain("private details");
      await tick(9000);
      expect(fetchMock).toHaveBeenCalledTimes(3);
      expect(workspace).not.toHaveBeenCalled();
    },
  );

  it("follows live replies and fails closed when a check hangs", async () => {
    const live = { kind: "chat", mode: "live", messages: [message] };
    fetchMock
      .mockResolvedValueOnce(response(live))
      .mockResolvedValueOnce(
        response({
          ...live,
          messages: [message, { role: "assistant", text: "Reply" }],
        }),
      )
      .mockImplementationOnce(() => new Promise(() => undefined));
    await open();
    await tick(3000);
    expect(screen.getAllByRole("article")).toHaveLength(2);
    expect(screen.getByText("Reply")).toBeInTheDocument();
    await tick(9000);
    expect(fetchMock.mock.calls[2][1]?.signal?.aborted).toBe(true);
    expect(screen.queryByText("Reply")).toBeNull();
    expect(screen.getByRole("alert")).toBeInTheDocument();
    expect(workspace).not.toHaveBeenCalled();
  });

  it("does not widen a live message into a chat", async () => {
    const live = { ...snapshot, mode: "live" };
    fetchMock
      .mockResolvedValueOnce(response(live))
      .mockResolvedValueOnce(response({ ...live, kind: "chat" }));
    await open();
    await tick(3000);
    expect(screen.getByRole("alert")).toBeInTheDocument();
    expect(screen.queryByRole("article")).toBeNull();
  });

  it("replaces views on history writes and aborts the old request before showing another project", async () => {
    let complete: (response: Response) => void = () => undefined;
    fetchMock
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            complete = resolve;
          }),
      )
      .mockResolvedValueOnce(response(snapshot))
      .mockResolvedValueOnce(new Response(null, { status: 403 }));
    await open();
    act(() => window.history.replaceState(null, "", `#/share/${other}`));
    expect(fetchMock.mock.calls[0][1]?.signal?.aborted).toBe(true);
    complete(response(app));
    await tick();
    expect(screen.getByText("Selected")).toBeInTheDocument();
    expect(document.querySelector("iframe")).toBeNull();
    act(() => window.history.pushState(null, "", `/p/other/#/share/${other}`));
    expect(screen.queryByText("Selected")).toBeNull();
    await tick();
    expect(fetchMock.mock.calls[2][0]).toBe(
      `${origin}/p/other/v1/shared/${other}`,
    );
    expect(screen.getByRole("alert")).toBeInTheDocument();
    expect(workspace).not.toHaveBeenCalled();
    act(() => window.history.replaceState(null, "", "#/chat/mine"));
    expect(screen.getByRole("button", { name: "Send" })).toBeInTheDocument();
    await tick(9000);
    expect(fetchMock).toHaveBeenCalledTimes(3);
  });

  it("isolates a published app in an empty sandbox without SDK, binding access or navigation, and revokes it", async () => {
    fetchMock
      .mockResolvedValueOnce(response(app))
      .mockResolvedValueOnce(new Response(null, { status: 410 }));
    await open();
    expect(screen.getByText("Report")).toBeInTheDocument();
    const frame = screen.getByTitle("Read-only published app");
    expect(frame).toHaveAttribute("sandbox", "");
    expect(frame).toHaveAttribute("referrerpolicy", "no-referrer");
    expect(frame).not.toHaveAttribute("src");
    const doc = frame.getAttribute("srcdoc");
    expect(doc).toContain(
      "default-src 'none'; base-uri 'none'; form-action 'none'",
    );
    expect(doc).toContain(app.html);
    expect(doc).not.toMatch(/script|refact|allow-|postMessage/iu);
    expect(workspace).not.toHaveBeenCalled();
    await tick(3000);
    expect(frame).not.toBeInTheDocument();
    expect(screen.getByRole("alert")).toBeInTheDocument();
  });

  it.each([
    "<script>1</script>",
    '<a href="/">Go</a>',
    '<img src="/">',
    "<form></form>",
    '<meta http-equiv="refresh" content="0; url=/">',
    "<svg></svg>",
    '<div onclick="x">X</div>',
    "<style>div{}</style>",
    "<iframe></iframe>",
    "<button>Write</button>",
  ])("does not mount an unsafe fragment: %s", async (html) => {
    fetchMock.mockResolvedValueOnce(response({ ...app, html }));
    await open();
    expect(screen.getByRole("alert")).toBeInTheDocument();
    expect(document.querySelector("iframe")).toBeNull();
    expect(workspace).not.toHaveBeenCalled();
  });
});
