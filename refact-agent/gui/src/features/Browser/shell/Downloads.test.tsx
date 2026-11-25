import { screen, waitFor, within } from "@testing-library/react";
import { act } from "react-dom/test-utils";
import { http, HttpResponse } from "msw";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { ShellDownload } from "../../../services/refact/browserShellEvents";
import { server } from "../../../utils/mockServer";
import { updateConfig, type ConfigUpdate } from "../../Config/configSlice";
import { BrowserShell } from "./BrowserShell";
import { DownloadsButton } from "./DownloadsButton";
import { createShellCommandBus } from "./shellCommands";
import {
  applyShellFixture,
  renderWithShell,
  shellDownload,
  shellHistory,
} from "./testUtils";

const tab = { runtimeId: "runtime-a", tabId: "tab-a" };
const ideEndpoint = "http://127.0.0.1:28443";
const ideConfig = {
  host: "vscode",
  lspUrl: ideEndpoint,
  apiKey: "ide-token",
} as const;
const path = "/v1/browser/project/downloads/";

function renderDownloads(downloads: ShellDownload[], config?: ConfigUpdate) {
  const view = renderWithShell(<DownloadsButton {...tab} />);
  const history = shellHistory(tab.runtimeId);
  act(() => {
    if (config) view.store.dispatch(updateConfig(config));
    applyShellFixture(view.store, history.snapshot([], downloads));
  });
  return { ...view, history };
}

function button() {
  return screen.getByRole("button", { name: "Downloads" });
}

async function openDownloads(user: ReturnType<typeof renderDownloads>["user"]) {
  await user.click(button());
  return (await screen.findAllByRole("listitem")).map((item) => within(item));
}

function interceptSave() {
  const saved: { href: string; filename: string }[] = [];
  vi.spyOn(HTMLAnchorElement.prototype, "click").mockImplementation(function (
    this: HTMLAnchorElement,
  ) {
    saved.push({
      href: this.getAttribute("href") ?? "",
      filename: this.download,
    });
  });
  return saved;
}

