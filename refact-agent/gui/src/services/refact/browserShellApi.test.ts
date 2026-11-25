import { http, HttpResponse } from "msw";
import { describe, expect, it } from "vitest";
import { setUpStore } from "../../app/store";
import { updateConfig } from "../../features/Config/configSlice";
import { server } from "../../utils/mockServer";
import {
  browserShellApi,
  browserShellError,
  browserShellErrorMessage,
  isShellNotImplemented,
  isShellStalePrompt,
  isShellStaleRuntime,
  isShellTabBusy,
  isShellTabGone,
  isShellUntrustedCaller,
  shellTabBusyHolder,
  type BrowserShellRequest,
} from "./browserShellApi";

const probeApi = browserShellApi.injectEndpoints({
  endpoints: (build) => ({
    shellProbe: build.mutation<unknown, BrowserShellRequest>({
      query: (request) => request,
    }),
  }),
});

function engineStore() {
  const store = setUpStore();
  store.dispatch(
    updateConfig({ lspUrl: "http://engine.test", apiKey: "secret" }),
  );
  return store;
}

const probe = (request: BrowserShellRequest) =>
  engineStore().dispatch(probeApi.endpoints.shellProbe.initiate(request));

async function failure(status: number, body: Record<string, string>) {
  server.use(
    http.post("http://engine.test/v1/browser/project/probe", () =>
      HttpResponse.json(body, { status }),
    ),
  );
  const result = await probe({ path: "probe", body: {} });
  if (!("error" in result)) throw new Error("expected a failed request");
  return result.error;
}

describe("browserShellApi base query", () => {
  it("posts JSON under /v1/browser/project with the engine base URL and auth", async () => {
    const seen: { body: unknown; auth: string | null }[] = [];
    server.use(
      http.post(
        "http://engine.test/v1/browser/project/dialog/respond",
        async ({ request }) => {
          seen.push({
            body: await request.json(),
            auth: request.headers.get("Authorization"),
          });
          return HttpResponse.json({ ok: true });
        },
      ),
    );
    await expect(
      probe({ path: "/dialog/respond", body: { accept: true } }).unwrap(),
    ).resolves.toEqual({ ok: true });
    await probe({ path: "dialog/respond" }).unwrap();
    expect(seen).toEqual([
      { body: { accept: true }, auth: "Bearer secret" },
      { body: {}, auth: "Bearer secret" },
    ]);
  });

  it("sends GET requests with query parameters and no body", async () => {
    const seen: string[] = [];
    server.use(
      http.get(
        "http://engine.test/v1/browser/project/favicon",
        async ({ request }) => {
          seen.push(`${new URL(request.url).search}|${await request.text()}`);
          return HttpResponse.json({ ok: true });
        },
      ),
    );
    await probe({
      path: "favicon",
      method: "GET",
      params: { runtime_id: "r", tab_id: "t", rev: 3 },
    }).unwrap();
    expect(seen).toEqual(["?runtime_id=r&tab_id=t&rev=3|"]);
  });
});

describe("browser shell errors", () => {
  it("reads the contract error body and the gate holder", async () => {
    const busy = await failure(409, {
      detail: "Tab is busy",
      code: "tab_busy",
      holder: "agent",
    });
    expect(browserShellError(busy)).toEqual({
      status: 409,
      code: "tab_busy",
      holder: "agent",
      detail: "Tab is busy",
    });
    expect(isShellTabBusy(busy)).toBe(true);
    expect(shellTabBusyHolder(busy)).toBe("agent");
    expect(browserShellErrorMessage(busy)).toBe(
      "The agent is using this tab — retry",
    );

    const userBusy = await failure(409, {
      detail: "Tab is busy",
      code: "tab_busy",
      holder: "user",
    });
    expect(shellTabBusyHolder(userBusy)).toBe("user");
    expect(browserShellErrorMessage(userBusy)).toBe("Tab is busy");
  });

  it("recognizes every shared code and keeps other details", async () => {
    const stalePrompt = await failure(409, {
      detail: "gone",
      code: "stale_prompt",
    });
    expect(isShellStalePrompt(stalePrompt)).toBe(true);
    expect(isShellTabBusy(stalePrompt)).toBe(false);
    expect(shellTabBusyHolder(stalePrompt)).toBeNull();
    expect(browserShellErrorMessage(stalePrompt)).toBe(
      "This prompt was already answered or closed",
    );

    const staleRuntime = await failure(409, {
      detail: "old",
      code: "stale_runtime",
    });
    expect(isShellStaleRuntime(staleRuntime)).toBe(true);
    expect(browserShellErrorMessage(staleRuntime)).toBe(
      "The browser restarted; try again",
    );

    expect(
      isShellTabGone(await failure(410, { detail: "x", code: "tab_gone" })),
    ).toBe(true);
    expect(isShellTabGone(await failure(410, { detail: "x" }))).toBe(true);
    expect(
      isShellTabGone(
        await failure(410, { detail: "x", code: "upload_target_gone" }),
      ),
    ).toBe(false);

    const notImplemented = await failure(501, {
      detail: "later",
      code: "not_implemented",
    });
    expect(isShellNotImplemented(notImplemented)).toBe(true);
    expect(browserShellErrorMessage(notImplemented)).toBe(
      "This browser feature is not available yet",
    );

    const untrusted = await failure(403, {
      detail: "no",
      code: "untrusted_caller",
    });
    expect(isShellUntrustedCaller(untrusted)).toBe(true);
    expect(browserShellErrorMessage(untrusted)).toBe("no");

    const invalid = await failure(422, {
      detail: "query is too long",
      code: "invalid_request",
    });
    expect(browserShellErrorMessage(invalid)).toBe("query is too long");
    expect(isShellNotImplemented(invalid)).toBe(false);
  });

  it("treats values that are not request errors as unknown", () => {
    expect(browserShellError(new Error("boom"))).toEqual({
      status: null,
      code: null,
      holder: null,
      detail: "Browser request failed",
    });
    expect(browserShellError("text").code).toBeNull();
  });
});
