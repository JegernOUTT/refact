import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import * as testUtils from "react-dom/test-utils";
import { render, screen, waitFor } from "../../utils/test-utils";
import {
  browserSettingsRequests,
  type BrowserSettingsSnapshot,
} from "../../services/refact/browserSettings";
import {
  topicKeyId,
  type ProjectionFrame,
} from "../../services/refact/eventBus/protocol";
import { busProjectionReceived } from "../../services/refact/eventBus/store";
import { BrowserSettingsSection } from "./BrowserSettingsSection";

const { act } = testUtils as unknown as { act: (callback: () => void) => void };

const browserSettings: BrowserSettingsSnapshot = {
  protected_launch_revision: "revision-1",
  launch: {
    chrome_path: "/usr/bin/chromium",
    headless: false,
    chromium_sandbox: true,
    ignore_https_errors: true,
    mask_passwords: true,
    extra_args: [],
    downloads_dir: "/tmp/downloads",
    proxy_server: "",
    proxy_bypass: "",
    gpu: "disabled",
  },
  lifecycle: {
    idle_timeout_secs: 600,
    evict_idle_attached: false,
    monitor_interval_secs: 10,
    relaunch_settle_ms: 800,
  },
  viewport: {
    desktop: { width: 1440, height: 900, scale_factor: 2 },
    mobile: { width: 390, height: 844, scale_factor: 3 },
    tablet: { width: 834, height: 1112, scale_factor: 2 },
  },
  timing: {
    default_wait_timeout_ms: 5000,
    max_wait_timeout_ms: 60000,
    default_poll_interval_ms: 200,
  },
  capture: {
    default_aria_snapshot_chars: 20000,
    max_aria_snapshot_chars: 100000,
    max_dom_snapshot_chars: 100000,
    max_inline_snapshot_bytes: 6144,
    max_extract_links: 500,
    max_extract_table_rows: 100,
    default_all_texts: 50,
    max_eval_result_chars: 65536,
  },
};

const protectedLaunch = {
  extra_args: ["--disable-gpu", "--lang=en", "--hosts=one,two"],
  proxy_server: "http://user:fixture@proxy.test",
  proxy_bypass: "localhost",
};

function snapshot(payload = browserSettings, seq = "1"): ProjectionFrame {
  return {
    v: 1,
    topic: "settings.browser",
    scope: { kind: "project", project_id: "fixture" },
    type: "snapshot",
    epoch: "test-epoch",
    seq,
    subscription_revision: 1,
    payload,
  };
}

function renderSettings() {
  const frame = snapshot();
  const id = topicKeyId(frame);
  const rendered = render(<BrowserSettingsSection />, {
    preloadedState: {
      eventBus: {
        status: "connected",
        identity: {
          kind: "worker",
          project_id: "fixture",
          instance_id: "test",
        },
        byKey: { [id]: { frame, ready: true } },
      },
    },
  });
  return {
    ...rendered,
    publish: (payload: BrowserSettingsSnapshot) => {
      act(() => {
        rendered.store.dispatch(
          busProjectionReceived({
            id,
            projection: { frame: snapshot(payload, "2"), ready: true },
          }),
        );
      });
    },
  };
}

const fetchMock = vi.fn<typeof fetch>();

beforeEach(() => {
  fetchMock.mockReset().mockImplementation((input, init) => {
    const path = new URL(String(input)).pathname;
    if (init?.method !== "POST") throw new Error(`Unexpected ${path} request`);
    if (path === "/v1/browser-settings/reveal-launch") {
      return Promise.resolve(
        Response.json({
          revision: "revision-1",
          launch: protectedLaunch,
        }),
      );
    }
    if (path !== "/v1/browser-settings")
      throw new Error(`Unexpected ${path} request`);
    return Promise.resolve(new Response(null, { status: 204 }));
  });
  vi.stubGlobal("fetch", fetchMock);
});

afterEach(() => vi.unstubAllGlobals());

