import { describe, expect, it, vi } from "vitest";
import { http, HttpResponse } from "msw";
import { server } from "../../utils/mockServer";
import { render, screen, waitFor, within } from "../../utils/test-utils";
import { BoardOwnerPanel } from "./BoardOwnerPanel";
import type { TaskBoard, TrajectoryInfo } from "../../services/refact/tasks";

const taskId = "disposable-task";
const route = `*/v1/tasks/${taskId}/board/owner-recovery`;
const owner = "planner-old";
const target = "planner-new";
const linked = "linked-not-a-planner";
const pinned = {
  expected_owner_chat_id: owner,
  expected_owner_epoch: 3,
  target_chat_id: target,
};
const board: TaskBoard = {
  owner_chat_id: owner,
  owner_epoch: 3,
  rev: 7,
  schema_version: 1,
  cards: [],
  columns: [],
};

function row(id: string, role: string): TrajectoryInfo {
  return {
    id,
    title: `Chat ${id}`,
    task_role: role,
    mode: role === "planner" ? "task_planner" : "agent",
    created_at: "2025-11-04T01:02:03Z",
    updated_at: "2025-11-04T01:02:03Z",
  };
}

function mount(
  rows: TrajectoryInfo[] = [
    row(owner, "planner"),
    row(target, "planner"),
    row(linked, "linked"),
  ],
) {
  const onOpenOwner = vi.fn();
  const view = render(
    <BoardOwnerPanel
      taskId={taskId}
      board={board}
      planners={rows}
      onOpenOwner={onOpenOwner}
    />,
    {
      preloadedState: {
        config: { apiKey: "test", lspPort: 8001, themeProps: {}, host: "web" },
      },
    },
  );
  return { ...view, onOpenOwner };
}

