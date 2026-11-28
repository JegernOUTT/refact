import type { setUpStore } from "../../src/app/store";
import { makeSurfaceKey } from "../../src/features/Workspace/surfaceKey";
import {
  openTab,
  setActiveTab,
  splitTab,
} from "../../src/features/Workspace/workspaceSlice";

const params = new URLSearchParams(location.search);
const split = params.has("split");
const kind = params.get("surface") === "task" ? "task" : "buddy";
params.set("route", "chat-dnd");
params.set("toolbar_alignment", "1");
params.set("unsplit", "1");
history.replaceState(null, "", `?${params}`);
await import("./route-showcase");
const store = (
  window as unknown as {
    __toolbarAlignmentStore: ReturnType<typeof setUpStore>;
  }
).__toolbarAlignmentStore;
const key = makeSurfaceKey(kind, kind === "task" ? "embedded" : "home");
store.dispatch(openTab(key));
store.dispatch(setActiveTab(key));

if (split)
  store.dispatch(
    splitTab({
      tabId: store.getState().workspace.activeTabId!,
      dir: "row",
      surfaceKey: makeSurfaceKey("chat", "showcase-chat-b"),
    }),
  );
