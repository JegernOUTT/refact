import { StrictMode, type ReactElement } from "react";
import { act } from "react-dom/test-utils";
import { useBuddyEditorialDelivery } from "./useBuddyEditorialDelivery";
import { buddyEditorialApi } from "../../services/refact/buddyEditorial";
import { updateConfig } from "../Config/configSlice";
import { http, HttpResponse } from "msw";
import { afterEach, describe, expect, it, vi } from "vitest";
import userEvent from "@testing-library/user-event";
import { resetBuddyPersistentState } from "./ui";
import { setUpStore } from "../../app/store";
import { fireEvent, render, screen, waitFor } from "../../utils/test-utils";
import { server } from "../../utils/mockServer";
import { BuddySupervision } from "./BuddySupervision";
import { BuddyHome } from "./BuddyHome";
import { selectActiveSpeech } from "./buddySlice";
import { useBuddyStateBridge } from "./bus/useBuddyStateBridge";
import {
  installBuddyHomeHandlers,
  makeSnapshot,
  operatorStatus,
} from "./__tests__/buddyHomeFixtures";
import { buddyStateFrame } from "./__tests__/buddyStateBusFixture";
import {
  buddyBusConfig,
  installBuddyBus,
  operatorFrame,
  startBuddyBus,
  stopBuddyBuses,
  supervisionFrame,
} from "./__tests__/buddyBusFixture";
import type {
  MandateRequest,
  SupervisionContext,
} from "../../services/refact/buddySupervision";

vi.mock("./BuddyCharacter", async () => {
  const { mockBuddyCharacterModule } = await import(
    "./__tests__/buddyHomeFixtures"
  );
  return mockBuddyCharacterModule();
});

