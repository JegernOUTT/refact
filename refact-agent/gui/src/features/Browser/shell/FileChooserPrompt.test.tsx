import { delay, http, HttpResponse } from "msw";
import { StrictMode } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { setUpStore, type AppStore } from "../../../app/store";
import type { ShellChooser } from "../../../services/refact/browserShellEvents";
import { server } from "../../../utils/mockServer";
import {
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "../../../utils/test-utils";
import { FileChooserPrompt } from "./FileChooserPrompt";
import { applyShellFixture, shellHistory, shellTab } from "./testUtils";

const RUNTIME = "runtime-a";
const TAB = "tab-1";
const ENGINE_PATH = "/home/dev/.cache/refact/uploads/up-1/secret.bin";

let sequence = 0;

function chooserFixture(overrides: Partial<ShellChooser> = {}): ShellChooser {
  sequence += 1;
  return {
    chooser_id: "chooser-1",
    mode: "multiple",
    accept: [".txt", "image/*"],
    directory: false,
    frame_origin: "https://example.test",
    opened_ms: 1_000 + sequence,
    ...overrides,
  };
}

function Surface({ chooser }: { chooser: ShellChooser | null }) {
  return (
    <div>
      <input aria-label="Chat composer" />
      <div data-browser-shell="">
        <button type="button">Page input</button>
        {chooser && (
          <FileChooserPrompt
            runtimeId={RUNTIME}
            tabId={TAB}
            chooser={chooser}
          />
        )}
      </div>
    </div>
  );
}

type Focus = "page" | "composer" | "nowhere";

function focusFor(focus: Focus) {
  if (focus === "page")
    screen.getByRole("button", { name: "Page input" }).focus();
  else if (focus === "composer")
    screen.getByRole("textbox", { name: "Chat composer" }).focus();
}

function renderChooser(
  chooser: ShellChooser | null = chooserFixture(),
  focus: Focus = "page",
  store?: AppStore,
) {
  const view = render(<Surface chooser={null} />, store ? { store } : {});
  focusFor(focus);
  view.rerender(<Surface chooser={chooser} />);
  return {
    ...view,
    show: (next: ShellChooser | null) =>
      view.rerender(<Surface chooser={next} />),
  };
}

function agentStore(state: "holds the tab" | "is stepping" | "has finished") {
  const store = setUpStore();
  const history = shellHistory(RUNTIME);
  const agent = {
    chat_id: "chat-1",
    root_chat_id: null,
    batch_id: "batch-1",
    since_ms: 1,
    step: null,
  };
  const snapshot = history.snapshot([
    shellTab(TAB, state === "holds the tab" ? { agent } : {}),
  ]);
  applyShellFixture(
    store,
    snapshot,
    ...(state === "holds the tab"
      ? []
      : [
          history.next({
            type: "agent_activity",
            tab_id: TAB,
            chat_id: "chat-1",
            root_chat_id: null,
            batch_id: "batch-1",
            phase: state === "is stepping" ? "step" : "end",
          }),
        ]),
  );
  return store;
}

function setActivation(isActive: boolean | undefined) {
  if (isActive === undefined)
    Reflect.deleteProperty(navigator, "userActivation");
  else
    Object.defineProperty(navigator, "userActivation", {
      configurable: true,
      value: { isActive },
    });
}

type Picker = {
  accept: string;
  multiple: boolean;
  directory: boolean;
};

function watchPicker() {
  const opened: Picker[] = [];
  vi.spyOn(HTMLInputElement.prototype, "click").mockImplementation(function (
    this: HTMLInputElement,
  ) {
    opened.push({
      accept: this.accept,
      multiple: this.multiple,
      directory: this.hasAttribute("webkitdirectory"),
    });
  });
  return opened;
}

const fileInput = () => {
  const input = document.querySelector<HTMLInputElement>("input[type=file]");
  if (!input) throw new Error("no file input rendered");
  return input;
};

function pick(...files: File[]) {
  fireEvent.change(fileInput(), { target: { files } });
}

function engine(
  options: {
    begin?: () => Response | Promise<Response>;
    chunk?: (
      call: number,
    ) => Response | Promise<Response | undefined> | undefined;
    commit?: () => Response | Promise<Response>;
    cancel?: () => Response | Promise<Response>;
    abort?: () => Response | Promise<Response>;
  } = {},
) {
  const log: string[] = [];
  const bodies = {
    begin: [] as unknown[],
    cancel: [] as unknown[],
    abort: [] as unknown[],
  };
  let chunks = 0;
  const route = (path: string) => `*/v1/browser/project/${path}`;
  server.use(
    http.post(route("uploads/begin"), async ({ request }) => {
      log.push("begin");
      bodies.begin.push(await request.json());
      return (
        options.begin?.() ??
        HttpResponse.json({
          upload_id: "up-1",
          chunk_bytes: 4,
          max_total_bytes: 1_000,
        })
      );
    }),
    http.post(route("uploads/chunk"), async ({ request }) => {
      const offset = new URL(request.url).searchParams.get("offset");
      await request.arrayBuffer();
      log.push(`chunk@${offset}`);
      chunks += 1;
      const override = await options.chunk?.(chunks);
      if (override) return override;
      return HttpResponse.json({ received_bytes: Number(offset) + 4 });
    }),
    http.post(route("uploads/commit"), () => {
      log.push("commit");
      return options.commit?.() ?? HttpResponse.json({ ok: true, files: 1 });
    }),
    http.post(route("uploads/abort"), async ({ request }) => {
      log.push("abort");
      bodies.abort.push(await request.json());
      return options.abort?.() ?? HttpResponse.json({ ok: true });
    }),
    http.post(route("chooser/cancel"), async ({ request }) => {
      log.push("chooser-cancel");
      bodies.cancel.push(await request.json());
      return options.cancel?.() ?? HttpResponse.json({ ok: true });
    }),
  );
  return { log, bodies };
}

const refusal = (status: number, code: string, detail = `engine: ${code}`) =>
  HttpResponse.json({ detail, code }, { status });

function gate() {
  let open: () => void = () => undefined;
  const opened = new Promise<void>((resolve) => {
    open = () => resolve();
  });
  return { opened, open };
}

const text = (name: string, content: string) =>
  new File([content], name, { type: "text/plain" });

const cancelBody = {
  runtime_id: RUNTIME,
  tab_id: TAB,
  chooser_id: "chooser-1",
};

afterEach(() => {
  Reflect.deleteProperty(navigator, "userActivation");
  vi.restoreAllMocks();
});

describe("FileChooserPrompt with a valid user activation while the user works in the browser surface", () => {
  it.each([
    [
      "several files",
      () => chooserFixture(),
      { accept: ".txt,image/*", multiple: true, directory: false },
      "files",
    ],
    [
      "one file",
      () => chooserFixture({ mode: "single", accept: [".pdf"] }),
      { accept: ".pdf", multiple: false, directory: false },
      "a file",
    ],
    [
      "a folder",
      () => chooserFixture({ directory: true, accept: [] }),
      { accept: "", multiple: true, directory: true },
      "a folder",
    ],
  ])(
    "opens the native picker for %s at once and keeps naming the page that asked",
    (_label, make, expected, wanted) => {
      setActivation(true);
      const opened = watchPicker();
      renderChooser(make());
      expect(opened).toEqual([expected]);
      expect(
        screen.getByRole("group", { name: "File upload request" }),
      ).toHaveTextContent(`Choosing ${wanted} for https://example.test…`);
    },
  );

  it("keeps Choose files and Cancel available while its picker is open, so a browser that never reports the dismissal cannot strand the user", () => {
    setActivation(true);
    watchPicker();
    renderChooser();
    const bar = screen.getByRole("group", { name: "File upload request" });
    expect(
      within(bar).getByRole("button", { name: "Choose files…" }),
    ).toBeEnabled();
    expect(within(bar).getByRole("button", { name: "Cancel" })).toBeEnabled();
  });

  it("opens the picker once even when effects run twice, as in strict mode", () => {
    setActivation(true);
    const opened = watchPicker();
    const chooser = chooserFixture();
    const view = render(
      <StrictMode>
        <Surface chooser={null} />
      </StrictMode>,
    );
    focusFor("page");
    view.rerender(
      <StrictMode>
        <Surface chooser={chooser} />
      </StrictMode>,
    );
    expect(opened).toHaveLength(1);
  });

  it("cancels the chooser when the user dismisses that picker", async () => {
    setActivation(true);
    watchPicker();
    const { log, bodies } = engine();
    renderChooser();
    fireEvent(fileInput(), new Event("cancel"));
    fireEvent(fileInput(), new Event("cancel"));
    await waitFor(() => expect(bodies.cancel).toEqual([cancelBody]));
    expect(log).toEqual(["chooser-cancel"]);
  });

  it("cancels the chooser when the picker closes with no file", async () => {
    setActivation(true);
    watchPicker();
    const { bodies } = engine();
    renderChooser();
    pick();
    await waitFor(() => expect(bodies.cancel).toEqual([cancelBody]));
  });

  it("uploads what the user picked and shows the progress", async () => {
    setActivation(true);
    watchPicker();
    const holdSecond = gate();
    const { log, bodies } = engine({
      chunk: async (call) => {
        if (call === 2) await holdSecond.opened;
        return undefined;
      },
    });
    renderChooser();
    pick(text("a.txt", "01234567"));

    const group = await screen.findByRole("group", {
      name: "File upload request",
    });
    await waitFor(() =>
      expect(within(group).getByRole("progressbar")).toHaveAttribute(
        "value",
        "50",
      ),
    );
    expect(group).toHaveTextContent("Uploading 1 file");
    expect(group).toHaveTextContent("50%");
    expect(
      within(group).queryByRole("button", { name: "Choose files…" }),
    ).toBeNull();
    expect(within(group).getByRole("button", { name: "Cancel" })).toBeEnabled();

    holdSecond.open();
    expect(await screen.findByText("Sent to the page.")).toBeInTheDocument();
    expect(log).toEqual(["begin", "chunk@0", "chunk@4", "commit"]);
    expect(bodies.begin).toEqual([
      {
        runtime_id: RUNTIME,
        tab_id: TAB,
        chooser_id: "chooser-1",
        files: [{ name: "a.txt", size: 8, type: "text/plain" }],
      },
    ]);
  });
});

describe("FileChooserPrompt without a usable user activation", () => {
  it.each([
    ["an expired activation", false],
    ["a browser without the activation API", undefined],
  ])(
    "asks with an info bar after %s and opens nothing",
    (_label, activation) => {
      setActivation(activation);
      const opened = watchPicker();
      renderChooser();
      const bar = screen.getByRole("group", { name: "File upload request" });
      expect(bar).toHaveTextContent(
        "https://example.test wants files from your computer.",
      );
      expect(
        within(bar).getByRole("button", { name: "Choose files…" }),
      ).toBeEnabled();
      expect(within(bar).getByRole("button", { name: "Cancel" })).toBeEnabled();
      expect(opened).toEqual([]);
    },
  );

  it("opens the picker with the page's constraints only when the user clicks Choose files", async () => {
    setActivation(false);
    const opened = watchPicker();
    const { user } = renderChooser(chooserFixture({ accept: [".csv"] }));
    await user.click(screen.getByRole("button", { name: "Choose files…" }));
    expect(opened).toEqual([
      { accept: ".csv", multiple: true, directory: false },
    ]);
  });

  it("says what kind of thing the page wants", () => {
    setActivation(false);
    const { show } = renderChooser(chooserFixture({ mode: "single" }));
    expect(screen.getByRole("group")).toHaveTextContent("wants a file from");
    show(chooserFixture({ directory: true, chooser_id: "chooser-2" }));
    expect(screen.getByRole("group")).toHaveTextContent("wants a folder from");
    expect(
      screen.getByRole("button", { name: "Choose folder…" }),
    ).toBeInTheDocument();
  });

  it("shows the page's origin with invisible characters made visible", () => {
    setActivation(false);
    renderChooser(
      chooserFixture({ frame_origin: "https://exa\u202Emple.test" }),
    );
    expect(screen.getByRole("group")).toHaveTextContent(
      "https://exa⟨U+202E⟩mple.test wants files",
    );
  });

  it("keeps asking when the user dismisses a picker the bar opened", async () => {
    setActivation(false);
    watchPicker();
    const { log } = engine();
    const { user } = renderChooser();
    await user.click(screen.getByRole("button", { name: "Choose files…" }));
    fireEvent(fileInput(), new Event("cancel"));
    await new Promise((resolve) => setTimeout(resolve, 30));
    expect(log).toEqual([]);
    expect(screen.getByRole("button", { name: "Choose files…" })).toBeEnabled();
  });

  it("cancels the chooser from the info bar", async () => {
    setActivation(false);
    const { bodies } = engine();
    const { user } = renderChooser();
    await user.click(screen.getByRole("button", { name: "Cancel" }));
    await waitFor(() => expect(bodies.cancel).toEqual([cancelBody]));
    expect(screen.getByRole("button", { name: "Cancel" })).toBeDisabled();
    expect(
      screen.getByRole("button", { name: "Choose files…" }),
    ).toBeDisabled();
  });

  it("uploads from the info bar and lets the engine close the prompt", async () => {
    setActivation(false);
    watchPicker();
    const { log } = engine();
    const { user, show } = renderChooser();
    await user.click(screen.getByRole("button", { name: "Choose files…" }));
    pick(text("a.txt", "0123"), text("b.txt", "4567"));
    expect(await screen.findByText("Sent to the page.")).toBeInTheDocument();
    expect(log).toEqual(["begin", "chunk@0", "chunk@0", "commit"]);
    expect(
      screen.queryByRole("button", { name: /Choose|Cancel|Try again/ }),
    ).toBeNull();

    show(null);
    expect(screen.queryByRole("group")).toBeNull();
  });
});

describe("FileChooserPrompt cancel and teardown", () => {
  it("stops the upload and releases it before cancelling the chooser", async () => {
    setActivation(false);
    watchPicker();
    const hold = gate();
    const releasing = gate();
    const { log, bodies } = engine({
      chunk: async () => {
        await hold.opened;
        return undefined;
      },
      abort: async () => {
        await releasing.opened;
        return HttpResponse.json({ ok: true });
      },
    });
    const { user } = renderChooser();
    await user.click(screen.getByRole("button", { name: "Choose files…" }));
    pick(text("a.txt", "01234567"));
    await waitFor(() => expect(log).toContain("chunk@0"));

    await user.click(screen.getByRole("button", { name: "Cancel" }));
    await waitFor(() => expect(bodies.abort).toEqual([{ upload_id: "up-1" }]));
    await new Promise((resolve) => setTimeout(resolve, 30));
    expect(bodies.cancel).toEqual([]);

    releasing.open();
    await waitFor(() => expect(bodies.cancel).toEqual([cancelBody]));
    expect(log).toEqual(["begin", "chunk@0", "abort", "chooser-cancel"]);
    hold.open();
  });

  it("releases a running upload when the prompt goes away", async () => {
    setActivation(false);
    watchPicker();
    const { log, bodies } = engine({
      chunk: async () => {
        await delay("infinite");
        return undefined;
      },
    });
    const { user, show } = renderChooser();
    await user.click(screen.getByRole("button", { name: "Choose files…" }));
    pick(text("a.txt", "01234567"));
    await waitFor(() => expect(log).toContain("chunk@0"));

    show(null);

    await waitFor(() => expect(bodies.abort).toEqual([{ upload_id: "up-1" }]));
    expect(log).not.toContain("commit");
    expect(log).not.toContain("chooser-cancel");
  });

  it("stays quiet when the chooser is already gone on cancel", async () => {
    setActivation(false);
    const { log } = engine({ cancel: () => refusal(409, "stale_prompt") });
    const { user } = renderChooser();
    await user.click(screen.getByRole("button", { name: "Cancel" }));
    await waitFor(() => expect(log).toEqual(["chooser-cancel"]));
    expect(screen.queryByRole("alert")).toBeNull();
    expect(screen.getByRole("button", { name: "Cancel" })).toBeDisabled();
  });

  it("reports another cancel failure and lets the user try again", async () => {
    setActivation(false);
    let calls = 0;
    const { bodies } = engine({
      cancel: () =>
        ++calls === 1
          ? HttpResponse.json({ detail: "Engine is busy" }, { status: 500 })
          : HttpResponse.json({ ok: true }),
    });
    const { user } = renderChooser();
    await user.click(screen.getByRole("button", { name: "Cancel" }));
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Engine is busy",
    );
    await user.click(screen.getByRole("button", { name: "Cancel" }));
    await waitFor(() => expect(bodies.cancel).toHaveLength(2));
    await waitFor(() => expect(screen.queryByRole("alert")).toBeNull());
  });
});

