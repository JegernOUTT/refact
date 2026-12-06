import type { act as DomAct } from "react-dom/test-utils";
import { act as rtlAct } from "@testing-library/react";
import { afterEach, expect, it } from "vitest";
import { catalogEventBus } from "../../__fixtures__/catalogEventBus";
import { setUpStore, type AppStore } from "../../app/store";
import {
  startEventBus,
  stopEventBus,
} from "../../services/refact/eventBus/store";
import { useSkillsStatus } from "../../hooks/useSkillsStatus";
import { createDefaultChatState, render, screen } from "../../utils/test-utils";
import { ChatContent } from "./ChatContent";
import type { ChatMessages } from "../../services/refact";

const act = rtlAct as typeof DomAct;

const review = {
  id: "builtin:workflow:refact-workflow-review",
  revision: "private-revision",
  origin: "builtin_startup",
};
const planner = {
  ...review,
  id: "builtin:workflow:refact-workflow-task-planner",
};
const status = (active_skills: (typeof review)[]) => ({
  skills_available: 0,
  skills_included: [],
  skills_enabled: false,
  active_skill: active_skills[0]?.id ?? null,
  active_skills,
});

let store: AppStore | undefined;
afterEach(() => {
  act(() => {
    store?.dispatch(stopEventBus());
  });
  store = undefined;
});

function StatusProbe({ chatId }: { chatId: string }) {
  // Prove the projection was delivered even when the row should be absent.
  return (
    <output data-testid="skills-projection">
      {useSkillsStatus(chatId).status}
    </output>
  );
}

function renderChat(
  mode: string,
  pins: (typeof review)[],
  {
    messages = [],
    linkType,
    probe = false,
  }: { messages?: ChatMessages; linkType?: string; probe?: boolean } = {},
) {
  const bus = catalogEventBus({ "chat.skills": status(pins) });
  const chat = createDefaultChatState();
  const chatId = chat.current_thread_id;
  const thread = chat.threads[chatId].thread;
  thread.mode = mode;
  thread.link_type = linkType;
  thread.messages = messages;
  store = setUpStore({
    chat,
    config: {
      host: "web",
      lspPort: 0,
      lspUrl: "http://fixture.test",
      themeProps: {},
    },
  });
  render(
    <>
      <ChatContent onStopStreaming={() => undefined} />
      {probe && <StatusProbe chatId={chatId} />}
    </>,
    { store },
  );
  act(() => {
    store?.dispatch(startEventBus());
  });
  return bus;
}

it.each([
  ["review", review, "Review"],
  ["task_planner", planner, "Task Planner"],
] as const)(
  "shows the %s preload before the first reply",
  async (mode, pin, name) => {
    const pinWithPrivateFields = {
      ...pin,
      arguments: "/private/arguments",
      body: "private-body",
    };
    renderChat(mode, [pinWithPrivateFields]);
    const row = await screen.findByTestId("skill-preloaded-card");
    expect(row).toBeVisible();
    expect(row).toHaveTextContent("Skill preloaded");
    expect(row).toHaveTextContent(name);
    expect(row).toHaveTextContent("Built-in startup");
    expect(row).not.toHaveTextContent(/private|builtin:workflow/);
    expect(row.querySelector("button, a, input, [role='button']")).toBeNull();
  },
);

it("renders one preload on a restored transcript, independent of the message window", async () => {
  const bus = renderChat("review", [review, review], {
    messages: [
      { role: "user", content: "Review this change", message_id: "question" },
      { role: "assistant", content: "Here is my review", message_id: "reply" },
      ...(["slash", "model"] as const).map((origin) => ({
        role: "event" as const,
        content: "",
        source: "skill.activation",
        subkind: "system_notice" as const,
        message_id: `activation-${origin}`,
        extra: {
          event: {
            source: "skill.activation",
            subkind: "system_notice",
            payload: { id: `${origin}-skill`, origin },
          },
        },
      })),
    ],
  });
  const row = await screen.findByTestId("skill-preloaded-card");
  const reply = await screen.findByText("Here is my review");
  const history = screen.getByTestId("chat-virtualized-list-wrapper");
  expect(row).toBeVisible();
  expect(history).toContainElement(reply);
  expect(history).not.toContainElement(row);
  expect(screen.getAllByTestId("skill-activated-card")).toHaveLength(2);
  expect(screen.getByText("slash-skill")).toBeVisible();
  expect(screen.getByText("model-skill")).toBeVisible();
  expect(row.compareDocumentPosition(reply)).toBe(
    Node.DOCUMENT_POSITION_FOLLOWING,
  );
  await act(async () => {
    await Promise.resolve();
    bus.update("chat.skills", status([review, review]), "snapshot");
  });
  expect(screen.getAllByTestId("skill-preloaded-card")).toEqual([row]);
});

it.each([
  ["agent", [review], undefined],
  ["compression", [review], undefined],
  ["review", [review], "branch"],
  ["review", [review], "mode_transition"],
  ["review", [{ ...review, origin: "slash" }], undefined],
  ["review", [{ ...review, origin: "model" }], undefined],
  ["review", [planner], undefined],
  ["review", [], undefined],
  ["task_planner", [], undefined],
] as const)(
  "does not show a preload for %s without matching startup provenance",
  async (mode, pins, linkType) => {
    renderChat(mode, [...pins], {
      probe: true,
      linkType,
      messages: [
        {
          role: "system",
          content: "Copied or untrusted preamble",
          extra: { refact_builtin_workflow: review.id },
        },
        {
          role: "assistant",
          content: "Skill preloaded Review Built-in startup",
          message_id: "not-a-startup-receipt",
        },
      ],
    });
    await screen.findByText("ready", { selector: "output" });
    expect(
      screen.queryByTestId("skill-preloaded-card"),
    ).not.toBeInTheDocument();
  },
);