const config = {
  config: buddyBusConfig,
};
const context: SupervisionContext = {
  schema_version: 1,
  project: { project_id: "p", canonical_root: "/fixture" },
  worker: { worker_id: "w", engine_instance_id: "e", epoch: 1 },
  authenticated_owner: {
    source_kind: "external",
    source_id: "user",
    source_version: "http-v1",
  },
  features: {
    storage: true,
    supervision: true,
    editorial: false,
    actions: false,
    improvement: false,
  },
};
HTMLElement.prototype.hasPointerCapture = () => false;
HTMLElement.prototype.releasePointerCapture = () => undefined;
afterEach(() => {
  stopBuddyBuses();
  resetBuddyPersistentState();
});
function mount(ui: ReactElement, frames = [supervisionFrame(context)]) {
  const bus = installBuddyBus(frames);
  const store = setUpStore(config);
  const view = render(ui, { store });
  act(() => startBuddyBus(store));
  return { ...view, bus };
}
function nativeStatus(link: { mandate_id: string }) {
  return {
    project: context.project,
    worker: context.worker,
    link,
    native_goal: { status: "paused" },
    native_worker: null,
    native_worker_goal: null,
    coverage: "Native observations only",
    host_wake_supported: false,
    daemon_wake_supported: false,
  };
}
const editorialContext = {
  ...context,
  features: { ...context.features, editorial: true },
};
const changeVisibility = () => {
  document.dispatchEvent(new Event(["visibility", "change"].join("")));
};
async function openGrantForm() {
  fireEvent.click(
    await screen.findByRole("button", { name: /work on its own/ }),
  );
  await waitFor(() => expect(screen.getByLabelText("Model ID")).toBeEnabled());
}
function fillGrant() {
  fireEvent.change(screen.getByLabelText("Model ID"), {
    target: { value: "provider/model" },
  });
  const expires = new Date(Date.now() + 3600000);
  const local = new Date(
    expires.getTime() - expires.getTimezoneOffset() * 60000,
  )
    .toISOString()
    .slice(0, 16);
  fireEvent.change(
    screen.getByLabelText("Expires (local time, within 24 hours)"),
    { target: { value: local } },
  );
  fireEvent.click(
    screen.getByRole("checkbox", { name: /I grant only this project/ }),
  );
}
describe("Buddy supervision controls", () => {
  it("shows disabled rollout without mutating settings or granting authority", async () => {
    let writes = 0;
    server.use(
      http.post("*/v1/buddy/*", () => {
        writes++;
        return HttpResponse.json({});
      }),
    );
    const { bus } = mount(<BuddySupervision />, [
      supervisionFrame({
        schema_version: 1,
        project: null,
        worker: null,
        authenticated_owner: null,
        features: {
          storage: false,
          supervision: false,
          editorial: false,
          actions: false,
          improvement: false,
        },
      }),
    ]);
    await waitFor(() =>
      expect(
        bus.controls
          .flatMap((control) => control.replace ?? [])
          .map((entry) => entry.topic),
      ).toContain("buddy.supervision"),
    );
    expect(screen.queryByLabelText("Buddy supervision")).toBeNull();
    expect(
      screen.queryByRole("button", { name: /work on its own/ }),
    ).toBeNull();
    expect(
      screen.queryByRole("button", { name: "Grant permission" }),
    ).toBeNull();
    expect(writes).toBe(0);
  });

  it("does not fetch context on visibility changes and replaces it from the bus", async () => {
    let reads = 0;
    server.use(
      http.get("*/v1/buddy/*", () => {
        reads++;
        return HttpResponse.json({}, { status: 404 });
      }),
    );
    const { bus } = mount(<BuddySupervision />);
    await screen.findByRole("button", { name: /work on its own/ });
    act(changeVisibility);
    expect(reads).toBe(0);
    act(() =>
      bus.push(
        supervisionFrame({ ...context, authenticated_owner: null }, [], 2),
      ),
    );
    expect(
      await screen.findByText(/Only this project's signed-in owner/),
    ).toBeVisible();
    act(changeVisibility);
    act(() => bus.push(supervisionFrame(context, [], 3)));
    expect(
      await screen.findByRole("button", { name: /work on its own/ }),
    ).toBeVisible();
    expect(reads).toBe(0);
    expect(bus.requests).toHaveLength(1);
  });

  it("observes a mandate without per-id reads and never infers completion from missing status", async () => {
    let reads = 0;
    const link = {
      schema_version: 1,
      project: context.project,
      worker: context.worker,
      mandate_id: "mandate-1",
      chat_id: "native-chat",
      command_acknowledged: true,
      dispatch_attempted: false,
      revoked: false,
      escalation: null,
      delivery_run_id: null,
      pause_requested: false,
    };
    server.use(
      http.get("*/v1/buddy/*", () => {
        reads++;
        return HttpResponse.json({}, { status: 404 });
      }),
    );
    const { bus } = mount(<BuddySupervision />);
    await openGrantForm();
    fireEvent.change(screen.getByLabelText("Existing permission ID"), {
      target: { value: link.mandate_id },
    });
    fireEvent.click(
      screen.getByRole("button", { name: "Check existing permission" }),
    );
    expect(screen.getByText(/Status not reported/)).toBeVisible();
    act(changeVisibility);
    act(() =>
      bus.push(
        supervisionFrame(
          context,
          [{ mandate_id: link.mandate_id, status: nativeStatus(link) }],
          2,
        ),
      ),
    );
    expect(await screen.findByText("Native observations only")).toBeVisible();
    expect(screen.getByText(/No verified delivery yet/)).toBeVisible();
    act(changeVisibility);
    act(() =>
      bus.push(
        supervisionFrame(
          context,
          [{ mandate_id: link.mandate_id, status: null }],
          3,
        ),
      ),
    );
    expect(await screen.findByText(/Status not reported/)).toBeVisible();
    expect(screen.queryByText(/Verified delivery:/)).toBeNull();
    expect(reads).toBe(0);
    expect(bus.requests).toHaveLength(1);
  });

  it("surfaces a failed context load as an error with a retry, never as a silent panel", async () => {
    const { bus } = mount(<BuddySupervision />, [supervisionFrame(null)]);
    expect(
      await screen.findByText("Couldn't load supervision."),
    ).toBeInTheDocument();
    const seen = bus.controls.length;
    fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    await waitFor(() => expect(bus.controls.length).toBeGreaterThan(seen));
    act(() => bus.push(supervisionFrame(context, [], 2)));
    expect(
      await screen.findByRole("button", { name: /work on its own/ }),
    ).toBeInTheDocument();
    expect(bus.requests).toHaveLength(1);
  });

  it("fails closed when supervision is not available on the connection", async () => {
    const denied = {
      ...supervisionFrame(null),
      type: "unavailable" as const,
      payload: { code: "unsupported_topic" },
    };
    const { bus } = mount(<BuddySupervision />, [denied]);
    expect(await screen.findByText("Couldn't load supervision.")).toBeVisible();
    expect(
      screen.queryByRole("button", { name: /work on its own/ }),
    ).toBeNull();
    expect(bus.controls.flatMap((control) => control.reset ?? [])).toEqual([]);
  });

  it("keeps the grant form collapsed until it is explicitly opened", async () => {
    mount(<BuddySupervision />);
    await screen.findByRole("button", { name: /work on its own/ });
    expect(screen.queryByLabelText("Model ID")).toBeNull();
    expect(
      screen.queryByRole("button", { name: "Grant permission" }),
    ).toBeNull();
    await openGrantForm();
    expect(screen.getByLabelText("Model ID")).toBeInTheDocument();
  });

  it("shows only the missing-owner reason instead of a dead form", async () => {
    mount(<BuddySupervision />, [
      supervisionFrame({ ...context, authenticated_owner: null }),
    ]);

    const reason = await screen.findByText(
      "Only this project's signed-in owner can grant a permission.",
    );

    expect(reason).toBeVisible();
    expect(
      screen.queryByRole("button", { name: /work on its own/ }),
    ).toBeNull();
    expect(screen.queryByLabelText("Model ID")).toBeNull();
  });

  it("keeps the whole read-tool list out of the worker scope options", async () => {
    mount(<BuddySupervision />);
    await openGrantForm();
    const user = userEvent.setup();
    await user.click(screen.getByRole("combobox", { name: "What it may do" }));
    const options = await screen.findAllByRole("option");
    expect(options.map((option) => option.textContent)).toEqual([
      "Think only (no tools)",
      "Read files",
      "Edit listed files",
    ]);
    for (const option of options)
      expect(option.textContent ?? "").not.toMatch(/,/);
    await user.click(screen.getByRole("option", { name: "Read files" }));
    expect(screen.getByText(/^Read tools:/)).toBeInTheDocument();
  });

  it("explains unavailable storage without offering the permission form", async () => {
    mount(<BuddySupervision />, [
      supervisionFrame({
        ...context,
        features: { ...context.features, storage: false },
      }),
    ]);
    expect(
      await screen.findByText(/Buddy storage is unavailable/),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: /work on its own/ }),
    ).toBeNull();
    expect(screen.queryByLabelText("Model ID")).toBeNull();
  });
  it("requires renewed confirmation after editing and never repeats uncertain grant", async () => {
    let writes = 0;
    server.use(
      http.post("*/v1/buddy/supervision/mandates", () => {
        writes++;
        return HttpResponse.json({}, { status: 503 });
      }),
      http.post("*/v1/buddy/supervision/mandates/:id/revoke", () =>
        HttpResponse.json({}, { status: 409 }),
      ),
    );
    mount(<BuddySupervision />);
    await openGrantForm();
    fillGrant();
    fireEvent.change(screen.getByLabelText("Maximum turns (1–100)"), {
      target: { value: "5" },
    });
    expect(
      screen.getByRole("checkbox", { name: /I grant only this project/ }),
    ).not.toBeChecked();
    expect(
      screen.getByRole("button", { name: "Grant permission" }),
    ).toBeDisabled();
    fireEvent.click(
      screen.getByRole("checkbox", { name: /I grant only this project/ }),
    );
    fireEvent.click(screen.getByRole("button", { name: "Grant permission" }));
    expect(
      await screen.findByText(/Request unconfirmed. Don't set the goal/),
    ).toBeInTheDocument();
    expect(writes).toBe(1);
    expect(
      screen.queryByRole("button", { name: "Grant permission" }),
    ).not.toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Stop and revoke permission" }),
    ).toBeEnabled();
  });
  it("creates exact bounded grant then paused intake, never automatically spawns", async () => {
    let grant: MandateRequest | undefined;
    let intake: unknown;
    let spawns = 0;
    const link = {
      schema_version: 1,
      project: context.project,
      worker: context.worker,
      mandate_id: "",
      chat_id: "native-chat",
      command_acknowledged: true,
      dispatch_attempted: false,
      revoked: false,
      escalation: null,
      delivery_run_id: null,
    };
    server.use(
      http.post("*/v1/buddy/supervision/mandates", async ({ request }) => {
        grant = (await request.json()) as MandateRequest;
        link.mandate_id = grant.mandate.mandate_id;
        return HttpResponse.json({
          revision: 1,
          change_seq: 1,
          value: {
            schema_version: 1,
            project: context.project,
            worker: context.worker,
            mandate: grant.mandate,
          },
        });
      }),
      http.post(
        "*/v1/buddy/supervision/mandates/:id/intake",
        async ({ request }) => {
          intake = await request.json();
          return HttpResponse.json(link);
        },
      ),
      http.post("*/v1/buddy/supervision/mandates/:id/spawn", () => {
        spawns++;
        return HttpResponse.json(link);
      }),
    );
    const { bus } = mount(<BuddySupervision />);
    await openGrantForm();
    fillGrant();
    fireEvent.click(screen.getByRole("button", { name: "Grant permission" }));
    await screen.findByRole("button", { name: "Set goal (paused)" });
    expect(grant?.mandate.model_constraints).toEqual(["provider/model"]);
    expect(grant?.max_workers).toBe(1);
    fireEvent.change(screen.getByLabelText("Goal"), {
      target: { value: "Explain the design" },
    });
    fireEvent.change(
      screen.getByLabelText("How you'll know it's done, one per line"),
      { target: { value: "Explain limitations" } },
    );
    fireEvent.click(screen.getByRole("button", { name: "Set goal (paused)" }));
    await waitFor(() => expect(intake).toBeDefined());
    act(() =>
      bus.push(
        supervisionFrame(
          context,
          [{ mandate_id: link.mandate_id, status: nativeStatus(link) }],
          2,
        ),
      ),
    );
    await screen.findByText("Native observations only");
    expect(intake).toEqual({
      content: "Explain the design",
      criteria: [{ id: "C1", text: "Explain limitations", verify_hint: null }],
    });
    expect(spawns).toBe(0);
    expect(screen.getByText(/No verified delivery yet/)).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Start the worker" }),
    ).toBeEnabled();
  });
});

