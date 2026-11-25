import type { act as DomAct } from "react-dom/test-utils";
import { act as rtlAct } from "@testing-library/react";
import { http, HttpResponse } from "msw";
import { afterEach, describe, expect, it, vi } from "vitest";
import { fireEvent } from "@testing-library/react";
import { catalogEventBus } from "../../../__fixtures__/catalogEventBus";
import type { AppStore } from "../../../app/store";
import {
  startEventBus,
  stopEventBus,
} from "../../../services/refact/eventBus/store";

import type { ProviderQuotaSnapshot } from "../../../services/refact/providers";
import { server } from "../../../utils/mockServer";
import { render, screen } from "../../../utils/test-utils";
import type { StatsSummary } from "../types";
import { OverviewTab } from "./OverviewTab";

const act = rtlAct as typeof DomAct;

const config = {
  apiKey: "test",
  host: "web" as const,
  lspUrl: "http://127.0.0.1:8001",
  lspPort: 8001,
  themeProps: {},
};

const emptySummary: StatsSummary = {
  date_range: { from: "2026-07-01", to: "2026-07-07" },
  totals: {
    total_calls: 0,
    successful_calls: 0,
    failed_calls: 0,
    total_prompt_tokens: 0,
    total_completion_tokens: 0,
    total_tokens: 0,
    total_cache_read_tokens: 0,
    total_cache_creation_tokens: 0,
    total_cost_usd: null,
    total_duration_ms: 0,
    avg_duration_ms: 0,
    total_conversations: 0,
    total_messages_sent: 0,
  },
  by_model: [],
  by_provider: [],
  by_day: [],
  by_mode: [],
  top_conversations: [],
};

function quota(
  providerName: string,
  overrides: Partial<ProviderQuotaSnapshot> = {},
): ProviderQuotaSnapshot {
  return {
    provider_name: providerName,
    base_provider: providerName,
    source: "account",
    revision: 1,
    available: true,
    fetched_at: "2026-07-07T10:00:00Z",
    stale: false,
    windows: [],
    facts: [],
    ...overrides,
  };
}

const stores: AppStore[] = [];
afterEach(() => {
  for (const store of stores.splice(0)) store.dispatch(stopEventBus());
  vi.useRealTimers();
});

function renderOverview(quotas: ProviderQuotaSnapshot[]) {
  const bus = catalogEventBus({
    "provider.quota": { quotas, truncated: false },
    "provider.catalog": {
      providers: quotas.map(({ provider_name, base_provider, revision }) => ({
        name: provider_name,
        display_name: provider_name,
        base_provider,
        revision,
        enabled: true,
        readonly: false,
        has_credentials: true,
        status: "connected",
        model_count: 1,
      })),
    },
    "metrics.overview": emptySummary,
  });
  const summary = vi.fn(() => new HttpResponse(null, { status: 404 }));
  const legacy = vi.fn(() => HttpResponse.json({ quotas: [] }));
  server.use(
    http.get("*/v1/stats/llm/summary", summary),
    http.get("*/v1/providers/quotas", legacy),
  );
  const rendered = render(<OverviewTab dateRange={{ preset: "7d" }} />, {
    preloadedState: { config },
  });
  stores.push(rendered.store);
  act(() => {
    rendered.store.dispatch(startEventBus());
  });
  return { ...rendered, bus, summary, legacy };
}

describe("OverviewTab provider quotas", () => {
  it("omits unavailable snapshots while preserving available quota details", async () => {
    renderOverview([
      quota("unavailable-provider", {
        available: false,
        error: "Credentials missing",
      }),
      quota("available-provider", {
        base_provider: "available-base-provider",
        error: "Temporary quota warning",
        windows: [
          {
            id: "daily",
            label: "Daily limit",
            used_percent: 25,
            used: 25,
            limit: 100,
          },
        ],
        facts: [{ id: "tier", label: "Tier", value: "Pro" }],
      }),
    ]);

    expect(await screen.findByText("available-provider")).toBeInTheDocument();
    expect(screen.getByText("available-base-provider")).toBeInTheDocument();
    expect(screen.getByText("Temporary quota warning")).toBeInTheDocument();
    expect(screen.getByText("Daily limit")).toBeInTheDocument();
    expect(screen.getByText("Tier")).toBeInTheDocument();
    expect(screen.queryByText("unavailable-provider")).not.toBeInTheDocument();
    expect(screen.queryByText("Credentials missing")).not.toBeInTheDocument();
  });

  it("shows the existing empty state when every snapshot is unavailable", async () => {
    renderOverview([
      quota("unavailable-provider", {
        available: false,
        error: "Credentials missing",
      }),
    ]);

    expect(
      await screen.findByText("No provider quota snapshots reported."),
    ).toBeInTheDocument();
    expect(screen.queryByText("unavailable-provider")).not.toBeInTheDocument();
    expect(screen.queryByText("Unavailable")).not.toBeInTheDocument();
  });

  it("does not refill quota on elapsed time and refreshes only on explicit click", async () => {
    vi.useFakeTimers({
      toFake: [
        "setTimeout",
        "clearTimeout",
        "setInterval",
        "clearInterval",
        "Date",
      ],
    });
    const refresh = vi.fn(async ({ request }: { request: Request }) => {
      expect(await request.json()).toEqual({});
      return HttpResponse.json({ accepted: true }, { status: 202 });
    });
    server.use(http.post("*/v1/providers/quotas/refresh", refresh));
    const { bus, legacy, summary } = renderOverview([
      quota("test-provider", { plan: "Initial plan" }),
    ]);
    await vi.waitFor(() =>
      expect(screen.getAllByText("test-provider")).toHaveLength(2),
    );
    const subscription = bus.controls.at(-1)?.replace;
    const topics = subscription?.map((key) => key.topic);
    expect(topics).toContain("provider.catalog");
    expect(topics).toContain("provider.quota");
    const metrics = subscription?.find(
      (key) => key.topic === "metrics.overview",
    );
    expect(metrics?.scope.kind).toBe("project");
    expect(
      metrics?.scope.kind === "project" ? metrics.scope.variant : undefined,
    ).toMatch(/^usage-summary-/);
    const initialControls = bus.controls.length;
    for (let i = 0; i < 21; i++) {
      await act(async () => {
        await vi.advanceTimersByTimeAsync(15_000);
        bus.heartbeat();
      });
    }
    expect(legacy).not.toHaveBeenCalled();
    expect(summary).not.toHaveBeenCalled();
    expect(refresh).not.toHaveBeenCalled();
    expect(bus.opens).toHaveLength(1);
    fireEvent.click(screen.getByRole("button", { name: "Refresh quotas" }));
    await vi.waitFor(() => expect(refresh).toHaveBeenCalledTimes(1));
    expect(legacy).not.toHaveBeenCalled();
    expect(summary).not.toHaveBeenCalled();
    expect(screen.getByText("Initial plan")).toBeInTheDocument();
    await act(async () => {
      await Promise.resolve();
      bus.update("provider.quota", {
        quotas: [quota("test-provider", { plan: "Updated plan" })],
        truncated: false,
      });
    });
    await vi.waitFor(() =>
      expect(screen.getByText("Updated plan")).toBeInTheDocument(),
    );
    expect(screen.queryByText("Initial plan")).not.toBeInTheDocument();
    expect(bus.opens).toHaveLength(1);
    expect(bus.controls).toHaveLength(initialControls);
  });
});
