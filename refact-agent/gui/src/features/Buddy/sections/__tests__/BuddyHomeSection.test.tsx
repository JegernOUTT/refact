import {
  attachBuddyTestBus,
  buddyStateFrame,
  withBuddyWebConfig,
} from "../../__tests__/buddyStateBusFixture";
import { useBuddyStateBridge } from "../../bus/useBuddyStateBridge";

import {
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "../../../../utils/test-utils";
import { http, HttpResponse } from "msw";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { server } from "../../../../utils/mockServer";
import { setUpStore } from "../../../../app/store";
import {
  selectHomeSnoozedUntil,
  selectSeenNotificationIds,
} from "../../buddySlice";
import { BuddyHome } from "../../BuddyHome";
import { readBuddyPersistentState, resetBuddyPersistentState } from "../../ui";
import { BUDDY_REPORTS_VIEW_KEY } from "../buddyReportsLink";
import type { BuddyRuntimeEvent } from "../../types";
import {
  installNativeBuddyBus,
  nativeBuddyConfig,
  nativeBuddySnapshot,
} from "../../__tests__/nativeBuddyBusFixture";
import { operatorFrame } from "../../__tests__/buddyBusFixture";
import {
  startEventBus,
  stopEventBus,
} from "../../../../services/refact/eventBus/store";
import {
  CONFIG_STATE,
  operatorStatus,
  makePulse,
  makeSnapshot,
  makeOpportunity,
} from "../../__tests__/buddyHomeFixtures";

function BuddyHomeWithBridge() {
  useBuddyStateBridge(true);
  return <BuddyHome />;
}

// Existing legacy tests explicitly exercise the disabled compatibility contract.
beforeEach(() => {
  server.use(
    http.post("*/v1/buddy/operator/pending-publications", () =>
      HttpResponse.json({
        schema_version: 1,
        project: { project_id: "fixture", canonical_root: "/fixture" },
        data: [],
      }),
    ),
  );
});

vi.mock("../../BuddyCharacter", async () => {
  const { mockBuddyCharacterModule } = await import(
    "../../__tests__/buddyHomeFixtures"
  );
  return mockBuddyCharacterModule();
});

describe("BuddyHome_renders_all_sections", () => {
  it("failed hero runtime dismiss remains local and snoozes notifications", async () => {
    let dismissCalled = false;
    const runtime = {
      id: "home-runtime-dismiss-fails",
      signal_type: "chat_error",
      title: "Runtime dismiss fails",
      source: "test",
      status: "failed",
      priority: "high",
      created_at: new Date().toISOString(),
    } satisfies BuddyRuntimeEvent;
    server.use(
      http.get("*/v1/stats/llm/summary", () =>
        HttpResponse.json({
          totals: { total_calls: 0, successful_calls: 0, total_tokens: 0 },
        }),
      ),
      http.get("*/v1/setup/status", () =>
        HttpResponse.json({ configured: true, reasons: [], detail: {} }),
      ),
      http.post("*/v1/buddy/runtime/:id/dismiss", () => {
        dismissCalled = true;
        return HttpResponse.json({ detail: "offline" }, { status: 503 });
      }),
    );
    const unhandled = vi.fn();
    window.addEventListener("unhandledrejection", unhandled);
    const store = setUpStore({
      config: withBuddyWebConfig(CONFIG_STATE.config),
    });
    attachBuddyTestBus(store, [
      buddyStateFrame(makeSnapshot(makePulse(), { now_playing: runtime })),
    ]);

    try {
      render(<BuddyHomeWithBridge />, { store });
      const world = await screen.findByTestId("buddy-presence");
      const dismissButton = await waitFor(() => {
        const button = within(world)
          .getAllByRole("button", { hidden: true })
          .find((button) => button.textContent === "Shoo");
        expect(button).toBeDefined();
        return button;
      });
      expect(dismissButton).toBeDefined();
      if (!dismissButton) throw new Error("expected dismiss button");
      fireEvent.click(dismissButton);

      await waitFor(() => {
        expect(store.getState().buddy.nowPlaying?.id).toBe(runtime.id);
        expect(store.getState().buddy.nowPlaying?.dismissed).toBe(true);
        expect(dismissCalled).toBe(true);
      });
      expect(selectHomeSnoozedUntil(store.getState())).toBeGreaterThan(
        Date.now(),
      );
      expect(
        `runtime-${runtime.id}` in selectSeenNotificationIds(store.getState()),
      ).toBe(true);
      await new Promise((resolve) => window.setTimeout(resolve, 0));
      expect(unhandled).not.toHaveBeenCalled();
    } finally {
      window.removeEventListener("unhandledrejection", unhandled);
      vi.useRealTimers();
    }
  });

  it("failed hero opportunity action stays unseen and prevents duplicate requests", async () => {
    // Opportunity speech intentionally stays silent in some 30-second buckets.
    // Fix only the wall clock to a speaking bucket; keep request timers real.
    vi.useFakeTimers({ toFake: ["Date"] });
    vi.setSystemTime(new Date("2024-01-01T12:00:00Z"));
    try {
      const opportunity = makeOpportunity({
        id: "hero-failed-action",
        proposed_actions: [{ kind: "open_page", page: { type: "providers" } }],
      });
      let calls = 0;
      let finish: (() => void) | undefined;
      const responseReady = new Promise<void>((resolve) => {
        finish = resolve;
      });
      server.use(
        http.get("*/v1/stats/llm/summary", () =>
          HttpResponse.json({ totals: {} }),
        ),
        http.get("*/v1/setup/status", () =>
          HttpResponse.json({ configured: true }),
        ),
        http.post("*/v1/buddy/opportunities/:id/accept", async () => {
          calls += 1;
          await responseReady;
          return HttpResponse.json(
            { detail: "hero action offline" },
            { status: 503 },
          );
        }),
      );
      const store = setUpStore({
        config: withBuddyWebConfig(CONFIG_STATE.config),
      });
      attachBuddyTestBus(store, [
        buddyStateFrame(
          makeSnapshot(makePulse(), {
            opportunities: [opportunity],
            runtime_queue: [],
          }),
          {
            opportunities: {
              ...{ opportunities: [opportunity] },
              next_after: null,
              authority: "legacy",
            },
          },
        ),
      ]);
      render(<BuddyHomeWithBridge />, { store });
      const world = await screen.findByTestId("buddy-presence");
      const button = within(world)
        .getAllByRole("button", { hidden: true })
        .find((candidate) => candidate.textContent === "Open Providers");
      if (!button) throw new Error("Expected hero opportunity control");
      fireEvent.click(button);
      fireEvent.click(button);
      await waitFor(() => expect(calls).toBe(1));
      finish?.();
      await waitFor(() =>
        expect(store.getState().buddy.activeSpeech?.text).toContain(
          "hero action offline",
        ),
      );
      expect(selectSeenNotificationIds(store.getState())).not.toHaveProperty(
        `opportunity-${opportunity.id}`,
      );
      expect(selectHomeSnoozedUntil(store.getState())).toBeNull();
      expect(calls).toBe(1);
    } finally {
      vi.useRealTimers();
    }
  });
});

describe("BuddyHome_operator_surface", () => {
  const operatorProject = operatorStatus("enabled").project;
  const record = (value: unknown) => ({ value, revision: 1, change_seq: 1 });
  const envelope = (data: unknown) => ({
    schema_version: 1,
    project: operatorProject,
    data,
    next_cursor: null,
  });
  const workItem = (id: string, title: string) => ({
    schema_version: 1,
    id,
    project: operatorProject,
    subject: { resource_kind: "legacy_draft", resource_id: id, version: "1" },
    kind: "proposal",
    title,
    state: "needs_attention",
    native_sources: [],
    current_artifact_id: `${id}-report`,
    current_artifact_revision: 1,
    last_material_change_at: "2026-01-01T00:00:00Z",
  });
  const surfaceHandlers = [
    http.get("*/v1/stats/llm/summary", () =>
      HttpResponse.json({
        totals: { total_calls: 50, successful_calls: 48, total_tokens: 900 },
      }),
    ),
    http.get("*/v1/setup/status", () =>
      HttpResponse.json({ configured: true, reasons: [], detail: {} }),
    ),
  ];
  it("previews at most three saved items on Home without mounting the Desk", async () => {
    const workReads: string[] = [];
    const items = Array.from({ length: 5 }, (_, index) =>
      record({
        ...workItem(`desk-${index}`, `Saved finding ${index}`),
        problem_summary: `Problem summary ${index}`,
        scope: `scope-${index}`,
      }),
    );
    server.use(
      ...surfaceHandlers,
      http.get("*/v1/buddy/work", ({ request }) => {
        workReads.push(request.url);
        return HttpResponse.json(null, { status: 410 });
      }),
    );
    const store = setUpStore({
      config: withBuddyWebConfig(CONFIG_STATE.config),
    });
    attachBuddyTestBus(store, [
      buddyStateFrame(makeSnapshot(makePulse())),
      operatorFrame(operatorStatus("enabled"), {
        home: {
          needs_you: { ...envelope(items), next_cursor: 3 },
          delivered: envelope([]),
        },
      }),
    ]);

    render(<BuddyHomeWithBridge />, { store });

    const preview = await screen.findByRole("list", {
      name: "Reports that need you",
    });
    expect(within(preview).getAllByRole("listitem")).toHaveLength(3);
    expect(within(preview).getByText("Problem summary 0")).toBeInTheDocument();
    expect(within(preview).getByText(/scope-0/)).toBeInTheDocument();
    expect(within(preview).queryByText("Saved finding 3")).toBeNull();
    expect(
      within(screen.getByTestId("buddy-home-saved-work")).getByRole("button", {
        name: "View all reports",
      }),
    ).toBeInTheDocument();
    expect(screen.queryByTestId("buddy-desk")).toBeNull();
    expect(workReads).toEqual([]);
    expect(
      await screen.findByText("No delivered reports yet."),
    ).toBeInTheDocument();
  });

  it("features a delivered report instead of cancelled runs or housekeeping", async () => {
    server.use(...surfaceHandlers);
    const delivered = [
      record({
        ...workItem("cancelled-run", "Cancelled run"),
        state: "cancelled",
      }),
      record({
        ...workItem("commit-run", "Generated commit message"),
        subject: {
          resource_kind: "workflow",
          resource_id: "commit_message",
          version: "1",
        },
        state: "delivered",
      }),
      record({
        ...workItem("real-report", "Real delivered report"),
        state: "delivered",
      }),
    ];
    const store = setUpStore({
      config: withBuddyWebConfig(CONFIG_STATE.config),
    });
    attachBuddyTestBus(store, [
      buddyStateFrame(makeSnapshot(makePulse())),
      operatorFrame(operatorStatus("enabled"), {
        home: { needs_you: envelope([]), delivered: envelope(delivered) },
      }),
    ]);

    render(<BuddyHomeWithBridge />, { store });

    const latest = await screen.findByTestId("buddy-home-latest-report");
    expect(
      await within(latest).findByText("Real delivered report"),
    ).toBeInTheDocument();
    expect(within(latest).queryByText("Cancelled run")).toBeNull();
    expect(within(latest).queryByText("Generated commit message")).toBeNull();
    expect(
      await screen.findByText("Nothing needs you right now."),
    ).toBeInTheDocument();
  });

  it("reports a project mismatch rather than presenting foreign previews as empty", async () => {
    const foreignProject = {
      project_id: "foreign-project",
      canonical_root: "/scratch/foreign-project",
    };
    server.use(...surfaceHandlers);
    const foreignPage = (state: string) => ({
      ...envelope([
        record({
          ...workItem("foreign-work", "Private foreign report"),
          project: foreignProject,
          state,
        }),
      ]),
      project: foreignProject,
    });
    const store = setUpStore({
      config: withBuddyWebConfig(CONFIG_STATE.config),
    });
    attachBuddyTestBus(store, [
      buddyStateFrame(makeSnapshot(makePulse())),
      operatorFrame(operatorStatus("enabled"), {
        home: {
          needs_you: foreignPage("needs_attention"),
          delivered: foreignPage("delivered"),
        },
      }),
    ]);
    render(<BuddyHomeWithBridge />, { store });
    expect(
      await screen.findByText("Couldn't load reports."),
    ).toBeInTheDocument();
    expect(
      await screen.findByText("Couldn't load delivered reports."),
    ).toBeInTheDocument();
    expect(screen.queryByText("Private foreign report")).toBeNull();
    expect(screen.queryByText("Nothing needs you right now.")).toBeNull();
  });

  it("keeps native questions on Home when saved work fails to load", async () => {
    installNativeBuddyBus([
      buddyStateFrame(makeSnapshot(makePulse())),
      nativeBuddySnapshot("buddy.decisions", { status: "unavailable" }),
      operatorFrame(operatorStatus("enabled"), { home_failed: true }),
    ]);
    server.use(...surfaceHandlers);
    const store = setUpStore({ config: nativeBuddyConfig });

    render(<BuddyHomeWithBridge />, { store });
    store.dispatch(startEventBus());

    const saved = await screen.findByTestId("buddy-home-saved-work");
    expect(
      await within(saved).findByText("Couldn't load reports."),
    ).toBeInTheDocument();
    expect(within(saved).queryByText(/Nothing needs you/)).toBeNull();
    const native = screen.getByTestId("buddy-home-native");
    expect(
      await within(native).findByText("Couldn't load questions."),
    ).toBeInTheDocument();
    expect(screen.getByTestId("buddy-operator-status")).toHaveTextContent(
      "Enabled",
    );
    expect(screen.queryByTestId("buddy-presence-mood")).toBeNull();
    store.dispatch(stopEventBus());
  });

  it("merges simultaneous question and approval failures into one callout with one retry", async () => {
    const bus = installNativeBuddyBus([
      buddyStateFrame(makeSnapshot(makePulse())),
      nativeBuddySnapshot("buddy.decisions", { status: "unavailable" }),
      nativeBuddySnapshot("buddy.approvals", { status: "unavailable" }),
      operatorFrame(operatorStatus("enabled"), {
        home: { needs_you: envelope([]), delivered: envelope([]) },
      }),
    ]);
    server.use(...surfaceHandlers);
    const store = setUpStore({ config: nativeBuddyConfig });
    render(<BuddyHomeWithBridge />, { store });
    store.dispatch(startEventBus());

    const merged = await screen.findByTestId("buddy-home-requests-error");
    expect(merged).toHaveTextContent("Couldn't load questions and approvals.");
    expect(screen.queryByTestId("buddy-presence-mood")).toBeNull();
    const native = screen.getByTestId("buddy-home-native");
    expect(within(native).getAllByRole("alert")).toHaveLength(1);
    const seen = bus.controls.length;
    fireEvent.click(within(merged).getByRole("button", { name: "Retry" }));
    await waitFor(() => {
      expect(
        bus.controls
          .slice(seen)
          .flatMap(({ reset }) => reset?.map(({ topic }) => topic) ?? []),
      ).toEqual(expect.arrayContaining(["buddy.decisions", "buddy.approvals"]));
    });
    store.dispatch(stopEventBus());
  });

  it("headlines waiting questions and approvals instead of the pet's needs", async () => {
    const snapshot = makeSnapshot(makePulse());
    snapshot.state.semantic.headline =
      "Snack reserves are running low — I could use a nibble";
    const common = {
      project_root: "/scratch",
      coverage: "loaded_native_sessions",
    };
    const tool = {
      type: "confirmation",
      tool_call_id: "tool-1",
      tool_name: "shell",
      command: "ls",
      rule: "ask",
    };
    const session = (
      chatId: string,
      version: string,
      tools: (typeof tool)[],
    ) => ({
      chat_id: chatId,
      source_version: version.repeat(64),
      browser_request_id: null,
      warnings: [],
      tools,
    });
    installNativeBuddyBus([
      buddyStateFrame(snapshot),
      nativeBuddySnapshot("buddy.decisions", {
        ...common,
        questions: [
          {
            project_root: "/scratch",
            chat_id: "chat-a",
            question: {
              tool_call_id: "ask-1",
              asked_at_ms: 1,
              status: "pending",
              questions: [{ id: "go", type: "yes_no", text: "Continue?" }],
            },
          },
        ],
      }),
      nativeBuddySnapshot("buddy.approvals", {
        ...common,
        engine_identity: "engine-a",
        warnings: [],
        sessions: [session("chat-b", "b", []), session("chat-c", "c", [tool])],
      }),
      operatorFrame(operatorStatus("enabled"), {
        home: { needs_you: envelope([]), delivered: envelope([]) },
      }),
    ]);
    server.use(...surfaceHandlers);
    const store = setUpStore({ config: nativeBuddyConfig });
    render(<BuddyHomeWithBridge />, { store });
    store.dispatch(startEventBus());

    await waitFor(() =>
      expect(screen.getByTestId("buddy-presence-mood")).toHaveTextContent(
        "1 question and 1 approval are waiting for you.",
      ),
    );
    expect(screen.queryByText(/Snack reserves/)).toBeNull();
    const questions = screen.getByTestId("buddy-home-questions");
    expect(
      within(questions).getByRole("button", { name: "Answer" }),
    ).toHaveAttribute("aria-expanded", "false");
    store.dispatch(stopEventBus());
  });

  it("calls waiting counts a floor when a snapshot is truncated", async () => {
    const common = {
      project_root: "/scratch",
      coverage: "loaded_native_sessions",
    };
    installNativeBuddyBus([
      buddyStateFrame(makeSnapshot(makePulse())),
      nativeBuddySnapshot("buddy.decisions", {
        ...common,
        truncated: true,
        questions: [],
      }),
      nativeBuddySnapshot("buddy.approvals", {
        ...common,
        engine_identity: "engine-a",
        warnings: [],
        sessions: [
          {
            chat_id: "chat-c",
            source_version: "c".repeat(64),
            browser_request_id: "browser-1",
            warnings: [],
            tools: [],
          },
        ],
      }),
      operatorFrame(operatorStatus("enabled"), {
        home: { needs_you: envelope([]), delivered: envelope([]) },
      }),
    ]);
    server.use(...surfaceHandlers);
    const store = setUpStore({ config: nativeBuddyConfig });
    render(<BuddyHomeWithBridge />, { store });
    store.dispatch(startEventBus());

    await waitFor(() =>
      expect(screen.getByTestId("buddy-presence-mood")).toHaveTextContent(
        "At least 1 approval is waiting for you.",
      ),
    );
    store.dispatch(stopEventBus());
  });

  it("opens Reports on the matching view from the Home cards", async () => {
    resetBuddyPersistentState();
    server.use(
      ...surfaceHandlers,
      http.get("*/v1/buddy/work", () => HttpResponse.json(envelope([]))),
    );
    const store = setUpStore({
      config: withBuddyWebConfig(CONFIG_STATE.config),
    });
    attachBuddyTestBus(
      store,
      [buddyStateFrame(makeSnapshot(makePulse()))],
      operatorStatus("enabled"),
    );
    render(<BuddyHomeWithBridge />, { store });

    const latest = await screen.findByTestId("buddy-home-latest-report");
    fireEvent.click(
      within(latest).getByRole("button", { name: "View delivered" }),
    );
    expect(readBuddyPersistentState(BUDDY_REPORTS_VIEW_KEY)).toBe("delivered");
    expect(screen.getByRole("tab", { name: "Reports" })).toHaveAttribute(
      "aria-selected",
      "true",
    );
  });
});
