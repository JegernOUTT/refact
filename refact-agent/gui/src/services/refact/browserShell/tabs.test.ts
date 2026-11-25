import { http, HttpResponse } from "msw";
import { afterEach, describe, expect, it, vi } from "vitest";
import { setUpStore } from "../../../app/store";
import { selectProjectBrowserStatus } from "../../../features/Browser/browserViews";
import "../../../features/Browser/shell/testUtils";
import { server } from "../../../utils/mockServer";
import { browserFaviconBlob, tabsApi } from "./tabs";

const status = (tabIds: string[], newTabId: string | null = null) => ({
  project_id: "p",
  running: true,
  connected: true,
  runtime_id: "runtime-a",
  active_tab: null,
  new_tab_id: newTabId,
  tabs: tabIds.map((tabId) => ({
    tab_id: tabId,
    url: `https://example.test/${tabId}`,
    title: tabId,
    active: false,
    name: null,
    opened_by_chat: null,
    last_chat: null,
    last_used_ms: null,
  })),
});

afterEach(() => {
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("browser tab ops", () => {
  it("sends contract tab ops and leaves publishing the status to the bus", async () => {
    const bodies: unknown[] = [];
    server.use(
      http.post("*/v1/browser/project/tab", async ({ request }) => {
        bodies.push(await request.json());
        return HttpResponse.json(status(["t1", "t2"], "t2"));
      }),
    );
    const store = setUpStore();
    const reply = await store
      .dispatch(
        tabsApi.endpoints.browserTabOp.initiate({
          op: "new",
          chat_id: "chat-a",
          opener_tab_id: "t1",
          background: true,
          initiator: "user",
        }),
      )
      .unwrap();
    expect(reply.new_tab_id).toBe("t2");
    expect(bodies).toEqual([
      {
        op: "new",
        chat_id: "chat-a",
        opener_tab_id: "t1",
        background: true,
        initiator: "user",
      },
    ]);
    expect(reply.tabs.map((tab) => tab.tab_id)).toEqual(["t1", "t2"]);
    expect(selectProjectBrowserStatus(store.getState())).toBeUndefined();
  });

  it("rejects a reply that is not a browser status", async () => {
    server.use(
      http.post("*/v1/browser/project/tab", () =>
        HttpResponse.json({ ok: true }),
      ),
    );
    const store = setUpStore();
    await expect(
      store
        .dispatch(
          tabsApi.endpoints.browserTabOp.initiate({ op: "reopen_closed" }),
        )
        .unwrap(),
    ).rejects.toMatchObject({ status: "CUSTOM_ERROR" });
  });
});

describe("browser favicons", () => {
  const args = { runtime_id: "runtime-a", tab_id: "t1", rev: 4 };

  it("keeps the favicon bytes and type without making an object URL", async () => {
    const seen: string[] = [];
    server.use(
      http.get("*/v1/browser/project/favicon", ({ request }) => {
        seen.push(new URL(request.url).search);
        return new HttpResponse(new Uint8Array([137, 80, 78, 71]), {
          headers: { "Content-Type": "image/png" },
        });
      }),
    );
    const create = vi.spyOn(URL, "createObjectURL");
    const store = setUpStore();
    const favicon = await store
      .dispatch(tabsApi.endpoints.browserFavicon.initiate(args))
      .unwrap();
    expect(seen).toEqual(["?runtime_id=runtime-a&tab_id=t1&rev=4"]);
    expect(favicon.mime).toBe("image/png");
    const blob = browserFaviconBlob(favicon);
    expect(blob.type).toBe("image/png");
    expect([...new Uint8Array(await blob.arrayBuffer())]).toEqual([
      137, 80, 78, 71,
    ]);
    expect(create).not.toHaveBeenCalled();
  });

  it("treats a reply that is not an image as no favicon", async () => {
    server.use(
      http.get(
        "*/v1/browser/project/favicon",
        () =>
          new HttpResponse("<script>alert(1)</script>", {
            headers: { "Content-Type": "text/html" },
          }),
      ),
    );
    const create = vi.spyOn(URL, "createObjectURL");
    const store = setUpStore();
    const result = await store.dispatch(
      tabsApi.endpoints.browserFavicon.initiate(args),
    );
    expect(result.data).toBeUndefined();
    expect(result.error).toMatchObject({ status: "CUSTOM_ERROR" });
    expect(create).not.toHaveBeenCalled();
  });
});
