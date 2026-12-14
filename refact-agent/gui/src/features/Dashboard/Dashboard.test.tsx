import { http, HttpResponse } from "msw";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { act } from "react-dom/test-utils";
import { render, screen } from "../../utils/test-utils";
import { server } from "../../utils/mockServer";
import { setBackendStatus } from "../Connection/connectionSlice";
import { setHistoryLoading } from "../History/historySlice";
import { sidebarSectionSnapshotReceived } from "../Sidebar/sidebarSlice";
import { Dashboard } from "./Dashboard";
import type { StreamSectionProps } from "./components/Stream/StreamSection";

vi.mock("./components/Stream", () => ({
  StreamSection: ({ filter }: StreamSectionProps) => (
    <div data-testid="main-stream">
      {filter.kind}:{filter.query}
    </div>
  ),
}));

vi.mock("../Buddy/BuddyDashboardScene", () => ({
  BuddyDashboardScene: () => <section aria-label="Home Buddy" />,
}));

describe("Dashboard composition", () => {
  beforeEach(() => {
    server.use(http.get("*/v1/tasks", () => HttpResponse.json([])));
  });

  it("places Workspaces between the search bar and the main stream", async () => {
    const { store, user, container } = render(<Dashboard />);
    act(() => {
      store.dispatch(setBackendStatus({ status: "online" }));
      store.dispatch(setHistoryLoading(false));
      store.dispatch(
        sidebarSectionSnapshotReceived({ section: "chats", status: "ready" }),
      );
      store.dispatch(
        sidebarSectionSnapshotReceived({ section: "tasks", status: "ready" }),
      );
    });

    expect(screen.getByTestId("main-stream")).toHaveTextContent("all:");
    expect(screen.getByRole("searchbox")).toBeInTheDocument();
    expect(
      screen.getByRole("region", { name: "Home Buddy" }),
    ).toBeInTheDocument();
    expect(container.querySelector(".rf-stagger > :first-child")).toBe(
      screen.getByRole("region", { name: "Home Buddy" }),
    );
    expect(
      container.querySelector(".rf-stagger > :nth-child(2)"),
    ).toContainElement(screen.getByRole("searchbox"));
    expect(container.querySelector(".rf-stagger > :nth-child(3)")).toBe(
      screen.getByRole("region", { name: "Workspaces" }),
    );
    expect(container.querySelectorAll(".rf-stagger > *")).toHaveLength(4);
    await user.click(screen.getByRole("combobox", { name: "Type" }));
    await user.click(screen.getByRole("option", { name: /^Tasks/ }));
    expect(screen.getByTestId("main-stream")).toHaveTextContent("task:");
  });

  it("keeps IDE Home free of web workspace controls", () => {
    const { store } = render(<Dashboard />, {
      preloadedState: {
        config: { host: "vscode", lspPort: 8001, themeProps: {} },
      },
    });
    act(() => {
      store.dispatch(setBackendStatus({ status: "online" }));
    });
    expect(screen.getByRole("searchbox")).toBeInTheDocument();
    expect(screen.queryByRole("region", { name: "Workspaces" })).toBeNull();
  });

  it("preserves offline, loading and error states instead of rendering the stream", () => {
    const { store } = render(<Dashboard />);
    expect(screen.getByText("Connecting to Refact…")).toBeInTheDocument();
    expect(screen.queryByRole("searchbox")).not.toBeInTheDocument();
    expect(
      screen.queryByRole("region", { name: "Home Buddy" }),
    ).not.toBeInTheDocument();
    act(() => {
      store.dispatch(setBackendStatus({ status: "offline" }));
    });
    expect(screen.getByText("Refact engine unavailable")).toBeInTheDocument();
    act(() => {
      store.dispatch(setBackendStatus({ status: "online" }));
    });
    expect(screen.getByRole("searchbox")).toBeInTheDocument();
    expect(
      screen.getByRole("region", { name: "Home Buddy" }),
    ).toBeInTheDocument();
    expect(screen.getByText("Loading")).toBeInTheDocument();
    expect(screen.queryByTestId("main-stream")).not.toBeInTheDocument();
    act(() => {
      store.dispatch(
        sidebarSectionSnapshotReceived({
          section: "tasks",
          status: "error",
          error: "Task service unavailable",
        }),
      );
    });
    expect(
      screen.getByText("Failed to load your workspace"),
    ).toBeInTheDocument();
    expect(screen.getByText("Task service unavailable")).toBeInTheDocument();
    expect(screen.queryByTestId("main-stream")).not.toBeInTheDocument();
  });
});

beforeEach(() => {
  Element.prototype.hasPointerCapture = () => false;
  Element.prototype.setPointerCapture = () => undefined;
  Element.prototype.releasePointerCapture = () => undefined;
  Element.prototype.scrollIntoView = () => undefined;
});
