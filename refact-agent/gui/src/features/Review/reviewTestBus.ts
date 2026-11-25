import { http } from "msw";
import type { AppStore } from "../../app/store";
import type { TopicKey } from "../../services/refact/eventBus/protocol";
import {
  startEventBus,
  stopEventBus,
} from "../../services/refact/eventBus/store";
import { updateConfig } from "../Config/configSlice";
import { server } from "../../utils/mockServer";
import { reviewBusFixture } from "./reviewBusFixture";

export function serveReviewBus(resolve: (key: TopicKey) => unknown) {
  const fixture = reviewBusFixture(resolve);
  server.use(
    http.get("*/v1/event-bus", ({ request }) => fixture.open(request)),
    http.post("*/v1/event-bus/control", ({ request }) =>
      fixture.control(request),
    ),
  );
  return {
    ...fixture,
    start: (store: AppStore) => {
      store.dispatch(
        updateConfig({ host: "web", lspUrl: "http://127.0.0.1:24481" }),
      );
      store.dispatch(startEventBus());
    },
  };
}

export function stopReviewBus(store: AppStore) {
  store.dispatch(stopEventBus());
}
