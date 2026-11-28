import { act } from "react-dom/test-utils";
import { http, HttpResponse } from "msw";
import { expect, it } from "vitest";
import { composerRenderer } from "../components/ChatForm/composerBusFixture";
import { applyChatEvent } from "../features/Chat/Thread";
import { server } from "../utils/mockServer";
import { createDefaultChatState, screen } from "../utils/test-utils";
import { useGetLinksFromLsp } from "./useLinksFromLsp";

const render = composerRenderer({ modes: [] });

it("does not rerender for streaming text and requests links for the final reply", async () => {
  const bodies: unknown[] = [];
  server.use(
    http.post("*/v1/links", async ({ request }) => {
      bodies.push(await request.json());
      return HttpResponse.json({
        links: [{ link_action: "follow-up", link_text: "Next step" }],
      });
    }),
  );
  const chat = { ...createDefaultChatState(), follow_ups_enabled: true };
  const id = chat.current_thread_id;
  chat.threads[id].streaming = true;
  chat.threads[id].thread.messages = [
    { role: "assistant", message_id: "a", content: "Partial" },
  ];
  let renders = 0;
  function Probe() {
    renders++;
    const result = useGetLinksFromLsp();
    return <span>{result.data?.links[0]?.link_text ?? "No links"}</span>;
  }
  const { store } = render(<Probe />, {
    preloadedState: {
      chat,
      config: {
        host: "web",
        lspUrl: "http://127.0.0.1:8001",
        lspPort: 8001,
        themeProps: {},
      },
    },
  });
  const busyRenders = renders;
  act(() => {
    store.dispatch(
      applyChatEvent({
        type: "stream_delta",
        chat_id: id,
        seq: "1",
        message_id: "a",
        ops: [{ op: "append_content", text: " and final" }],
      }),
    );
  });
  expect(renders).toBe(busyRenders);
  expect(bodies).toHaveLength(0);
  act(() => {
    store.dispatch(
      applyChatEvent({
        type: "stream_finished",
        chat_id: id,
        seq: "2",
        message_id: "a",
        finish_reason: "stop",
      }),
    );
  });
  expect(store.getState().chat.threads[id]?.streaming).toBe(false);
  expect(store.getState().chat.threads[id]?.thread.messages[0]?.content).toBe(
    "Partial and final",
  );
  expect(store.getState().chat.follow_ups_enabled).toBe(true);
  expect(await screen.findByText("Next step")).toBeInTheDocument();
  expect(bodies).toHaveLength(1);
  expect(bodies[0]).toMatchObject({
    messages: [{ role: "assistant", content: "Partial and final" }],
  });
});