describe("BrowserSettingsSection", () => {
  it("uses the daemon project route without overriding its credentials", async () => {
    vi.stubGlobal("__REFACT_DAEMON_PROJECT_API_PREFIX__", "/p/project-test");
    fetchMock.mockResolvedValueOnce(new Response(null, { status: 204 }));

    await browserSettingsRequests("", "generic-api-key").save(
      { launch: { headless: true } },
      new AbortController().signal,
    );

    const [input, init] = fetchMock.mock.calls[0];
    expect(new URL(String(input)).pathname).toBe(
      "/p/project-test/v1/browser-settings",
    );
    expect(new Headers(init?.headers).has("authorization")).toBe(false);
    expect(init?.credentials).toBe("same-origin");
  });

  it("renders redacted bus values without any passive HTTP read", () => {
    renderSettings();

    expect(screen.getByRole("textbox", { name: "Chrome path" })).toHaveValue(
      "/usr/bin/chromium",
    );
    expect(
      screen.getByRole("spinbutton", { name: "Desktop width" }),
    ).toHaveValue(1440);
    expect(
      screen.queryByRole("textbox", { name: "Extra arguments" }),
    ).not.toBeInTheDocument();
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it("saves only the field edited, keeping private launch values untouched", async () => {
    const { user } = renderSettings();

    const timeout = screen.getByRole("spinbutton", {
      name: "Idle timeout seconds",
    });
    await user.clear(timeout);
    await user.type(timeout, "900");
    await user.click(screen.getByRole("button", { name: "Save" }));

    expect(fetchMock).toHaveBeenCalledOnce();
    expect(fetchMock).toHaveBeenCalledWith(
      expect.any(URL),
      expect.objectContaining({
        method: "POST",
        body: JSON.stringify({ lifecycle: { idle_timeout_secs: 900 } }),
      }),
    );
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Save" })).toBeDisabled(),
    );
    expect(timeout).toHaveValue(900);
  });

  it("reveals private values only on request and saves an explicit clear", async () => {
    const { user, store } = renderSettings();
    await user.click(
      screen.getByRole("button", { name: "Reveal private settings" }),
    );
    expect(fetchMock).toHaveBeenCalledOnce();
    expect(fetchMock).toHaveBeenCalledWith(
      expect.any(URL),
      expect.objectContaining({
        method: "POST",
        cache: "no-store",
        redirect: "error",
        credentials: "same-origin",
      }),
    );
    expect(
      await screen.findByRole("textbox", { name: "Extra arguments" }),
    ).toHaveValue("--disable-gpu\n--lang=en\n--hosts=one,two");
    expect(screen.getByRole("button", { name: "Save" })).toBeDisabled();
    expect(JSON.stringify(store.getState())).not.toContain(
      "fixture@proxy.test",
    );

    await user.clear(screen.getByRole("textbox", { name: "Proxy bypass" }));
    await user.click(screen.getByRole("button", { name: "Save" }));
    expect(fetchMock).toHaveBeenCalledTimes(2);
    expect(fetchMock).toHaveBeenLastCalledWith(
      expect.any(URL),
      expect.objectContaining({
        body: JSON.stringify({
          launch: { proxy_bypass: "" },
          protected_launch_revision: "revision-1",
        }),
      }),
    );
    expect(
      await screen.findByRole("button", { name: "Reveal private settings" }),
    ).toBeEnabled();
  });

  it("clears revealed private values after bus invalidation without refetching", async () => {
    const { user, publish } = renderSettings();
    await user.click(
      screen.getByRole("button", { name: "Reveal private settings" }),
    );
    expect(
      await screen.findByRole("textbox", { name: "Proxy server" }),
    ).toHaveValue(protectedLaunch.proxy_server);

    publish({ ...browserSettings, protected_launch_revision: "revision-2" });

    expect(
      screen.queryByRole("textbox", { name: "Proxy server" }),
    ).not.toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Reveal private settings" }),
    ).toBeEnabled();
    expect(fetchMock).toHaveBeenCalledOnce();
  });

  it("saves browsing-history opt-out without changing other settings", async () => {
    const { user } = renderSettings();
    const history = screen.getByRole("switch", {
      name: "Save browsing history",
    });
    expect(history).toBeChecked();
    await user.click(history);
    expect(history).not.toBeChecked();
    await user.click(screen.getByRole("button", { name: "Save" }));
    expect(fetchMock).toHaveBeenCalledOnce();
    expect(fetchMock).toHaveBeenCalledWith(
      expect.any(URL),
      expect.objectContaining({
        method: "POST",
        body: JSON.stringify({ history_enabled: false }),
      }),
    );
  });

  it("renders a backend validation error", async () => {
    fetchMock.mockResolvedValueOnce(
      Response.json({ detail: "Idle timeout is invalid" }, { status: 400 }),
    );
    const { user } = renderSettings();

    await user.click(screen.getByRole("switch", { name: "Headless" }));
    await user.click(screen.getByRole("button", { name: "Save" }));

    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Could not save browser settings: Idle timeout is invalid",
    );
  });
});
