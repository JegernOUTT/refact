import { http, HttpResponse } from "msw";
import { describe, expect, it, vi } from "vitest";
import { server } from "../../../utils/mockServer";
import { fireEvent, render, screen, waitFor } from "../../../utils/test-utils";
import { CreateItemDialog } from "./CreateItemDialog";

function renderCreateDialog(type: "skill" | "command", hasProjectRoot = true) {
  const onCreated = vi.fn();
  const onOpenChange = vi.fn();
  const { store } = render(
    <CreateItemDialog
      type={type}
      open
      onOpenChange={onOpenChange}
      onCreated={onCreated}
      hasProjectRoot={hasProjectRoot}
    />,
    {
      preloadedState: {
        config: {
          apiKey: "test",
          lspPort: 8001,
          themeProps: {},
          host: "vscode",
        },
      },
    },
  );
  return { onCreated, onOpenChange, store };
}

function submit(name: string, description = "") {
  fireEvent.change(screen.getByPlaceholderText("my_skill"), {
    target: { value: name },
  });
  fireEvent.change(screen.getByPlaceholderText("Brief description"), {
    target: { value: description },
  });
  fireEvent.click(screen.getByRole("button", { name: "Create" }));
}

describe("CreateItemDialog", () => {
  it("shows the daemon's duplicate Skill message and leaves the form open", async () => {
    const post = vi.fn<(body: unknown) => void>();
    server.use(
      http.post("*/v1/ext/skills", async ({ request }) => {
        post(await request.json());
        return HttpResponse.json(
          { error: "skill already exists" },
          { status: 409 },
        );
      }),
    );
    const { onCreated, onOpenChange } = renderCreateDialog("skill");
    submit("existing-skill", "A description");

    expect(await screen.findByRole("alert")).toHaveTextContent(
      /^skill already exists$/,
    );
    expect(post).toHaveBeenCalledExactlyOnceWith({
      name: "existing-skill",
      description: "A description",
      scope: "local",
      body: "",
    });
    expect(screen.getByRole("dialog", { name: "Create Skill" })).toBeVisible();
    expect(screen.getByPlaceholderText("my_skill")).toHaveValue(
      "existing-skill",
    );
    expect(onOpenChange).not.toHaveBeenCalled();
    expect(onCreated).not.toHaveBeenCalled();
  });

  it("still submits a command in global scope and reports success", async () => {
    const post = vi.fn<(body: unknown) => void>();
    server.use(
      http.post("*/v1/ext/commands", async ({ request }) => {
        post(await request.json());
        return HttpResponse.json({ ok: true }, { status: 201 });
      }),
    );
    const { onCreated, onOpenChange } = renderCreateDialog("command", false);
    submit("new-command", "A command");

    await waitFor(() =>
      expect(onCreated).toHaveBeenCalledExactlyOnceWith("new-command"),
    );
    expect(post).toHaveBeenCalledExactlyOnceWith({
      name: "new-command",
      description: "A command",
      scope: "global",
    });
    expect(onOpenChange).toHaveBeenCalledExactlyOnceWith(false);
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });

  it("bounds a structured command error detail before rendering it", async () => {
    const detail = `Cannot create command: ${"x".repeat(500)}`;
    server.use(
      http.post("*/v1/ext/commands", () =>
        HttpResponse.json({ detail }, { status: 400 }),
      ),
    );
    renderCreateDialog("command");
    submit("new-command");

    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toBe(`${detail.slice(0, 299)}…`);
  });

  it.each([
    [
      "unrecognized JSON",
      () => HttpResponse.json({ error: { debug: "hidden" } }, { status: 500 }),
    ],
    [
      "blank message",
      () => HttpResponse.json({ error: "   " }, { status: 500 }),
    ],
    [
      "non-JSON body",
      () => HttpResponse.html("<h1>Do not show this</h1>", { status: 502 }),
    ],
  ] as const)("shows a safe fallback for %s", async (_label, response) => {
    server.use(http.post("*/v1/ext/skills", () => response()));
    renderCreateDialog("skill");
    submit("new-skill", "A description");

    expect(await screen.findByRole("alert")).toHaveTextContent(
      /^Could not create the skill\. Please try again\.$/,
    );
  });

  it("keeps client-side command name validation in front of the mutation", () => {
    const { onCreated, onOpenChange, store } = renderCreateDialog("command");
    submit("bad/name");

    expect(screen.getByRole("alert")).toHaveTextContent(
      /^Name must not contain spaces, slashes, or dots$/,
    );
    expect(screen.getByRole("button", { name: "Create" })).toBeEnabled();
    expect(store.getState().extensionsApi.mutations).toEqual({});
    expect(onCreated).not.toHaveBeenCalled();
    expect(onOpenChange).not.toHaveBeenCalled();
  });
});
