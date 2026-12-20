import { afterAll, afterEach, beforeAll } from "vitest";
import { http, HttpResponse } from "msw";
import { setupServer } from "msw/node";
import type { Store } from "../app/store";
import {
  capsApi,
  promptsApi,
  toolsApi,
  commandsApi,
  pingApi,
  taskDocumentsApi,
  daemonApi,
  filesApi,
  performanceApi,
} from "../services/refact";

export * from "../__fixtures__/msw";

export const resetApi = (store: Store) => {
  store.dispatch(capsApi.util.resetApiState());
  store.dispatch(promptsApi.util.resetApiState());
  store.dispatch(toolsApi.util.resetApiState());
  store.dispatch(commandsApi.util.resetApiState());
  store.dispatch(pingApi.util.resetApiState());
  store.dispatch(taskDocumentsApi.util.resetApiState());
  store.dispatch(daemonApi.util.resetApiState());
  store.dispatch(filesApi.util.resetApiState());
  store.dispatch(performanceApi.util.resetApiState());
};
export const server = setupServer(
  http.get("*/v1/automation/status", () =>
    HttpResponse.json({
      desktop: { enabled: false, available: true },
      feeds: [],
    }),
  ),
  http.get("*/v1/chats/:id/automation", () =>
    HttpResponse.json({
      desktop: { enabled: false, available: true },
      feeds: [],
    }),
  ),
  http.get(
    "*/v1/client-state/subscribe",
    () => new HttpResponse(null, { status: 404 }),
  ),
  // Fixtures already list every file; the on-demand full list is absent by default.
  http.get("*/v1/reviews/:id/candidates/:candidateId/files", () =>
    HttpResponse.json({ detail: "candidate not found" }, { status: 404 }),
  ),
  http.post("*/v1/reviews/:id/pr-sync", () =>
    HttpResponse.json({
      available: false,
      reason: "this review is not tied to a pull request",
      imported: 0,
      published: 0,
    }),
  ),
  http.get("*/v1/buddy/operator/legacy-drafts/:id/work", () =>
    HttpResponse.json({ detail: "No mapped proposal" }, { status: 404 }),
  ),
  http.post(
    "*/v1/browser/project/viewer/release",
    () => new HttpResponse(null, { status: 204 }),
  ),
  http.post("*/v1/browser/project/events/subscribe", () =>
    HttpResponse.json({ detail: "Not Found" }, { status: 404 }),
  ),
);

beforeAll(() => {
  // Enable the mocking in tests.
  server.listen({ onUnhandledRequest: "error" });
});

afterEach(() => {
  // Reset any runtime handlers tests may use.
  server.resetHandlers();
});

afterAll(() => {
  // Clean up once the tests are done.
  server.close();
});
