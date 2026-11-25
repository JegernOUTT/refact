import { STUB_CAPS_RESPONSE } from "../__fixtures__/caps";
import type { RootState } from "../app/store";
import type { ChatModesMetadata } from "../services/refact/chatModes";
import {
  topicKeyId,
  type ProjectionFrame,
  type Topic,
} from "../services/refact/eventBus/protocol";

const PROJECT_ID = "story-project";

const modeDefaults = {
  include_project_info: true,
  auto_approve_editing_tools: false,
  auto_approve_dangerous_commands: false,
};

const STORY_CHAT_MODES: ChatModesMetadata = {
  modes: [
    {
      id: "agent",
      title: "Agent",
      description: "Autonomous coding with project tools",
      tools_count: 12,
      thread_defaults: modeDefaults,
      ui: { order: 1, tags: ["editing", "tools"] },
    },
    {
      id: "ask",
      title: "Ask",
      description: "Discuss the codebase without making edits",
      tools_count: 2,
      thread_defaults: modeDefaults,
      ui: { order: 2, tags: ["chat"] },
    },
  ],
};

export function makeChatBusState({
  caps = STUB_CAPS_RESPONSE,
  modes = STORY_CHAT_MODES,
}: { caps?: unknown; modes?: ChatModesMetadata } = {}): RootState["eventBus"] {
  const byKey: RootState["eventBus"]["byKey"] = {};
  const put = (topic: Topic, payload: unknown) => {
    const frame: ProjectionFrame = {
      v: 1,
      topic,
      scope: { kind: "project", project_id: PROJECT_ID },
      epoch: "story",
      seq: "0",
      subscription_revision: 1,
      type: "snapshot",
      payload,
    };
    byKey[topicKeyId(frame)] = { frame, ready: true };
  };
  put("worker.health", { state: "ready" });
  put("catalog.caps", { schema_version: 1, sections: { caps } });
  put("catalog.modes", { schema_version: 1, sections: { modes } });
  return {
    status: "connected",
    identity: {
      kind: "worker",
      project_id: PROJECT_ID,
      instance_id: "story-worker",
    },
    byKey,
  };
}
