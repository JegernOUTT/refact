import type { ReactElement } from "react";
import { onTestFinished } from "vitest";
import { coreBusFixture } from "../../../__tests__/coreBusFixture";
import {
  startEventBus,
  stopEventBus,
} from "../../../services/refact/eventBus/store";
import { server } from "../../../utils/mockServer";
import { render } from "../../../utils/test-utils";

export function coordinationBusFixture(
  ...args: Parameters<typeof coreBusFixture>
) {
  const bus = coreBusFixture(...args);
  server.use(...bus.handlers);
  onTestFinished(() => bus.close());
  return bus;
}

export function renderOnBus(ui: ReactElement) {
  const view = render(ui, {
    preloadedState: {
      config: {
        host: "web",
        engineServed: true,
        lspPort: 8001,
        themeProps: {},
      },
    },
  });
  view.store.dispatch(startEventBus());
  onTestFinished(() => {
    view.store.dispatch(stopEventBus());
  });
  return view;
}