afterEach(() => {
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe("Downloads toolbar", () => {
  it("shows weighted active progress, marks new completions, then clears the badge on open", async () => {
    const small = shellDownload("small", {
      state: "in_progress",
      received_bytes: 75,
      total_bytes: 100,
      available: false,
    });
    const large = shellDownload("large", {
      state: "in_progress",
      received_bytes: 25,
      total_bytes: 300,
      available: false,
    });
    const { store, history, user } = renderDownloads([]);
    expect(
      screen.queryByRole("button", { name: "Downloads" }),
    ).not.toBeInTheDocument();
    act(() =>
      applyShellFixture(
        store,
        history.next({ type: "download_updated", download: small }),
        history.next({ type: "download_updated", download: large }),
      ),
    );
    expect(
      screen.getByRole("progressbar", { name: "Downloads in progress" }),
    ).toHaveAttribute("aria-valuenow", "25");
    expect(button()).not.toHaveAccessibleDescription();

    act(() =>
      applyShellFixture(
        store,
        history.next({
          type: "download_updated",
          download: shellDownload("small"),
        }),
      ),
    );
    expect(button()).toHaveAccessibleDescription("1 new completed download");
    await openDownloads(user);
    expect(button()).not.toHaveAccessibleDescription();
    await user.keyboard("{Escape}");
    expect(screen.queryByText("small.bin")).not.toBeInTheDocument();
    expect(button()).toHaveFocus();
  });

  it("treats completed downloads in the first snapshot as already seen", () => {
    const { store, history } = renderDownloads([
      shellDownload("old"),
      shellDownload("live", { state: "in_progress", available: false }),
    ]);
    expect(button()).not.toHaveAccessibleDescription();
    act(() =>
      applyShellFixture(
        store,
        history.next({
          type: "download_updated",
          download: shellDownload("live"),
        }),
      ),
    );
    expect(button()).toHaveAccessibleDescription("1 new completed download");
  });

  it("shows indeterminate progress when an active download has no known total", () => {
    renderDownloads([
      shellDownload("unknown", { state: "in_progress", total_bytes: null }),
    ]);
    expect(
      screen.getByRole("progressbar", { name: "Downloads in progress" }),
    ).not.toHaveAttribute("aria-valuenow");
  });

  function renderBrowserShell() {
    const commands = createShellCommandBus();
    const view = renderWithShell(
      <BrowserShell
        {...tab}
        url="https://example.test"
        live
        disabled={false}
        run={() => Promise.resolve(true)}
        onError={() => undefined}
        commands={commands}
      >
        <div>Page content</div>
      </BrowserShell>,
    );
    act(() =>
      applyShellFixture(
        view.store,
        shellHistory().snapshot([], [shellDownload("menu-item")]),
      ),
    );
    return { ...view, commands };
  }

  it("opens the downloads list via the BrowserShell command", async () => {
    const { commands } = renderBrowserShell();
    act(() => expect(commands.dispatch("openDownloads")).toBe(true));
    expect(await screen.findByText("menu-item.bin")).toBeVisible();
  });

  it("keeps downloads open after selecting it from the menu and restores focus to the menu on Escape", async () => {
    const { user } = renderBrowserShell();
    const trigger = screen.getByRole("button", { name: "Browser menu" });
    await user.click(trigger);
    await user.click(screen.getByRole("menuitem", { name: "Downloads" }));
    await waitFor(() => {
      expect(screen.queryByRole("menu")).not.toBeInTheDocument();
      expect(screen.getByText("menu-item.bin")).toBeVisible();
      expect(
        screen.getByRole("button", { name: "Close downloads" }),
      ).toHaveFocus();
    });
    await user.keyboard("{Escape}");
    await waitFor(() => expect(trigger).toHaveFocus());
    expect(screen.queryByText("menu-item.bin")).not.toBeInTheDocument();
  });

  it("focuses the Find field after choosing Find from the menu and restores focus to the menu on Escape", async () => {
    const { user } = renderBrowserShell();
    const trigger = screen.getByRole("button", { name: "Browser menu" });
    await user.click(trigger);
    await user.click(screen.getByRole("menuitem", { name: "Find…" }));
    await waitFor(() =>
      expect(
        screen.getByRole("searchbox", { name: "Find in page" }),
      ).toHaveFocus(),
    );
    await user.keyboard("{Escape}");
    await waitFor(() => expect(trigger).toHaveFocus());
    expect(
      screen.queryByRole("searchbox", { name: "Find in page" }),
    ).not.toBeInTheDocument();
  });

  it("uses the fallback clipboard when the host denies navigator clipboard access", async () => {
    const download = shellDownload("copy");
    const { user } = renderDownloads([download]);
    vi.spyOn(navigator.clipboard, "writeText").mockRejectedValue(
      new Error("Denied"),
    );
    const previous = Object.getOwnPropertyDescriptor(document, "execCommand");
    const copied = vi.fn((command: string) => {
      expect(command).toBe("copy");
      expect(document.activeElement).toHaveValue(download.url);
      return true;
    });
    Object.defineProperty(document, "execCommand", {
      configurable: true,
      value: copied,
    });
    try {
      const [item] = await openDownloads(user);
      await user.click(item.getByRole("button", { name: "Copy link" }));
      await waitFor(() => expect(copied).toHaveBeenCalledOnce());
    } finally {
      if (previous) Object.defineProperty(document, "execCommand", previous);
      else Reflect.deleteProperty(document, "execCommand");
    }
  });

  it("shows safe filenames and origins, identifies agent downloads, and cancels, removes, and copies", async () => {
    const active = shellDownload("agent", {
      filename: "budget\u202e.exe",
      actor: "agent",
      origin: "https://downloads.example",
      state: "in_progress",
      total_bytes: 500,
      received_bytes: 100,
      available: false,
    });
    const finished = shellDownload("done", { started_ms: 0 });
    const { store, history, user } = renderDownloads([active, finished]);
    const clipboard = vi.spyOn(navigator.clipboard, "writeText");
    const mutations: { action: string; body: unknown }[] = [];
    server.use(
      http.post(`*${path}cancel`, async ({ request }) => {
        mutations.push({ action: "cancel", body: await request.json() });
        act(() =>
          applyShellFixture(
            store,
            history.next({
              type: "download_updated",
              download: { ...active, state: "canceled" },
            }),
          ),
        );
        return HttpResponse.json({ ok: true });
      }),
      http.post(`*${path}remove`, async ({ request }) => {
        mutations.push({ action: "remove", body: await request.json() });
        act(() =>
          applyShellFixture(
            store,
            history.next({
              type: "download_removed",
              download_id: finished.download_id,
            }),
          ),
        );
        return HttpResponse.json({ ok: true });
      }),
    );
    const [agent, done] = await openDownloads(user);
    expect(agent.getByText("budget⟨U+202E⟩.exe")).toBeVisible();
    expect(agent.getByText("agent")).toBeVisible();
    expect(agent.getByText("https://downloads.example")).toBeVisible();
    expect(
      agent.getByRole("progressbar", { name: "Download progress" }),
    ).toHaveProperty("value", 100);
    expect(
      agent.queryByRole("button", { name: "Save to this computer" }),
    ).not.toBeInTheDocument();
    expect(done.getByText("100 B")).toBeVisible();
    expect(done.queryByText("agent")).not.toBeInTheDocument();
    await user.click(done.getByRole("button", { name: "Copy link" }));
    expect(clipboard).toHaveBeenCalledWith(finished.url);
    await user.click(agent.getByRole("button", { name: "Cancel" }));
    expect(await agent.findByText("Canceled")).toBeVisible();
    await user.click(done.getByRole("button", { name: "Remove" }));
    await waitFor(() =>
      expect(screen.queryByText(finished.filename)).not.toBeInTheDocument(),
    );
    expect(mutations).toEqual([
      { action: "cancel", body: { download_id: "agent" } },
      { action: "remove", body: { download_id: "done" } },
    ]);
  });

  it("says how long the engine keeps saved copies and marks a removed copy unavailable", async () => {
    const kept = shellDownload("kept");
    const { store, history, user } = renderDownloads([kept]);
    const [item] = await openDownloads(user);
    expect(
      screen.getByText("Saved copies are removed from the engine after 1 hour"),
    ).toBeVisible();
    expect(
      item.getByRole("button", { name: "Save to this computer" }),
    ).toBeVisible();
    act(() =>
      applyShellFixture(
        store,
        history.next({
          type: "download_updated",
          download: { ...kept, available: false },
        }),
      ),
    );
    expect(await item.findByText("No longer available")).toBeVisible();
    expect(
      item.queryByRole("button", { name: "Save to this computer" }),
    ).not.toBeInTheDocument();
  });
});

describe("Save to this computer", () => {
  it.each([
    { label: "engine-served", prefix: "" },
    { label: "daemon-cookie", prefix: "/p/project-a" },
  ])(
    "uses an anchor without credentials in the URL in $label mode",
    async ({ prefix }) => {
      vi.stubGlobal("__REFACT_DAEMON_PROJECT_API_PREFIX__", prefix);
      const saved = interceptSave();
      const picker = vi.fn();
      vi.stubGlobal("showSaveFilePicker", picker);
      const { user } = renderDownloads(
        [shellDownload("report", { filename: "report.txt" })],
        {
          host: "web",
          engineServed: true,
          apiKey: "never-in-the-url",
        },
      );
      const [item] = await openDownloads(user);
      expect(saved).toEqual([]);
      await user.click(
        item.getByRole("button", { name: "Save to this computer" }),
      );
      expect(saved).toEqual([
        {
          href: `${prefix}${path}content?download_id=report`,
          filename: "report.txt",
        },
      ]);
      expect(picker).not.toHaveBeenCalled();
    },
  );

  it("gets the picker before fetching, then streams bearer-authenticated bytes to the selected file", async () => {
    const expected = ["A", "B"];
    const order: string[] = [];
    const received: string[] = [];
    const writes = new WritableStream<Uint8Array>({
      write: (data) => {
        received.push(new TextDecoder().decode(data));
      },
      close: () => {
        order.push("closed");
      },
    });
    const picker = vi.fn().mockImplementation(() => {
      order.push("picker");
      return Promise.resolve({ createWritable: () => Promise.resolve(writes) });
    });
    vi.stubGlobal("showSaveFilePicker", picker);
    let requestDetails: [string | null, string | null] | null = null;
    server.use(
      http.get(`${ideEndpoint}${path}content`, ({ request }) => {
        order.push("fetch");
        requestDetails = [
          new URL(request.url).searchParams.get("download_id"),
          request.headers.get("authorization"),
        ];
        return new HttpResponse(
          new ReadableStream<Uint8Array>({
            start(controller) {
              for (const data of expected)
                controller.enqueue(new TextEncoder().encode(data));
              controller.close();
            },
          }),
        );
      }),
    );
    const { user } = renderDownloads([shellDownload("stream")], ideConfig);
    const [item] = await openDownloads(user);
    await user.click(
      item.getByRole("button", { name: "Save to this computer" }),
    );
    await waitFor(() => expect(order).toEqual(["picker", "fetch", "closed"]));
    expect(picker).toHaveBeenCalledWith({ suggestedName: "stream.bin" });
    expect(requestDetails).toEqual(["stream", "Bearer ide-token"]);
    expect(received.join("")).toBe(expected.join(""));
  });

  it("aborts an awaiting bearer request when its download UI unmounts", async () => {
    vi.stubGlobal("showSaveFilePicker", undefined);
    const saved = interceptSave();
    const fetchContent = vi
      .spyOn(window, "fetch")
      .mockImplementation(() => new Promise<Response>(() => undefined));
    const { user, unmount } = renderDownloads(
      [shellDownload("pending")],
      ideConfig,
    );
    const [item] = await openDownloads(user);
    await user.click(
      item.getByRole("button", { name: "Save to this computer" }),
    );
    expect(fetchContent).toHaveBeenCalledOnce();
    const [, init] = fetchContent.mock.calls[0];
    expect(init?.signal?.aborted).toBe(false);
    unmount();
    expect(init?.signal?.aborted).toBe(true);
    expect(saved).toEqual([]);
  });

  it("discards a streaming file write on unmount", async () => {
    const write = vi.fn();
    const abort = vi.fn();
    const close = vi.fn();
    vi.stubGlobal("showSaveFilePicker", () =>
      Promise.resolve({
        createWritable: () =>
          Promise.resolve(
            new WritableStream<Uint8Array>({ write, abort, close }),
          ),
      }),
    );
    const body = new ReadableStream<Uint8Array>({
      start(controller) {
        controller.enqueue(new Uint8Array([42]));
      },
    });
    vi.spyOn(window, "fetch").mockResolvedValue(new Response(body));
    const { user, unmount } = renderDownloads(
      [shellDownload("partial")],
      ideConfig,
    );
    const [item] = await openDownloads(user);
    await user.click(
      item.getByRole("button", { name: "Save to this computer" }),
    );
    await waitFor(() =>
      expect(write).toHaveBeenCalledWith(
        new Uint8Array([42]),
        expect.anything(),
      ),
    );
    unmount();
    await waitFor(() => expect(abort).toHaveBeenCalledOnce());
    expect(close).not.toHaveBeenCalled();
  });

  it("rejects redirects without writing to the selected file or requesting the destination", async () => {
    const createWritable = vi.fn();
    const picker = vi.fn(() => Promise.resolve({ createWritable }));
    vi.stubGlobal("showSaveFilePicker", picker);
    const destination = vi.fn(() => new HttpResponse("not the requested file"));
    server.use(
      http.get(`${ideEndpoint}${path}content`, () =>
        HttpResponse.redirect(`${ideEndpoint}/unexpected`),
      ),
      http.get(`${ideEndpoint}/unexpected`, destination),
    );
    const { user } = renderDownloads([shellDownload("redirect")], ideConfig);
    const [item] = await openDownloads(user);
    await user.click(
      item.getByRole("button", { name: "Save to this computer" }),
    );
    expect(await item.findByRole("alert")).toBeVisible();
    expect(picker).toHaveBeenCalledOnce();
    expect(createWritable).not.toHaveBeenCalled();
    expect(destination).not.toHaveBeenCalled();
  });

  it("does not buffer a large bearer-only download until the user confirms the warning", async () => {
    vi.stubGlobal("showSaveFilePicker", undefined);
    const saved = interceptSave();
    const objectUrl = vi
      .spyOn(URL, "createObjectURL")
      .mockReturnValue("blob:fixture");
    let requests = 0;
    server.use(
      http.get(`${ideEndpoint}${path}content`, () => {
        requests++;
        return new HttpResponse("sample file", {
          headers: { "Content-Type": "application/octet-stream" },
        });
      }),
    );
    const bytes = 201 * 1_024 ** 2;
    const { user } = renderDownloads(
      [shellDownload("large", { total_bytes: bytes, received_bytes: bytes })],
      ideConfig,
    );
    const [item] = await openDownloads(user);
    await user.click(
      item.getByRole("button", { name: "Save to this computer" }),
    );
    expect(await item.findByRole("alert")).toHaveTextContent(/200 MB.*memory/i);
    expect(requests).toBe(0);
    expect(saved).toEqual([]);
    await user.click(item.getByRole("button", { name: "Save anyway" }));
    await waitFor(() =>
      expect(saved).toEqual([{ href: "blob:fixture", filename: "large.bin" }]),
    );
    expect(requests).toBe(1);
    const blob = objectUrl.mock.calls[0][0];
    expect(blob).toBeInstanceOf(Blob);
    expect(await (blob as Blob).text()).toBe("sample file");
  });
});