describe("BoardOwnerPanel", () => {
  it("opens exactly the recorded saved owner without a transfer, even without a live session", async () => {
    const writes = vi.fn();
    server.use(
      http.post(route, () => {
        writes();
        return HttpResponse.error();
      }),
    );
    const { user, onOpenOwner } = mount();
    expect(screen.getByText(owner)).toBeInTheDocument();
    await user.click(
      screen.getByRole("button", { name: "Open owning planner" }),
    );
    expect(onOpenOwner).toHaveBeenCalledExactlyOnceWith(owner);
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    expect(writes).not.toHaveBeenCalled();
  });

  it("does not substitute the latest planner when the recorded owner is absent", () => {
    const { onOpenOwner } = mount([row(target, "planner")]);
    expect(screen.getByText(owner)).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Open owning planner" }),
    ).toBeDisabled();
    expect(onOpenOwner).not.toHaveBeenCalled();
  });

  it("uses ordinary owner-directed handoff for a restorable owner", async () => {
    server.use(
      http.get(route, () =>
        HttpResponse.json({
          owner_chat_id: owner,
          owner_state: "available",
          owner_epoch: 3,
        }),
      ),
    );
    const { user, onOpenOwner } = mount();
    await user.click(screen.getByRole("button", { name: "Review ownership" }));
    expect(await screen.findByText(/For a handoff/)).toBeVisible();
    expect(screen.queryByRole("combobox")).not.toBeInTheDocument();
    await user.click(
      within(screen.getByRole("dialog")).getByRole("button", {
        name: "Open owning planner",
      }),
    );
    expect(onOpenOwner).toHaveBeenCalledExactlyOnceWith(owner);
  });

  it("reports unavailable operator transport without using the general API credential", async () => {
    let authorization: string | null | undefined;
    server.use(
      http.get(route, ({ request }) => {
        authorization = request.headers.get("Authorization");
        return HttpResponse.json(
          { error: "Operator required" },
          { status: 403 },
        );
      }),
    );
    const { user } = mount();
    await user.click(screen.getByRole("button", { name: "Review ownership" }));
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "authenticated daemon operator",
    );
    expect(authorization).toBeNull();
    expect(
      screen.queryByRole("button", { name: "Review replacement" }),
    ).not.toBeInTheDocument();
  });

  it("requires the preview to validate the selected target, not just return a token", async () => {
    const writes = vi.fn();
    server.use(
      http.get(route, () =>
        HttpResponse.json({
          owner_chat_id: owner,
          owner_epoch: 3,
          owner_state: "invalid",
        }),
      ),
      http.post(`${route}/preview`, () =>
        HttpResponse.json({
          ...pinned,
          target_chat_id: linked,
          confirmation_token: "unbound-token",
        }),
      ),
      http.post(route, () => {
        writes();
        return HttpResponse.error();
      }),
    );
    const { user } = mount();
    await user.click(screen.getByRole("button", { name: "Review ownership" }));
    await user.selectOptions(await screen.findByRole("combobox"), target);
    await user.click(
      screen.getByRole("button", { name: "Review replacement" }),
    );
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "could not be confirmed",
    );
    expect(
      screen.queryByRole("button", { name: "Confirm recovery" }),
    ).not.toBeInTheDocument();
    expect(writes).not.toHaveBeenCalled();
  });

  it.each(["cancel", "confirm", "conflict", "denied"])(
    "pins the validated pair and requires an explicit confirmation (%s)",
    async (result) => {
      const previews: unknown[] = [],
        writes: unknown[] = [];
      let reads = 0;
      const token = "confirmation-test-only";
      server.use(
        http.get(route, () => {
          reads++;
          return HttpResponse.json({
            owner_chat_id: owner,
            owner_epoch: 3,
            owner_state: result === "confirm" ? "invalid" : "missing",
          });
        }),
        http.post(`${route}/preview`, async ({ request }) => {
          previews.push(await request.json());
          return HttpResponse.json({ ...pinned, confirmation_token: token });
        }),
        http.post(route, async ({ request }) => {
          writes.push(await request.json());
          return result === "conflict" || result === "denied"
            ? HttpResponse.json(
                { error: "Not applied" },
                { status: result === "conflict" ? 409 : 403 },
              )
            : HttpResponse.json({
                ...board,
                owner_chat_id: target,
                owner_epoch: 4,
              });
        }),
      );
      const { user, onOpenOwner, store } = mount([
        row(target, "planner"),
        row(linked, "linked"),
      ]);
      await user.click(
        screen.getByRole("button", { name: "Review ownership" }),
      );
      const selection = await screen.findByRole("combobox", {
        name: "Replacement planner",
      });
      expect(
        screen.getByRole("button", { name: "Review replacement" }),
      ).toBeDisabled();
      expect(
        screen.queryByRole("option", { name: new RegExp(linked) }),
      ).not.toBeInTheDocument();
      await user.selectOptions(selection, target);
      expect(writes).toEqual([]);
      await user.click(
        screen.getByRole("button", { name: "Review replacement" }),
      );
      const dialog = await screen.findByRole("dialog", {
        name: "Confirm board owner recovery",
      });
      expect(dialog).toHaveTextContent(`Replace ${owner} with ${target}`);
      expect(dialog).toHaveTextContent("epoch 3");
      expect(dialog).not.toHaveTextContent(token);
      expect(previews).toEqual([pinned]);
      expect(writes).toEqual([]);
      if (result === "cancel") {
        await user.click(
          within(dialog).getByRole("button", { name: "Cancel" }),
        );
        expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
        expect(writes).toEqual([]);
      } else {
        await user.click(
          within(dialog).getByRole("button", { name: "Confirm recovery" }),
        );
        await waitFor(() =>
          expect(writes).toEqual([{ ...pinned, confirmation_token: token }]),
        );
        if (result === "confirm") {
          expect(await screen.findByRole("status")).toHaveTextContent(
            `Board owner changed to ${target}`,
          );
        } else {
          expect(await screen.findByRole("alert")).toHaveTextContent(
            result === "conflict" ? "Ownership conflict" : "not authorized",
          );
          expect(
            screen.queryByRole("button", { name: "Confirm recovery" }),
          ).not.toBeInTheDocument();
          await user.click(
            screen.getByRole("button", { name: "Refresh ownership" }),
          );
          await screen.findByRole("combobox");
          expect(reads).toBe(2);
          expect(
            screen.getByRole("button", { name: "Review replacement" }),
          ).toBeDisabled();
          expect(writes).toHaveLength(1);
          expect(previews).toHaveLength(1);
        }
      }
      expect(JSON.stringify(store.getState())).not.toContain(token);
      expect(onOpenOwner).not.toHaveBeenCalled();
    },
  );
});
