import { afterEach, describe, expect, it, vi } from "vitest";
import { act } from "react-dom/test-utils";
import { screen, fireEvent } from "../../../utils/test-utils";
import { WorkPanel } from "./WorkPanel";
import { workFixture } from "../../../services/refact/workFixtures";

import { encodeVariant } from "../../../services/refact/eventBus/variant";
import {
  coordinationBusFixture,
  renderOnBus,
} from "./coordinationBusTestFixture";

// AgentWorkSection navigation tests live in AgentWorkSection.test.tsx.
afterEach(() => {
  vi.restoreAllMocks();
});

const renderPanel = () => renderOnBus(<WorkPanel />);

const workHandler = (payload: unknown, variant?: string) =>
  coordinationBusFixture([{ topic: "work.overview", payload, variant }]);

describe("Work panel", () => {
  it("renders explicit unavailable state without empty success", async () => {
    coordinationBusFixture([
      {
        topic: "work.overview",
        type: "unavailable",
        payload: { code: "unavailable" },
      },
    ]);
    renderPanel();
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Work unavailable",
    );
    expect(screen.queryByText("No observed work")).not.toBeInTheDocument();
  });
  it("renders an honest empty projection", async () => {
    workHandler({ ...workFixture, rows: [], total: 0, returned: 0 });
    renderPanel();
    expect(await screen.findByText("No observed work")).toBeInTheDocument();
    expect(
      screen.getByText(/does not mean files are safe/),
    ).toBeInTheDocument();
  });
  it("distinguishes parked, attention and historical work", async () => {
    workHandler({
      ...workFixture,
      rows: [
        {
          ...workFixture.rows[0],
          state: "parked",
          attention: true,
          freshness: "stale",
        },
      ],
    });
    renderPanel();
    expect(await screen.findByText("Parked")).toBeInTheDocument();
    expect(screen.getByText("Needs attention")).toBeInTheDocument();
    expect(screen.getByText(/Stale/)).toBeInTheDocument();
    expect(screen.getByText(/File activity/)).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Next page" })).toBeDisabled();
  });

  it("renders a closed row instead of blanking the panel", async () => {
    workHandler({
      ...workFixture,
      rows: [{ ...workFixture.rows[0], state: "closed" }],
    });
    renderPanel();
    expect(await screen.findByLabelText("Work state")).toHaveAttribute(
      "data-value",
      "closed",
    );
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });

  it("reports zero, one and many waiting questions without inventing a count", async () => {
    workHandler({
      ...workFixture,
      rows: [
        { ...workFixture.rows[0], open_questions: 0 },
        {
          ...workFixture.rows[0],
          key: { runtime: "trajectory", id: "one" },
          open_questions: 1,
        },
        {
          ...workFixture.rows[0],
          key: { runtime: "trajectory", id: "many" },
          open_questions: 4,
        },
        {
          ...workFixture.rows[0],
          key: { runtime: "trajectory", id: "silent" },
        },
      ],
      total: 4,
      returned: 4,
    });
    renderPanel();
    const questions = await screen.findAllByLabelText("Waiting questions");
    expect(questions.map((node) => node.textContent)).toEqual([
      "No waiting questions",
      "1 waiting question",
      "4 waiting questions",
      "Waiting questions: unknown",
    ]);
    expect(questions[3]).toHaveAttribute("data-value", "unknown");
  });

  it("names the admission class a queued row waits in, or says unknown", async () => {
    workHandler({
      ...workFixture,
      rows: [
        { ...workFixture.rows[0], priority: "user_blocking" },
        {
          ...workFixture.rows[0],
          key: { runtime: "trajectory", id: "plain" },
        },
      ],
      total: 2,
      returned: 2,
    });
    renderPanel();
    const classes = await screen.findAllByLabelText("Admission class");
    expect(classes[0]).toHaveAttribute("data-value", "user_blocking");
    expect(classes[1]).toHaveAttribute("data-value", "unknown");
    expect(classes[1]).toHaveTextContent("unknown");
  });

  it("withholds the per-row signals of a withheld row rather than guessing them", async () => {
    workHandler({
      ...workFixture,
      rows: [
        {
          ...workFixture.rows[0],
          title: undefined,
          disclosure: "withheld",
        },
      ],
    });
    renderPanel();
    await screen.findByText("Work withheld by privacy policy");
    expect(
      screen.queryByLabelText("Waiting questions"),
    ).not.toBeInTheDocument();
    expect(screen.queryByLabelText("Admission class")).not.toBeInTheDocument();
    expect(screen.getByLabelText("Work state")).toHaveAttribute(
      "data-value",
      "queued",
    );
  });

  it("renders one, many and paged rows with truthful totals", async () => {
    const many = Array.from({ length: 3 }, (_, index) => ({
      ...workFixture.rows[0],
      key: { runtime: "trajectory" as const, id: `chat-${index}` },
      title: `Work ${index}`,
      state: index === 0 ? ("queued" as const) : ("running" as const),
    }));
    coordinationBusFixture([
      {
        topic: "work.overview",
        payload: {
          ...workFixture,
          rows: many.slice(0, 2),
          total: 3,
          returned: 2,
          next_cursor: "page-2",
        },
      },
      {
        topic: "work.overview",
        variant: encodeVariant("work-list", { cursor: "page-2" }),
        payload: { ...workFixture, rows: [many[2]], total: 3, returned: 1 },
      },
    ]);
    renderPanel();
    expect(await screen.findByText("Work 0")).toBeInTheDocument();
    expect(screen.getByText("Work 1")).toBeInTheDocument();
    expect(screen.queryByText("Work 2")).not.toBeInTheDocument();
    expect(screen.getByText(/3 observed/)).toBeInTheDocument();
    expect(screen.getByText("Queued")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Next page" }));
    expect(await screen.findByText("Work 2")).toBeInTheDocument();
    expect(screen.queryByText("Work 0")).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Next page" })).toBeDisabled();
    fireEvent.click(screen.getByRole("button", { name: "First page" }));
    expect(await screen.findByText("Work 0")).toBeInTheDocument();
  });

  it("renders nothing about overlap when the page reports none", async () => {
    workHandler(workFixture);
    renderPanel();
    await screen.findByText("Board work");
    expect(screen.queryByLabelText("File overlap")).not.toBeInTheDocument();
    expect(screen.queryByText(/overlap/i)).not.toBeInTheDocument();
    expect(screen.queryByText(/same physical file/i)).not.toBeInTheDocument();
  });

  it("marks a withheld row without leaking it and without inventing a count", async () => {
    workHandler({
      ...workFixture,
      rows: [
        {
          ...workFixture.rows[0],
          title: undefined,
          disclosure: "withheld",
        },
        {
          ...workFixture.rows[0],
          key: { runtime: "trajectory", id: "visible" },
          title: "Visible work",
          disclosure: "full",
        },
      ],
      total: 2,
      returned: 2,
    });
    renderPanel();
    expect(
      await screen.findByText("Work withheld by privacy policy"),
    ).toBeInTheDocument();
    expect(
      screen.getByLabelText("Withheld by privacy policy"),
    ).toBeInTheDocument();
    expect(screen.getByText("Visible work")).toBeInTheDocument();
    expect(
      screen.queryByLabelText("Withheld work count"),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByText(/reduced by your privacy policy/),
    ).not.toBeInTheDocument();
    expect(screen.getByText(/File activity/)).toBeInTheDocument();
  });

  it("reports the withheld count only when the payload supplies one", async () => {
    workHandler({ ...workFixture, withheld_rows: 3 });
    renderPanel();
    expect(
      await screen.findByLabelText("Withheld work count"),
    ).toHaveTextContent("3 rows were reduced by your privacy policy.");
  });

  it("hides cached rows after revocation and requires a fresh snapshot before showing them again", async () => {
    const bus = workHandler(workFixture);
    renderPanel();
    const title = workFixture.rows[0].title ?? "";
    expect(await screen.findByText(title)).toBeInTheDocument();
    await act(async () => {
      bus.topicError("work.overview", "revoked");
      await Promise.resolve();
    });
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Access is denied",
    );
    expect(screen.queryByText(title)).not.toBeInTheDocument();
    await act(async () => {
      bus.push({ topic: "work.overview", payload: workFixture });
      await Promise.resolve();
    });
    expect(screen.queryByText(title)).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Refresh" }));
    expect(await screen.findByText(title)).toBeInTheDocument();
  });

  it("renders live changes and can explicitly return from an unavailable cursor", async () => {
    const variant = encodeVariant("work-list", { cursor: "expired" });
    const first = { ...workFixture, next_cursor: "expired" };
    const bus = coordinationBusFixture([
      { topic: "work.overview", payload: first },
      {
        topic: "work.overview",
        variant,
        type: "unavailable",
        payload: { code: "unavailable" },
      },
    ]);
    renderPanel();
    expect(
      await screen.findByRole("button", { name: "Next page" }),
    ).toBeEnabled();
    fireEvent.click(screen.getByRole("button", { name: "Next page" }));
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Work unavailable",
    );
    fireEvent.click(screen.getByRole("button", { name: "Refresh" }));
    expect(
      await screen.findByText(workFixture.rows[0].title ?? ""),
    ).toBeInTheDocument();
    await act(async () => {
      bus.push({
        topic: "work.overview",
        payload: {
          ...first,
          rows: [{ ...first.rows[0], title: "Work changed on the bus" }],
        },
      });
      await Promise.resolve();
    });
    expect(
      await screen.findByText("Work changed on the bus"),
    ).toBeInTheDocument();
    expect(
      bus.controls
        .flatMap((control) => control.replace ?? [])
        .filter(
          (key) =>
            key.scope.kind === "project" && key.scope.variant === variant,
        ),
    ).toHaveLength(1);
  });
});