describe("FileChooserPrompt when the tab is busy at commit", () => {
  const busy = () => refusal(409, "tab_busy", "busy with the agent");

  it("offers Try again instead of Choose files and re-sends only the commit", async () => {
    setActivation(false);
    watchPicker();
    let commits = 0;
    const { log } = engine({
      commit: () =>
        ++commits === 1 ? busy() : HttpResponse.json({ ok: true, files: 1 }),
    });
    const { user } = renderChooser();
    await user.click(screen.getByRole("button", { name: "Choose files…" }));
    pick(text("a.txt", "0123"));

    expect(await screen.findByRole("alert")).toHaveTextContent(
      "This tab is busy right now. Try again in a moment.",
    );
    expect(screen.queryByRole("button", { name: "Choose files…" })).toBeNull();
    expect(screen.getByRole("button", { name: "Cancel" })).toBeEnabled();

    await user.click(screen.getByRole("button", { name: "Try again" }));

    expect(await screen.findByText("Sent to the page.")).toBeInTheDocument();
    expect(log).toEqual(["begin", "chunk@0", "commit", "commit"]);
  });

  it("releases the staged files and then cancels the chooser", async () => {
    setActivation(false);
    watchPicker();
    const { log, bodies } = engine({ commit: busy });
    const { user } = renderChooser();
    await user.click(screen.getByRole("button", { name: "Choose files…" }));
    pick(text("a.txt", "0123"));
    await screen.findByRole("button", { name: "Try again" });

    await user.click(screen.getByRole("button", { name: "Cancel" }));

    await waitFor(() => expect(bodies.cancel).toEqual([cancelBody]));
    expect(log).toEqual([
      "begin",
      "chunk@0",
      "commit",
      "abort",
      "chooser-cancel",
    ]);
    expect(bodies.abort).toEqual([{ upload_id: "up-1" }]);
  });
});

