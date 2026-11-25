import { setupListeners } from "@reduxjs/toolkit/query";
import { act as testingAct } from "@testing-library/react";
import { http, HttpResponse } from "msw";
import type { act as reactAct } from "react-dom/test-utils";
import { afterEach, expect, test, vi } from "vitest";
import { updateConfig } from "../../../features/Config/configSlice";
import { integrationsApi } from "../../../services/refact/integrations";
import { server } from "../../../utils/mockServer";
import { fireEvent, render, screen } from "../../../utils/test-utils";
import { MCPLogs } from "./MCPLogs";

const act = testingAct as typeof reactAct;
const ENGINE = "http://engine-one.test";
const OTHER_ENGINE = "http://engine-two.test";
const PATH = "/home/user/.refact/integrations.d/mcp_example.yaml";
const OTHER_PATH = "/home/user/.refact/integrations.d/mcp_other.yaml";
const preloadedState = {
  config: {
    host: "vscode" as const,
    lspPort: 1,
    lspUrl: ENGINE,
    apiKey: "test-key",
    themeProps: {},
  },
};

function logsView(path = PATH, logsRevision = 1) {
  return (
    <MCPLogs
      integrationPath={path}
      integrationName="Example"
      logsRevision={logsRevision}
    />
  );
}

function deferred() {
  let release: () => void = () => undefined;
  const promise = new Promise<void>((resolve) => (release = resolve));
  return { promise, release };
}

afterEach(() => {
  vi.useRealTimers();
});

test("loads and refreshes only on click, regardless of revision, invalidation, focus or time", async () => {
  vi.useFakeTimers({ shouldAdvanceTime: true });
  const requests: unknown[] = [];
  let next = "initial log line";
  const failedRefresh = deferred();
  server.use(
    http.post(`${ENGINE}/v1/integrations-mcp-logs`, async ({ request }) => {
      requests.push([
        await request.json(),
        request.headers.get("Authorization"),
      ]);
      if (next === "error") {
        await failedRefresh.promise;
        return new HttpResponse(null, { status: 500 });
      }
      return HttpResponse.json({ logs: [next] });
    }),
    http.post(`${ENGINE}/v1/integration-save`, () => HttpResponse.json({})),
  );

  const { store, rerender } = render(logsView(), { preloadedState });
  const removeListeners = setupListeners(store.dispatch);
  try {
    expect(requests).toEqual([]);
    fireEvent.click(screen.getByRole("button", { name: "Load logs" }));
    await screen.findByText("initial log line");
    rerender(logsView(PATH, 2));
    expect(
      screen.getByText(/New log entries may be available/),
    ).toBeInTheDocument();
    await act(async () => {
      window.dispatchEvent(new Event("focus"));
      window.dispatchEvent(new Event("online"));
      document.dispatchEvent(new Event("visibilitychange"));
      store.dispatch(updateConfig({ themeProps: { appearance: "light" } }));
      await vi.advanceTimersByTimeAsync(12_000);
    });
    expect(requests).toEqual([[{ config_path: PATH }, "Bearer test-key"]]);

    next = "error";
    fireEvent.click(screen.getByRole("button", { name: "Refresh logs" }));
    expect(await screen.findByRole("status")).toHaveTextContent(
      "Loading MCP logs",
    );
    expect(screen.getByRole("button", { name: "Load logs" })).toBeDisabled();
    failedRefresh.release();
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Could not load MCP logs",
    );
    expect(screen.queryByText("initial log line")).not.toBeInTheDocument();
    expect(requests).toHaveLength(2);

    next = "refreshed log line";
    fireEvent.click(screen.getByRole("button", { name: "Load logs" }));
    await screen.findByText("refreshed log line");
    expect(requests).toHaveLength(3);

    next = "post-save log line";
    await act(async () => {
      await store.dispatch(
        integrationsApi.endpoints.saveIntegration.initiate({
          filePath: PATH,
          values: {},
        }),
      );
    });
    expect(requests).toHaveLength(3);
    expect(screen.queryByText("post-save log line")).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Refresh logs" }));
    await screen.findByText("post-save log line");
    expect(requests).toEqual(
      Array.from({ length: 4 }, () => [
        { config_path: PATH },
        "Bearer test-key",
      ]),
    );
  } finally {
    removeListeners();
    failedRefresh.release();
  }
});

