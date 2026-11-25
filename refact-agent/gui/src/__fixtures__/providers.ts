import { http, HttpResponse, delay, type HttpHandler } from "msw";

import { STUB_CAPS_RESPONSE } from "./caps";
import { makeClientStateFixture } from "./msw";
import type { ProviderListItem } from "../services/refact";

export const activeProvider: ProviderListItem = {
  name: "openai",
  base_provider: "openai",
  display_name: "OpenAI",
  enabled: true,
  readonly: false,
  has_credentials: true,
  status: "active",
  model_count: 1,
};

export const inactiveProvider: ProviderListItem = {
  ...activeProvider,
  status: "configured",
};

export function capsFailsOnceThenSucceeds({
  successDelayMs,
}: { successDelayMs?: number } = {}): {
  handlers: HttpHandler[];
  hits: () => number;
} {
  let hits = 0;
  let ready = false;
  const handlers = [
    http.get(
      "*/v1/client-state/subscribe",
      () =>
        makeClientStateFixture(
          ready ? STUB_CAPS_RESPONSE : { status: "unavailable" },
        ).response,
    ),
    http.get("*/v1/caps", async () => {
      hits++;
      if (successDelayMs !== undefined) await delay(successDelayMs);
      ready = true;
      return HttpResponse.json(STUB_CAPS_RESPONSE);
    }),
  ];
  return { handlers, hits: () => hits };
}