describe("FileChooserPrompt does not open the native picker for activation that has nothing to do with the page's request", () => {
  it("shows an info bar naming the page when the activation came from typing in the chat composer", () => {
    setActivation(true);
    const opened = watchPicker();
    renderChooser(
      chooserFixture({ frame_origin: "https://evil.example" }),
      "composer",
    );
    expect(opened).toEqual([]);
    const bar = screen.getByRole("group", { name: "File upload request" });
    expect(bar).toHaveTextContent(
      "https://evil.example wants files from your computer.",
    );
    expect(
      within(bar).getByRole("button", { name: "Choose files…" }),
    ).toBeEnabled();
  });

  it("shows an info bar when nothing in the app has focus", () => {
    setActivation(true);
    const opened = watchPicker();
    renderChooser(chooserFixture(), "nowhere");
    expect(opened).toEqual([]);
    expect(
      screen.getByRole("button", { name: "Choose files…" }),
    ).toBeInTheDocument();
  });

  it("opens the picker for a chooser only once: a remount while an activation is valid shows the bar and cancels nothing", async () => {
    setActivation(true);
    const opened = watchPicker();
    const { log } = engine();
    const chooser = chooserFixture();
    const { show } = renderChooser(chooser);
    expect(opened).toHaveLength(1);

    show(null);
    focusFor("page");
    show(chooser);

    expect(opened).toHaveLength(1);
    expect(screen.getByRole("group")).toHaveTextContent(
      "https://example.test wants files from your computer.",
    );
    fireEvent(fileInput(), new Event("cancel"));
    await new Promise((resolve) => setTimeout(resolve, 30));
    expect(log).toEqual([]);
  });

  it("decides once per chooser, so a remount after an info bar does not open the picker either", () => {
    setActivation(true);
    const opened = watchPicker();
    const chooser = chooserFixture();
    const { show } = renderChooser(chooser, "composer");
    expect(opened).toEqual([]);

    show(null);
    focusFor("page");
    show(chooser);

    expect(opened).toEqual([]);
  });

  it.each([
    ["holds the tab", 0],
    ["is stepping", 0],
    ["has finished", 1],
  ] as const)(
    "while the agent %s, the picker opens %i time(s)",
    (state, expectedOpens) => {
      setActivation(true);
      const opened = watchPicker();
      renderChooser(chooserFixture(), "page", agentStore(state));
      expect(opened).toHaveLength(expectedOpens);
      expect(
        screen.getByRole("group", { name: "File upload request" }),
      ).toBeInTheDocument();
    },
  );
});