test("does not display the preceding integration's snapshot while the next loads", async () => {
  const nextSelection = deferred();
  server.use(
    http.post(`${ENGINE}/v1/integrations-mcp-logs`, async ({ request }) => {
      const body = await request.json();
      if (
        JSON.stringify(body) === JSON.stringify({ config_path: OTHER_PATH })
      ) {
        await nextSelection.promise;
        return HttpResponse.json({ logs: ["other integration logs"] });
      }
      return HttpResponse.json({ logs: ["first integration logs"] });
    }),
  );
  const { rerender } = render(logsView(), { preloadedState });
  fireEvent.click(screen.getByRole("button", { name: "Load logs" }));
  await screen.findByText("first integration logs");
  rerender(logsView(OTHER_PATH));
  expect(screen.queryByText("first integration logs")).not.toBeInTheDocument();
  fireEvent.click(screen.getByRole("button", { name: "Load logs" }));
  expect(screen.getByRole("button", { name: "Load logs" })).toBeDisabled();
  nextSelection.release();
  await screen.findByText("other integration logs");
});

test("same-selection remount needs a fresh click and a prior-engine reply cannot replace current logs", async () => {
  const priorEngine = deferred();
  const priorStarted = deferred();
  let oldRequests = 0;
  const newRequests: unknown[] = [];
  server.use(
    http.post(`${ENGINE}/v1/integrations-mcp-logs`, async () => {
      oldRequests++;
      if (oldRequests === 1) {
        return HttpResponse.json({ logs: ["original attachment logs"] });
      }
      priorStarted.release();
      await priorEngine.promise;
      return HttpResponse.json({ logs: ["late old attachment logs"] });
    }),
    http.post(
      `${OTHER_ENGINE}/v1/integrations-mcp-logs`,
      async ({ request }) => {
        newRequests.push([
          await request.json(),
          request.headers.get("Authorization"),
        ]);
        return HttpResponse.json({
          logs: [`new attachment logs ${newRequests.length}`],
        });
      },
    ),
  );
  const first = render(logsView(), { preloadedState });
  fireEvent.click(screen.getByRole("button", { name: "Load logs" }));
  await screen.findByText("original attachment logs");
  first.unmount();
  render(logsView(), { store: first.store });
  expect(oldRequests).toBe(1);
  fireEvent.click(screen.getByRole("button", { name: "Load logs" }));
  await priorStarted.promise;
  expect(oldRequests).toBe(2);

  const pending = first.store.dispatch(
    integrationsApi.util.getRunningMutationsThunk(),
  );
  act(() => {
    first.store.dispatch(
      updateConfig({ backendReady: false, connectionStatus: "starting" }),
    );
  });
  expect(screen.getByRole("button", { name: "Load logs" })).toBeDisabled();
  expect(screen.getByText("MCP logs are unavailable.")).toBeInTheDocument();
  expect(
    screen.queryByText("original attachment logs"),
  ).not.toBeInTheDocument();

  act(() => {
    first.store.dispatch(
      updateConfig({
        lspUrl: OTHER_ENGINE,
        apiKey: "new-key",
        backendReady: true,
        connectionStatus: "ready",
      }),
    );
  });
  expect(newRequests).toEqual([]);
  fireEvent.click(screen.getByRole("button", { name: "Load logs" }));
  await screen.findByText("new attachment logs 1");
  await act(async () => {
    priorEngine.release();
    await Promise.all(pending);
  });
  expect(
    screen.queryByText("late old attachment logs"),
  ).not.toBeInTheDocument();
  expect(screen.getByText("new attachment logs 1")).toBeInTheDocument();

  fireEvent.click(screen.getByRole("button", { name: "Refresh logs" }));
  await screen.findByText("new attachment logs 2");
  expect(newRequests).toEqual([
    [{ config_path: PATH }, "Bearer new-key"],
    [{ config_path: PATH }, "Bearer new-key"],
  ]);
  expect(oldRequests).toBe(2);
});
