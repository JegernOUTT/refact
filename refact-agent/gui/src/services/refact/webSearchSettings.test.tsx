import { http, HttpResponse } from "msw";
import { catalogEventBus } from "../../__fixtures__/catalogEventBus";
import { server } from "../../utils/mockServer";
import { render as renderWithStore } from "../../utils/test-utils";
import { startEventBus, stopEventBus } from "./eventBus/store";
import { configureStore } from "@reduxjs/toolkit";
import { useState } from "react";
import { Provider } from "react-redux";
import { renderHook, screen, waitFor } from "@testing-library/react";
import { WebSearchSettingsSection } from "../../features/Settings/WebSearchSettingsSection";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  webSearchSettingsApi,
  useUpdateWebSearchSettingsMutation,
  useTestWebSearchProvidersMutation,
} from "./webSearchSettings";

function Wrapper({ children }: { children: React.ReactNode }) {
  const [store] = useState(() =>
    configureStore({
      reducer: {
        config: () => ({ host: "ide", lspPort: 9123, apiKey: "engine-token" }),
        [webSearchSettingsApi.reducerPath]: webSearchSettingsApi.reducer,
      },
      middleware: (defaults) =>
        defaults().concat(webSearchSettingsApi.middleware),
    }),
  );
  return <Provider store={store}>{children}</Provider>;
}
let stopBus: (() => void) | undefined;
afterEach(() => {
  stopBus?.();
  stopBus = undefined;
  vi.unstubAllGlobals();
});
describe("Web Search settings service hooks", () => {
  it("uses the engine endpoint, auth and sparse save wrapper", async () => {
    const fetch = vi.fn((request: Request) =>
      Promise.resolve(
        new Response(
          JSON.stringify(
            request.method === "GET"
              ? { config: {}, providers: [] }
              : { config: { deadline_ms: 9000 }, providers: [] },
          ),
          { headers: { "Content-Type": "application/json" } },
        ),
      ),
    );
    vi.stubGlobal("fetch", fetch);
    const { result } = renderHook(() => useUpdateWebSearchSettingsMutation(), {
      wrapper: Wrapper,
    });
    await result.current[0]({ config: { deadline_ms: 9000 } }).unwrap();
    expect(fetch.mock.calls[0][0].url).toBe(
      "http://127.0.0.1:9123/v1/web-search-settings",
    );
    expect(fetch.mock.calls[0][0].headers.get("Authorization")).toBe(
      "Bearer engine-token",
    );
    const post = fetch.mock.calls
      .map(([request]) => request)
      .find((request) => request.method === "POST");
    expect(await post?.text()).toEqual(
      JSON.stringify({ config: { deadline_ms: 9000 } }),
    );
  });
  it("applies published settings and provider metadata without a follow-up GET", async () => {
    const initial = {
      config: {
        schema_version: 1,
        deadline_ms: 12000,
        provider_timeout_ms: 6000,
        prefer_builtin_over_native: true,
        searxng_url: "",
        providers: { brave: { enabled: true, api_key: "" } },
      },
      providers: [
        {
          id: "brave",
          display_name: "Brave",
          tier: "general",
          category: null,
          key: "required",
          key_env_vars: ["BRAVE_API_KEY"],
          signup_url: null,
          description: "General search",
          default_enabled: true,
          credential_status: "missing",
          active: false,
        },
      ],
    };
    const saved = {
      config: {
        ...initial.config,
        deadline_ms: 9000,
        providers: { brave: { enabled: true, api_key: "***" } },
      },
      providers: initial.providers.map((provider) => ({
        ...provider,
        credential_status: "stored",
        active: true,
      })),
    };
    let gets = 0;
    const bus = catalogEventBus({ "settings.web-search": initial });
    server.use(
      http.get("*/v1/web-search-settings", () => {
        gets += 1;
        return HttpResponse.error();
      }),
      http.post("*/v1/web-search-settings", () => {
        bus.update("settings.web-search", saved);
        return HttpResponse.json(saved);
      }),
    );
    const { store, user } = renderWithStore(<WebSearchSettingsSection />, {
      preloadedState: {
        config: {
          host: "web",
          lspUrl: "http://127.0.0.1:9123",
          lspPort: 9123,
          apiKey: "engine-token",
          themeProps: {},
        },
      },
    });
    store.dispatch(startEventBus());
    stopBus = () => store.dispatch(stopEventBus());
    const deadline = await screen.findByLabelText("Search deadline (ms)");
    await user.clear(deadline);
    await user.type(deadline, "9000");
    await user.type(screen.getByLabelText("Brave API key"), "new-secret");
    await user.click(screen.getByRole("button", { name: "Save" }));
    await waitFor(() => {
      expect(gets).toBe(0);
      expect(screen.getByRole("button", { name: "Save" })).toBeDisabled();
      expect(screen.getByLabelText("Search deadline (ms)")).toHaveValue(9000);
      expect(screen.getByLabelText("Brave API key")).toHaveAttribute(
        "placeholder",
        "•••• stored",
      );
      expect(screen.getByText("active")).toBeInTheDocument();
      expect(
        screen.getByRole("button", { name: "Clear saved value" }),
      ).toBeInTheDocument();
    });
  });
  it("posts test query and selected providers", async () => {
    const fetch = vi.fn((_request: Request) =>
      Promise.resolve(
        new Response(JSON.stringify({ query: "rust", reports: [] }), {
          headers: { "Content-Type": "application/json" },
        }),
      ),
    );
    vi.stubGlobal("fetch", fetch);
    const { result } = renderHook(() => useTestWebSearchProvidersMutation(), {
      wrapper: Wrapper,
    });
    await result.current[0]({ query: "rust", providers: ["exa"] }).unwrap();
    const request = fetch.mock.calls[0][0];
    expect(request.url).toBe(
      "http://127.0.0.1:9123/v1/web-search-settings/test",
    );
    expect(await request.text()).toEqual(
      JSON.stringify({ query: "rust", providers: ["exa"] }),
    );
  });
});
