import { describe, expect, it, vi } from "vitest";
import { http, HttpResponse } from "msw";
import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { Provider } from "react-redux";
import { setUpStore } from "../../app/store";
import { server } from "../../utils/mockServer";
import { KnowledgeWorkspace } from "./KnowledgeWorkspace";

vi.mock("../../services/refact/knowledgeGraphApi", async (importOriginal) => ({
  ...(await importOriginal<
    typeof import("../../services/refact/knowledgeGraphApi")
  >()),
  useGetKnowledgeGraphQuery: () => ({
    data: {
      nodes: [
        {
          id: "new",
          node_type: "doc",
          label: "Current policy",
          has_source: true,
          file_path: "/new.md",
        },
      ],
      edges: [],
      superseded: [
        {
          id: "old",
          node_type: "doc_deprecated",
          label: "Earlier policy",
          file_path: "/old.md",
        },
      ],
    },
  }),
}));

function renderMemories() {
  const writes: unknown[] = [];
  server.use(
    http.post("*/v1/knowledge/read-memory", async ({ request }) => {
      const { file_path } = (await request.json()) as { file_path: string };
      if (file_path === "/old.md")
        return HttpResponse.json({
          content: "Previous rule",
          superseded_by: "new",
          supersession_reason: "Requirements changed",
          can_restore: true,
        });
      return HttpResponse.json({
        content: "New rule",
        source_trajectory_id: "chat-A",
        source_message_range: "0,3",
        can_undo_creation: true,
      });
    }),
    http.post("*/v1/knowledge/:operation", async ({ request, params }) => {
      writes.push([params.operation, await request.json()]);
      return HttpResponse.json({ success: true });
    }),
  );
  render(
    <Provider store={setUpStore()}>
      <KnowledgeWorkspace />
    </Provider>,
  );
  return writes;
}

describe("Memory evidence", () => {
  it("shows source references and undoes creation with archive, never permanent deletion", async () => {
    const user = userEvent.setup();
    const writes = renderMemories();
    expect(screen.queryByText("Earlier policy")).not.toBeInTheDocument();
    await user.click(screen.getByText("Evidence"));
    expect(await screen.findByText("chat-A")).toBeInTheDocument();
    expect(screen.getByText("0,3")).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: /Undo creation/ }));
    await waitFor(() =>
      expect(screen.queryByText("chat-A")).not.toBeInTheDocument(),
    );
    expect(writes).toEqual([
      ["delete-memory", { file_path: "/new.md", archive: true }],
    ]);
  });

  it("shows replacement evidence and restores only the old file's status", async () => {
    const user = userEvent.setup();
    const writes = renderMemories();
    await user.click(screen.getByRole("tab", { name: "Superseded" }));
    await user.click(screen.getByText("Earlier policy"));
    expect(await screen.findByText("Requirements changed")).toBeInTheDocument();
    expect(screen.getByText("Current policy (new)")).toBeInTheDocument();
    expect(screen.getByDisplayValue("Previous rule")).toHaveAttribute(
      "readonly",
    );
    expect(
      screen.queryByRole("button", { name: "Delete" }),
    ).not.toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Restore memory" }));
    await waitFor(() =>
      expect(
        screen.queryByText("Requirements changed"),
      ).not.toBeInTheDocument(),
    );
    expect(writes).toEqual([
      [
        "update-memory",
        { file_path: "/old.md", status: "active", auto_link: false },
      ],
    ]);
  });

  it("keeps the details open when restoration is rejected", async () => {
    const user = userEvent.setup();
    renderMemories();
    server.use(
      http.post("*/v1/knowledge/update-memory", () =>
        HttpResponse.json({ success: false }),
      ),
    );
    await user.click(screen.getByRole("tab", { name: "Superseded" }));
    await user.click(screen.getByText("Earlier policy"));
    await user.click(
      await screen.findByRole("button", { name: "Restore memory" }),
    );
    expect(
      await screen.findByText("Failed to restore memory"),
    ).toBeInTheDocument();
    expect(screen.getByText("Requirements changed")).toBeInTheDocument();
  });
});
