import { EventBusClient } from "../../src/services/refact/eventBus/client";
import { fetchBusTransport } from "../../src/services/refact/eventBus/transport";
import {
  sendVersionedUserMessage,
  submitQuestionResponse,
} from "../../src/services/refact/chatCommands";

const chatIds = Array.from(
  { length: 8 },
  (_, index) => `visible-chat-${index}`,
);
const ready = new Set<string>();
const errors: string[] = [];
const controllers: AbortController[] = [];
let bus: EventBusClient | undefined;
const revisions = new Map<string, string>();
let commandState = "idle";

const harness = {
  async start(engineUrl: string) {
    const config = { host: "web" as const, lspUrl: engineUrl };
    for (let index = 0; index < 3; index += 1) {
      const controller = new AbortController();
      controllers.push(controller);
      const response = await fetch(`${engineUrl}/panel/${index}`, {
        signal: controller.signal,
      });
      if (!response.ok)
        throw new Error(`Panel stream failed: ${response.status}`);
    }
    bus = new EventBusClient(
      fetchBusTransport(`${config.lspUrl}/v1/event-bus`),
      {
        hello(identity) {
          if (identity.kind === "worker")
            bus?.replace(
              chatIds.map((chat_id) => ({
                topic: "chat.thread",
                scope: {
                  kind: "project",
                  project_id: identity.project_id,
                  chat_id,
                },
              })),
            );
        },
        frame(_id, frame) {
          if (
            frame.type !== "snapshot" ||
            frame.scope.kind !== "project" ||
            !frame.scope.chat_id ||
            !frame.payload ||
            typeof frame.payload !== "object" ||
            !("settings_revision" in frame.payload) ||
            typeof frame.payload.settings_revision !== "string"
          )
            return;
          revisions.set(frame.scope.chat_id, frame.payload.settings_revision);
          ready.add(frame.scope.chat_id);
        },
        status(_status, error) {
          if (error) errors.push(error.message);
        },
        topicError(_id, error) {
          errors.push(error.message);
        },
        invalidate() {},
      },
    );
    bus.start();
  },
  send(engineUrl: string) {
    commandState = "pending";
    const config = { host: "web" as const, lspUrl: engineUrl };
    const revision = revisions.get(chatIds[0]);
    if (!revision) throw new Error("Missing scoped initial chat revision");
    void Promise.all([
      sendVersionedUserMessage(
        chatIds[0],
        "socket regression",
        config,
        { revision },
        { clientMessageId: "message-request" },
      ),
      submitQuestionResponse(
        chatIds[1],
        "pending-question",
        123,
        {
          answers: [{ id: "proceed", disposition: "answered", answer: true }],
          overall_comments: "",
        },
        "question-request",
        config,
      ),
    ]).then(
      () => {
        commandState = "completed";
      },
      (error: unknown) => {
        commandState = "failed";
        errors.push(String(error));
      },
    );
  },
  state() {
    return { ready: [...ready].sort(), commandState, errors: [...errors] };
  },
  stop() {
    bus?.stop();
    controllers.splice(0).forEach((controller) => controller.abort());
  },
};

declare global {
  interface Window {
    chatStreamHarness: typeof harness;
  }
}

window.chatStreamHarness = harness;
