import { describe, expect, it } from "vitest";
import { configureStore } from "@reduxjs/toolkit";
import { http, HttpResponse } from "msw";
import { server } from "../../../utils/mockServer";
import { taskDocumentsApi } from "../../../services/refact/taskDocumentsApi";

describe("task document update payload", () => {
  it("maps the optional expectedVersion without changing legacy requests", async () => {
    const requests: { method: string; path: string; body: unknown }[] = [];
    server.use(
      http.put("*/v1/task/:taskId/documents/:slug", async ({ request }) => {
        requests.push({
          method: request.method,
          path: new URL(request.url).pathname,
          body: await request.json(),
        });
        return HttpResponse.json({ version: 4 });
      }),
    );
    const store = configureStore({
      reducer: {
        config: () => ({
          host: "ide" as const,
          lspPort: 8001,
          apiKey: "test",
        }),
        [taskDocumentsApi.reducerPath]: taskDocumentsApi.reducer,
      },
      middleware: (getDefaultMiddleware) =>
        getDefaultMiddleware().concat(taskDocumentsApi.middleware),
    });
    try {
      await store
        .dispatch(
          taskDocumentsApi.endpoints.updateTaskDocument.initiate({
            taskId: "task/1",
            slug: "main plan",
            content: "Protected draft",
            pinned: false,
            expectedVersion: 3,
          }),
        )
        .unwrap();
      await store
        .dispatch(
          taskDocumentsApi.endpoints.updateTaskDocument.initiate({
            taskId: "task/1",
            slug: "main plan",
            content: "Legacy update",
          }),
        )
        .unwrap();
      expect(requests).toEqual([
        {
          method: "PUT",
          path: "/v1/task/task%2F1/documents/main%20plan",
          body: {
            content: "Protected draft",
            pinned: false,
            expected_version: 3,
          },
        },
        {
          method: "PUT",
          path: "/v1/task/task%2F1/documents/main%20plan",
          body: { content: "Legacy update" },
        },
      ]);
    } finally {
      store.dispatch(taskDocumentsApi.util.resetApiState());
    }
  });
});
