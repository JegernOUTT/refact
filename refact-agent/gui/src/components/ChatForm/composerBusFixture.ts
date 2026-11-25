import { createDefaultChatState, render } from "../../utils/test-utils";
import { connectionSlice } from "../../features/Connection";
import type { RootState } from "../../app/store";
import type { ChatModesMetadata } from "../../services/refact/chatModes";
import {
  topicKeyId,
  type ProjectionFrame,
  type Topic,
} from "../../services/refact/eventBus/protocol";
import { STUB_CAPS_RESPONSE } from "../../__fixtures__/caps";
import { SYSTEM_PROMPTS } from "../../__fixtures__/prompts";

export function composerRenderer(
  modes: ChatModesMetadata,
  caps: () => unknown = () => STUB_CAPS_RESPONSE,
) {
  return (...[ui, options]: Parameters<typeof render>) => {
    const chat = options?.preloadedState?.chat ?? createDefaultChatState();
    const project_id = "composer-fixture";
    const byKey: RootState["eventBus"]["byKey"] = {};
    const put = (topic: Topic, payload: unknown, chat_id?: string) => {
      const frame: ProjectionFrame = {
        v: 1,
        topic,
        scope: { kind: "project", project_id, ...(chat_id && { chat_id }) },
        epoch: "fixture",
        seq: "0",
        subscription_revision: 1,
        type: "snapshot",
        payload,
      };
      byKey[topicKeyId(frame)] = { frame, ready: true };
    };
    put("worker.health", { state: "ready" });
    put("catalog.caps", { schema_version: 1, sections: { caps: caps() } });
    put("catalog.modes", { schema_version: 1, sections: { modes } });
    put("catalog.customization", { system_prompts: SYSTEM_PROMPTS });
    for (const chatId of Object.keys(chat.threads)) {
      put(
        "chat.skills",
        {
          skills_available: 0,
          skills_included: [],
          skills_enabled: false,
          active_skill: null,
        },
        chatId,
      );
    }
    return render(ui, {
      ...options,
      preloadedState: {
        ...options?.preloadedState,
        chat,
        connection: options?.preloadedState?.connection ?? {
          ...connectionSlice.getInitialState(),
          backendStatus: "online",
        },
        eventBus: {
          status: "connected",
          identity: {
            kind: "worker",
            project_id,
            instance_id: "composer-fixture",
          },
          byKey,
        },
      },
    });
  };
}
