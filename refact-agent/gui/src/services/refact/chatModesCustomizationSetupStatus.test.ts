import { configureStore } from "@reduxjs/toolkit";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { EngineApiConfig } from "./apiUrl";
import { customizationApi } from "./customization";

type FetchLike = (
  input: RequestInfo | URL,
  init?: RequestInit,
) => Promise<Response>;

type TestConfigState = EngineApiConfig & {
  apiKey: string | null;
};

function createTestStore(config: TestConfigState) {
  return configureStore({
    reducer: {
      config: (state: TestConfigState = config) => state,
      [customizationApi.reducerPath]: customizationApi.reducer,
    },
    middleware: (getDefaultMiddleware) =>
      getDefaultMiddleware().concat(customizationApi.middleware),
  });
}

function jsonResponse(data: unknown): Response {
  return new Response(JSON.stringify(data), {
    headers: { "Content-Type": "application/json" },
  });
}

function firstRequestUrl(
  fetchMock: ReturnType<typeof vi.fn<FetchLike>>,
): string {
  expect(fetchMock).toHaveBeenCalled();
  const [input] = fetchMock.mock.calls[0];
  return input instanceof Request ? input.url : String(input);
}

afterEach(() => {
  vi.unstubAllGlobals();
});

describe("config RTK service endpoint gates", () => {
  it("explicit customization detail uses remote lspUrl when lspPort is zero", async () => {
    const fetchMock = vi.fn<FetchLike>();
    vi.stubGlobal("fetch", fetchMock);
    fetchMock.mockResolvedValueOnce(
      jsonResponse({
        config: {},
        file_path: "/test/agent.yaml",
        raw_yaml: "{}",
        scope: "global",
        revision: "rev-1",
        version: 1,
      }),
    );
    const store = createTestStore({
      host: "web",
      lspUrl: "https://remote.example.com/proxy/v1/ping?stale=true",
      lspPort: 0,
      apiKey: null,
    });

    const request = store.dispatch(
      customizationApi.endpoints.getConfig.initiate({
        kind: "modes",
        id: "agent",
        editorId: "test-editor",
        scope: "global",
      }),
    );
    await request;
    request.unsubscribe();

    expect(firstRequestUrl(fetchMock)).toBe(
      "https://remote.example.com/proxy/v1/customization/modes/agent?scope=global",
    );
  });

  it("rejects local IDE fallback without valid port or lspUrl", async () => {
    const fetchMock = vi.fn<FetchLike>();
    vi.stubGlobal("fetch", fetchMock);
    const store = createTestStore({
      host: "ide",
      lspPort: 0,
      apiKey: null,
    });

    const result = await store.dispatch(
      customizationApi.endpoints.getConfig.initiate({
        kind: "modes",
        id: "agent",
        editorId: "test-editor",
        scope: "global",
      }),
    );

    expect(fetchMock).not.toHaveBeenCalled();
    expect(result.error).toEqual({
      status: 500,
      data: "Missing engine endpoint in config",
    });
  });
});