describe("FileChooserPrompt when the commit's outcome is unknown", () => {
  const unknown = () =>
    HttpResponse.json(
      {
        detail: `the browser did not confirm the files at ${ENGINE_PATH}`,
        code: "invalid_request",
      },
      { status: 502 },
    );

  it.each([
    ["a bad gateway", unknown],
    ["a lost connection", () => HttpResponse.error()],
  ])(
    "offers Try again after %s and re-sends only the commit",
    async (_label, failure) => {
      setActivation(false);
      watchPicker();
      let commits = 0;
      const { log } = engine({
        commit: () =>
          ++commits === 1
            ? failure()
            : HttpResponse.json({ ok: true, files: 1 }),
      });
      const { user } = renderChooser();
      await user.click(screen.getByRole("button", { name: "Choose files…" }));
      pick(text("a.txt", "0123"));

      expect(await screen.findByRole("alert")).toHaveTextContent(
        "We could not confirm that the page received the files. Try again.",
      );
      expect(document.body).not.toHaveTextContent(ENGINE_PATH);
      expect(
        screen.queryByRole("button", { name: "Choose files…" }),
      ).toBeNull();
      expect(screen.getByRole("button", { name: "Cancel" })).toBeEnabled();

      await user.click(screen.getByRole("button", { name: "Try again" }));

      expect(await screen.findByText("Sent to the page.")).toBeInTheDocument();
      expect(log).toEqual(["begin", "chunk@0", "commit", "commit"]);
    },
  );

  it("releases the staged files on Cancel, and only then cancels the chooser", async () => {
    setActivation(false);
    watchPicker();
    const { log, bodies } = engine({ commit: unknown });
    const { user } = renderChooser();
    await user.click(screen.getByRole("button", { name: "Choose files…" }));
    pick(text("a.txt", "0123"));
    await screen.findByRole("button", { name: "Try again" });

    await user.click(screen.getByRole("button", { name: "Cancel" }));

    await waitFor(() => expect(bodies.cancel).toEqual([cancelBody]));
    expect(log).toEqual([
      "begin",
      "chunk@0",
      "commit",
      "abort",
      "chooser-cancel",
    ]);
    expect(bodies.abort).toEqual([{ upload_id: "up-1" }]);
  });

  it("counts a stale answer to the retried commit as sent, since the first commit may have gone through", async () => {
    setActivation(false);
    watchPicker();
    let commits = 0;
    engine({
      commit: () =>
        ++commits === 1 ? unknown() : refusal(409, "stale_prompt"),
    });
    const { user } = renderChooser();
    await user.click(screen.getByRole("button", { name: "Choose files…" }));
    pick(text("a.txt", "0123"));
    await user.click(await screen.findByRole("button", { name: "Try again" }));

    expect(await screen.findByText("Sent to the page.")).toBeInTheDocument();
    expect(screen.queryByRole("alert")).toBeNull();
  });
});