const speech = {
  id: "speech-1",
  text: "Synthetic passive editorial fixture",
  editorial_delivery_required: true,
};
const winningClaim = {
  claimed: true,
  permission_granted: false,
  text: "Synthetic authorized editorial fixture",
};
function Delivery({
  surface = "panel",
  marked = true,
}: {
  surface?: "panel" | "avatar";
  marked?: boolean;
}) {
  const delivery = useBuddyEditorialDelivery(
    { ...speech, editorial_delivery_required: marked },
    surface,
  );
  return (
    <div>
      {delivery.speech?.text}
      {delivery.canFeedback && (
        <button onClick={() => void delivery.sendFeedback("useful")}>
          Helpful
        </button>
      )}
      {delivery.feedbackStatus}
    </div>
  );
}
describe("editorial HTTP integration", () => {
  it("renders only the winning text in the visible Buddy Home note and withholds expired offers", async () => {
    installBuddyHomeHandlers();
    const claims: unknown[] = [];
    server.use(
      http.post("*/v1/buddy/editorial/claim", async ({ request }) => {
        claims.push(await request.json());
        return HttpResponse.json(winningClaim);
      }),
    );
    const passive = {
      ...speech,
      id: "expired-speech",
      created_at: "2024-01-01T00:00:00Z",
      mood: "neutral",
      persistent: false,
      ttl_seconds: 1,
      scope: "global",
      controls: [],
    };
    function HomeWithBridge() {
      useBuddyStateBridge(true);
      return <BuddyHome />;
    }
    const { bus, store, user } = mount(<HomeWithBridge />, [
      buddyStateFrame(makeSnapshot(undefined, { active_speech: passive })),
      supervisionFrame(editorialContext),
      operatorFrame(operatorStatus("disabled")),
    ]);
    await screen.findByTestId("buddy-home-overview");
    expect(claims).toHaveLength(0);
    expect(screen.queryByText(speech.text)).toBeNull();
    expect(screen.queryByText(winningClaim.text)).toBeNull();
    await user.click(screen.getByRole("tab", { name: "Activity" }));
    await screen.findByRole("tab", { name: "Activity", selected: true });
    const live = {
      ...passive,
      id: speech.id,
      created_at: new Date().toISOString(),
      ttl_seconds: 60,
    };
    act(() => {
      bus.push(
        buddyStateFrame(
          makeSnapshot(undefined, { active_speech: live }),
          {},
          2,
        ),
      );
    });
    await waitFor(() =>
      expect(selectActiveSpeech(store.getState())?.id).toBe(live.id),
    );
    expect(claims).toHaveLength(0);
    await user.click(screen.getByRole("tab", { name: "Home" }));
    expect(await screen.findAllByText(winningClaim.text)).toHaveLength(1);
    expect(screen.getByLabelText("Buddy editorial message")).toHaveTextContent(
      winningClaim.text,
    );
    expect(screen.queryByText(speech.text)).toBeNull();
    expect(claims).toEqual([
      {
        project: context.project,
        worker: context.worker,
        speech_id: speech.id,
        surface: "panel",
      },
    ]);
  });

  it("never claims or displays editorial speech when the supervision topic is denied", async () => {
    let claims = 0;
    server.use(
      http.post("*/v1/buddy/editorial/claim", () => {
        claims++;
        return HttpResponse.json(winningClaim);
      }),
    );
    const denied = {
      ...supervisionFrame(null),
      type: "unavailable" as const,
      payload: { code: "unauthorized" },
    };
    const { bus, store } = mount(<Delivery />, [denied]);
    await waitFor(() =>
      expect(
        Object.values(store.getState().eventBus.byKey).some(
          (entry) => entry?.frame?.type === "unavailable",
        ),
      ).toBe(true),
    );
    expect(screen.queryByText(speech.text)).toBeNull();
    expect(screen.queryByText(winningClaim.text)).toBeNull();
    expect(claims).toBe(0);
    expect(bus.controls.flatMap((control) => control.reset ?? [])).toEqual([]);
  });
  it("claims once before text delivery and records explicit feedback with project and worker", async () => {
    const claims: unknown[] = [],
      feedback: unknown[] = [];
    let finish: () => void = () => {
      throw new Error("not started");
    };
    const gate = new Promise<void>((resolve) => {
      finish = resolve;
    });
    server.use(
      http.post("*/v1/buddy/editorial/claim", async ({ request }) => {
        claims.push(await request.json());
        await gate;
        return HttpResponse.json(winningClaim);
      }),
      http.post("*/v1/buddy/editorial/feedback", async ({ request }) => {
        feedback.push(await request.json());
        return HttpResponse.json({ recorded: true, permission_granted: false });
      }),
    );
    const { store } = mount(
      <StrictMode>
        <Delivery />
      </StrictMode>,
      [supervisionFrame(editorialContext)],
    );
    await waitFor(() => expect(claims).toHaveLength(1));
    expect(screen.queryByText(speech.text)).toBeNull();
    expect(screen.queryByText(winningClaim.text)).toBeNull();
    finish();
    expect(await screen.findAllByText(winningClaim.text)).toHaveLength(1);
    expect(screen.queryByText(speech.text)).toBeNull();
    expect(store.getState()[buddyEditorialApi.reducerPath].mutations).toEqual(
      {},
    );
    expect(claims[0]).toEqual({
      project: context.project,
      worker: context.worker,
      speech_id: speech.id,
      surface: "panel",
    });
    expect(feedback).toHaveLength(0);
    fireEvent.click(screen.getByRole("button", { name: "Helpful" }));
    await screen.findByText(/Feedback recorded. Permissions unchanged./);
    expect(feedback[0]).toEqual({
      project: context.project,
      worker: context.worker,
      speech_id: speech.id,
      feedback: "useful",
    });
  });
  it.each([
    ["denied", { claimed: false, permission_granted: false }, 200],
    ["offline", {}, 503],
    ["foreign scope", winningClaim, 409],
    ["permission", { ...winningClaim, permission_granted: true }, 200],
    ["missing text", { claimed: true, permission_granted: false }, 200],
    ["invalid text", { ...winningClaim, text: 1 }, 200],
    ["text on a losing claim", { ...winningClaim, claimed: false }, 200],
  ])(
    "withholds denied or invalid acknowledgement (%s) without retry",
    async (_reason, value, status) => {
      let claims = 0;
      server.use(
        http.post("*/v1/buddy/editorial/claim", () => {
          claims++;
          return HttpResponse.json(value, { status });
        }),
      );
      const view = mount(<Delivery />, [supervisionFrame(editorialContext)]);
      await waitFor(() => expect(claims).toBe(1));
      await act(async () => {
        await Promise.resolve();
      });
      view.rerender(<Delivery />);
      expect(screen.queryByText(speech.text)).toBeNull();
      expect(screen.queryByText(winningClaim.text)).toBeNull();
      expect(screen.queryByRole("button", { name: "Helpful" })).toBeNull();
      expect(claims).toBe(1);
    },
  );
  it("retains unmarked legacy avatar text but never claims editorial avatar speech", () => {
    const view = render(<Delivery surface="avatar" />, {
      preloadedState: config,
    });
    expect(screen.queryByText(speech.text)).toBeNull();
    view.rerender(<Delivery surface="avatar" marked={false} />);
    expect(screen.getByText(speech.text)).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Helpful" })).toBeNull();
  });
  it("withholds a late response after changing endpoint", async () => {
    let started = false;
    let finish: () => void = () => {
      throw new Error("not started");
    };
    const gate = new Promise<void>((resolve) => {
      finish = resolve;
    });
    server.use(
      http.post("*/v1/buddy/editorial/claim", async () => {
        started = true;
        await gate;
        return HttpResponse.json(winningClaim);
      }),
    );
    const view = mount(<Delivery />, [supervisionFrame(editorialContext)]);
    server.use(
      http.get(
        "http://127.0.0.1:8002/v1/event-bus",
        () => new HttpResponse(null, { status: 401 }),
      ),
    );
    await waitFor(() => expect(started).toBe(true));
    act(() => {
      view.store.dispatch(
        updateConfig({ lspUrl: "http://127.0.0.1:8002", lspPort: 8002 }),
      );
    });
    await act(async () => {
      finish();
      await gate;
    });
    expect(screen.queryByText(speech.text)).toBeNull();
    expect(screen.queryByText(winningClaim.text)).toBeNull();
  });
});
