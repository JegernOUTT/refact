import { coreBusFixture } from "../../__tests__/coreBusFixture";
import type { ChatActivity } from "../../services/refact/trajectories";
import type { Config } from "../Config/configSlice";

export const activityTestConfig = {
  host: "web",
  dev: true,
  lspPort: 8001,
  themeProps: {},
} satisfies Config;

export function activityBusFixture(chats?: ChatActivity[]) {
  const bus = coreBusFixture(
    chats && [{ topic: "chat.activity", payload: { chats } }],
  );
  return {
    ...bus,
    activity: (rows: ChatActivity[]) =>
      bus.push({ topic: "chat.activity", payload: { chats: rows } }),
  };
}