describe("FileChooserPrompt failures", () => {
  it("explains a quota refusal in fixed words and offers another try", async () => {
    setActivation(false);
    watchPicker();
    engine({
      begin: () =>
        refusal(413, "quota_exceeded", `no room under ${ENGINE_PATH}`),
    });
    const { user } = renderChooser();
    await user.click(screen.getByRole("button", { name: "Choose files…" }));
    pick(text("big.bin", "0123"));

    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Those files are too large to upload to the browser.",
    );
    expect(document.body).not.toHaveTextContent(ENGINE_PATH);
    expect(document.body).not.toHaveTextContent("/home/dev");
    expect(screen.getByRole("button", { name: "Choose files…" })).toBeEnabled();
    expect(screen.getByRole("button", { name: "Cancel" })).toBeEnabled();
  });

  it("explains that the page's field disappeared, without engine details", async () => {
    setActivation(false);
    watchPicker();
    engine({
      commit: () =>
        refusal(410, "upload_target_gone", `node removed at ${ENGINE_PATH}`),
    });
    const { user } = renderChooser();
    await user.click(screen.getByRole("button", { name: "Choose files…" }));
    pick(text("a.txt", "0123"));

    expect(await screen.findByRole("alert")).toHaveTextContent(
      "The page no longer has a file field waiting for these files.",
    );
    expect(document.body).not.toHaveTextContent(ENGINE_PATH);
  });

  it("shows nothing but generic words for an unexpected engine failure", async () => {
    setActivation(false);
    watchPicker();
    engine({
      begin: () =>
        HttpResponse.json(
          { detail: `cannot create ${ENGINE_PATH}` },
          { status: 500 },
        ),
    });
    const { user } = renderChooser();
    await user.click(screen.getByRole("button", { name: "Choose files…" }));
    pick(text("a.txt", "0123"));
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "The upload failed. Try again.",
    );
    expect(document.body).not.toHaveTextContent(ENGINE_PATH);
  });

  it("closes quietly when the chooser went away during the upload", async () => {
    setActivation(false);
    watchPicker();
    engine({ begin: () => refusal(409, "stale_prompt") });
    const { user } = renderChooser();
    await user.click(screen.getByRole("button", { name: "Choose files…" }));
    pick(text("a.txt", "0123"));
    await waitFor(() => expect(screen.queryByRole("progressbar")).toBeNull());
    expect(screen.queryByRole("alert")).toBeNull();
    expect(
      screen.queryByRole("button", { name: /Choose|Cancel|Try again/ }),
    ).toBeNull();
  });

  it("starts a following chooser of the same page from scratch", async () => {
    setActivation(false);
    watchPicker();
    engine({ begin: () => refusal(413, "quota_exceeded") });
    const { user, show } = renderChooser();
    await user.click(screen.getByRole("button", { name: "Choose files…" }));
    pick(text("a.txt", "0123"));
    await screen.findByRole("alert");

    show(chooserFixture({ chooser_id: "chooser-2" }));
    expect(screen.queryByRole("alert")).toBeNull();
    expect(screen.getByRole("button", { name: "Choose files…" })).toBeEnabled();
  });
});
