import { describe, expect, onTestFinished, test, vi } from "vitest";
import { http, HttpResponse } from "msw";
import { setUpStore } from "../app/store";
import { STUB_CAPS_RESPONSE } from "../__fixtures__/caps";
import { catalogEventBus } from "../__fixtures__/catalogEventBus";
import { setError } from "../features/Errors/errorsSlice";
import { modelsApi, providersApi } from "../services/refact";
import { capsInterest } from "../services/refact/caps";
import {
  startEventBus,
  stopEventBus,
  subscribeToBus,
} from "../services/refact/eventBus/store";
import { server } from "../utils/mockServer";

const capsPayload = {
  schema_version: 1,
  sections: { caps: STUB_CAPS_RESPONSE },
};

async function seededStore() {
  server.use(
    http.post("*/v1/buddy/diagnostics/collect", () =>
      HttpResponse.json({ success: true }),
    ),
  );
  const store = setUpStore({
    config: {
      apiKey: "test",
      lspPort: 8001,
      lspUrl: "http://oauth.test",
      themeProps: {},
      host: "web",
    },
  });
  const bus = catalogEventBus({ "catalog.caps": capsPayload });
  store.dispatch(startEventBus());
  const unsubscribe = store.dispatch(
    subscribeToBus(capsInterest, () => undefined),
  );
  onTestFinished(() => {
    store.dispatch(stopEventBus());
    unsubscribe();
    store.dispatch(modelsApi.util.resetApiState());
  });
  const readCaps = () =>
    Object.values(store.getState().eventBus.byKey).find(
      (entry) => entry?.frame?.topic === "catalog.caps",
    )?.frame?.payload;
  await vi.waitFor(() => expect(readCaps()).toEqual(capsPayload));
  const pushCaps = (capsVersion: number) =>
    bus.update("catalog.caps", {
      schema_version: 1,
      section: "caps",
      value: { ...STUB_CAPS_RESPONSE, caps_version: capsVersion },
    });
  await store.dispatch(
    modelsApi.util.upsertQueryData(
      "getModel",
      { providerName: "claude_code", modelName: "example", modelType: "chat" },
      {
        n_ctx: 8000,
        name: "example",
        tokenizer: "fake",
        id: "claude_code/example",
        supports_tools: true,
        supports_multimodality: false,
        supports_clicks: false,
        supports_agent: true,
        default_temperature: null,
        enabled: true,
        type: "chat",
      },
    ),
  );
  store.dispatch(setError("Keep this diagnostic"));
  return { store, readCaps, pushCaps };
}

const exchangeArgs = {
  providerName: "claude_code",
  session_id: "native-1",
  code: "",
};

describe("provider OAuth middleware", () => {
  test.each(["pending", "failed"])(
    "preserves caches and errors for HTTP 200 %s",
    async (status) => {
      server.use(
        http.post("*/v1/providers/claude_code/oauth/exchange", () =>
          HttpResponse.json({
            success: false,
            status,
            auth_status: "AWS sign-in diagnostic",
          }),
        ),
      );
      const { store, readCaps } = await seededStore();
      const before = store.getState();
      const result = await store.dispatch(
        providersApi.endpoints.oauthExchange.initiate(exchangeArgs),
      );
      expect(result.data?.success).toBe(false);
      expect(store.getState().error).toEqual(before.error);
      expect(readCaps()).toEqual(capsPayload);
      expect(store.getState().models.queries).toEqual(before.models.queries);
    },
  );

  test.each(["exchange", "save"])(
    "clears errors, preserves explicit model detail, and accepts pushed caps after successful %s",
    async (operation) => {
      server.use(
        http.post("*/v1/providers/claude_code/oauth/exchange", () =>
          HttpResponse.json({ success: true, auth_status: "Connected" }),
        ),
        http.post("*/v1/providers/claude_code", () =>
          HttpResponse.json({ success: true }),
        ),
      );
      const { store, readCaps, pushCaps } = await seededStore();
      const openedModelQueries = store.getState().models.queries;
      if (operation === "exchange") {
        const result = await store
          .dispatch(providersApi.endpoints.oauthExchange.initiate(exchangeArgs))
          .unwrap();
        expect(result.success).toBe(true);
      } else {
        await store
          .dispatch(
            providersApi.endpoints.updateProvider.initiate({
              providerName: "claude_code",
              settings: { enabled: true },
            }),
          )
          .unwrap();
      }
      expect(store.getState().error.message).toBeNull();
      expect(readCaps()).toEqual(capsPayload);
      expect(store.getState().models.queries).toEqual(openedModelQueries);

      const capsVersion = STUB_CAPS_RESPONSE.caps_version + 1;
      pushCaps(capsVersion);
      await vi.waitFor(() =>
        expect(readCaps()).toMatchObject({
          value: { caps_version: capsVersion },
        }),
      );
    },
  );
});
