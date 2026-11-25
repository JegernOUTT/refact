import type { act as DomAct } from "react-dom/test-utils";
import { afterEach, describe, expect, it, vi } from "vitest";
import { coreBusFixture } from "../../__tests__/coreBusFixture";
import type { AppStore } from "../../app/store";
import {
  useGetCodeIntelCommunitiesQuery,
  useGetCodeIntelDeadCodeQuery,
  useGetCodeIntelDuplicationQuery,
  useGetCodeIntelGitRiskQuery,
  useGetCodeIntelGraphQuery,
  useGetCodeIntelHealthQuery,
  useGetCodeIntelOverviewQuery,
} from "../../services/refact/codeIntel";
import {
  startEventBus,
  stopEventBus,
} from "../../services/refact/eventBus/store";
import { useGetKnowledgeGraphQuery } from "../../services/refact/knowledgeGraphApi";
import {
  useGetStatsEventsQuery,
  useGetStatsSummaryQuery,
} from "../../services/refact/stats";
import { server } from "../../utils/mockServer";
import { act as rtlAct, render, screen, waitFor } from "../../utils/test-utils";

const act = rtlAct as typeof DomAct;

const stores: AppStore[] = [];
afterEach(() => {
  for (const store of stores.splice(0)) store.dispatch(stopEventBus());
  vi.useRealTimers();
});

function Insights({ limit }: { limit: number }) {
  const results = [
    useGetCodeIntelOverviewQuery(),
    useGetCodeIntelGraphQuery({ limit }),
    useGetCodeIntelCommunitiesQuery(),
    useGetCodeIntelDeadCodeQuery({
      min_confidence: 0.5,
      limit: 14,
      path: "src/lib.rs",
    }),
    useGetCodeIntelHealthQuery({ limit: 5, path: "src/lib.rs" }),
    useGetCodeIntelGitRiskQuery({ limit: 7 }),
    useGetCodeIntelDuplicationQuery({ path: "src/lib.rs" }),
    useGetKnowledgeGraphQuery(),
    useGetStatsSummaryQuery({ to: "2026-06-07", from: "2026-06-01" }),
    useGetStatsEventsQuery({
      offset: 0,
      limit: 10,
      success: false,
      chat_id: "chat-1",
      provider: "p",
      model: "m",
      from: "2026-06-01",
    }),
  ];
  return (
    <ul>
      {results.map(({ data }, index) => (
        <li key={index}>{JSON.stringify(data)}</li>
      ))}
    </ul>
  );
}

function variant(kind: string, json: string): string {
  return `${kind}-${btoa(json)
    .replace(/=+$/, "")
    .replace(/\+/g, "-")
    .replace(/\//g, "_")}`;
}

const codeKeys = [
  variant("overview", "{}"),
  variant("graph", '{"limit":42}'),
  variant("communities", "{}"),
  variant("dead-code", '{"path":"src/lib.rs","limit":14,"min_confidence":0.5}'),
  variant("health", '{"path":"src/lib.rs","limit":5}'),
  variant("git-risk", '{"limit":7}'),
  variant("duplication", '{"path":"src/lib.rs"}'),
  variant("knowledge-graph", "{}"),
];
const statsKeys = [
  variant("usage-summary", '{"from":"2026-06-01","to":"2026-06-07"}'),
  variant(
    "usage-events",
    '{"from":"2026-06-01","model":"m","provider":"p","chat_id":"chat-1","success":false,"limit":10,"offset":0}',
  ),
];

describe("Insight projections", () => {
  it("uses canonical scope variants, receives updates, changes keys, and does not poll for five minutes", async () => {
    const initial = [
      ...codeKeys.map((key, index) => ({
        topic: "codeintel.status" as const,
        variant: key,
        payload: { fixture: `code-${index}` },
      })),
      ...statsKeys.map((key, index) => ({
        topic: "metrics.overview" as const,
        variant: key,
        payload: { fixture: `usage-${index}` },
      })),
      {
        topic: "codeintel.status" as const,
        variant: variant("graph", '{"limit":9}'),
        payload: { fixture: "graph-nine" },
      },
    ];
    const bus = coreBusFixture(initial);
    const allRequests: string[] = [];
    const recordRequest = ({ request }: { request: Request }) =>
      allRequests.push(request.url);
    server.events.on("request:start", recordRequest);
    server.use(...bus.handlers);
    try {
      const view = render(<Insights limit={42} />, {
        preloadedState: {
          config: {
            host: "web",
            lspUrl: "http://127.0.0.1:8123",
            lspPort: 8123,
            apiKey: "test",
            themeProps: {},
          },
        },
      });
      stores.push(view.store);
      view.store.dispatch(startEventBus());
      await waitFor(() => {
        expect(
          screen.getAllByRole("listitem").map((item) => item.textContent),
        ).toEqual(
          initial.slice(0, 10).map((frame) => JSON.stringify(frame.payload)),
        );
      });
      expect(bus.requests[0].headers.get("authorization")).toBe("Bearer test");
      act(() =>
        bus.push({
          topic: "codeintel.status",
          variant: codeKeys[7],
          payload: { fixture: "external-memory-edit" },
        }),
      );
      expect(
        await screen.findByText(/external-memory-edit/),
      ).toBeInTheDocument();
      view.rerender(<Insights limit={9} />);
      expect(await screen.findByText(/graph-nine/)).toBeInTheDocument();
      expect(screen.queryByText(/code-1/)).not.toBeInTheDocument();
      const initialRequests = [...allRequests];
      expect(
        initialRequests.every((url) =>
          new URL(url).pathname.startsWith("/v1/event-bus"),
        ),
      ).toBe(true);
      vi.useFakeTimers();
      for (let step = 0; step < 20; step += 1) {
        await act(async () => {
          bus.heartbeat();
          await vi.advanceTimersByTimeAsync(15_000);
        });
      }
      expect(allRequests).toEqual(initialRequests);
    } finally {
      server.events.removeListener("request:start", recordRequest);
    }
  });
});
