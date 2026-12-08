import { useState } from "react";
import { EditorState } from "@codemirror/state";
import { BlockType, EditorView } from "@codemirror/view";
import { screen, waitFor } from "@testing-library/react";
import { act } from "react-dom/test-utils";
import { afterEach, expect, test, vi } from "vitest";

import { render } from "../../../utils/test-utils";
import * as sharedHost from "../../Workspace/GitPanel/diff/DiffEditorsHost";
import * as editors from "../../Workspace/GitPanel/diff/diffEditors";
import * as language from "../../Workspace/GitPanel/diff/diffLanguage";
import gitStyles from "../../Workspace/GitPanel/diff/GitDiffViewer.module.css";
import styles from "../Review.module.css";
import {
  ReviewDiffEditors,
  type ReviewDiffEditorsProps,
  type RevealRequest,
} from "./ReviewDiffEditors";

afterEach(() => {
  vi.restoreAllMocks();
});

const props: ReviewDiffEditorsProps = {
  mode: "side-by-side",
  left: "old\nkeep\nlast\n",
  right: "new\nkeep\nlast\n",
  path: "snapshot.txt",
  leftLabel: "Captured base",
  rightLabel: "Captured head",
  highlights: {
    left: [],
    right: [
      { id: "f1", kind: "finding", startLine: 1, endLine: 1, active: true },
    ],
  },
  reveal: null,
  onSelection: () => undefined,
};

test("uses the Git host for immutable review highlights, selection and focus-free reveal without rebuilding", () => {
  const host = vi.spyOn(sharedHost, "DiffEditorsHost");
  const create = vi.spyOn(editors, "createDiffEditors");
  const onSelection = vi.fn();
  const { rerender } = render(
    <ReviewDiffEditors {...props} onSelection={onSelection} />,
  );
  expect(host).toHaveBeenCalled();
  expect(create).toHaveBeenCalledTimes(1);
  expect(screen.getByTestId("review-diff-editors")).toHaveClass(
    gitStyles.host,
    styles.diffHost,
  );
  const controller = create.mock.results[0]
    .value as editors.DiffEditorsController;
  const { a, b } = controller.views();
  expect(a?.state.doc.toString()).toBe(props.left);
  expect(b.state.doc.toString()).toBe(props.right);
  expect(b.state.facet(EditorState.readOnly)).toBe(true);
  expect(b.dom.querySelector(".rf-review-hl-finding")).not.toBeNull();
  const focus = vi.spyOn(EditorView.prototype, "focus");
  b.dispatch({ selection: { anchor: 0, head: 8 } });
  expect(onSelection).toHaveBeenLastCalledWith("right", {
    startLine: 1,
    endLine: 2,
  });
  const selection = b.state.selection;
  const nextSelection = vi.fn();
  rerender(
    <ReviewDiffEditors
      {...props}
      highlights={{
        left: [
          { id: "t1", kind: "thread", startLine: 2, endLine: 2, active: true },
        ],
        right: [],
      }}
      reveal={{ pane: "left", line: 2, token: 1 }}
      onSelection={nextSelection}
    />,
  );
  expect(create).toHaveBeenCalledTimes(1);
  expect(controller.views().b).toBe(b);
  expect(b.state.selection).toBe(selection);
  expect(a?.dom.querySelector(".rf-review-hl-thread")).not.toBeNull();
  expect(b.dom.querySelector(".rf-review-hl-finding")).toBeNull();
  expect(focus).not.toHaveBeenCalled();
  a?.dispatch({ selection: { anchor: 0, head: 3 } });
  expect(nextSelection).toHaveBeenLastCalledWith("left", {
    startLine: 1,
    endLine: 1,
  });
});

test("unified populated head retains right-side selection and comment identity", () => {
  const create = vi.spyOn(editors, "createDiffEditors");
  const onSelection = vi.fn();
  const onCommentLine = vi.fn();
  render(
    <ReviewDiffEditors
      {...props}
      mode="unified"
      left=""
      onSelection={onSelection}
      onCommentLine={onCommentLine}
    />,
  );
  const controller = create.mock.results[0]
    .value as editors.DiffEditorsController;
  const { a, b } = controller.views();
  expect(a).toBeNull();
  b.dispatch({ selection: { anchor: 0, head: 3 } });
  expect(onSelection).toHaveBeenLastCalledWith("right", {
    startLine: 1,
    endLine: 1,
  });
  const button = b.dom.querySelector<HTMLButtonElement>(
    '[aria-label="Comment on line 1"]',
  );
  expect(button?.tabIndex).toBe(-1);
  button?.click();
  expect(onCommentLine).toHaveBeenCalledWith("right", 1);
});

test("initializes highlights and reveal after host rebuilds and ignores stale language loads on teardown", async () => {
  const pending: ((support: null) => void)[] = [];
  vi.spyOn(language, "resolveLanguageForPath").mockImplementation(
    () => new Promise((resolve) => pending.push(resolve)),
  );
  const create = vi.spyOn(editors, "createDiffEditors");
  const scroll = vi.spyOn(EditorView, "scrollIntoView");
  const focus = vi.spyOn(EditorView.prototype, "focus");
  const reveal = { pane: "left" as const, line: 2, token: 1 };
  const { rerender, unmount } = render(
    <ReviewDiffEditors {...props} reveal={reveal} />,
  );
  const first = create.mock.results[0].value as editors.DiffEditorsController;
  const staleLanguage = vi.spyOn(first, "setLanguage");
  const destroyFirst = vi.spyOn(first, "destroy");
  rerender(
    <ReviewDiffEditors
      {...props}
      mode="unified"
      path="other.txt"
      reveal={reveal}
    />,
  );
  expect(create).toHaveBeenCalledTimes(2);
  const second = create.mock.results[1].value as editors.DiffEditorsController;
  expect(destroyFirst).toHaveBeenCalledOnce();
  expect(
    second.views().b.dom.querySelector(".rf-review-hl-finding"),
  ).not.toBeNull();
  expect(scroll).toHaveBeenLastCalledWith(4, { y: "center" });
  expect(focus).not.toHaveBeenCalled();
  const currentLanguage = vi.spyOn(second, "setLanguage");
  const destroySecond = vi.spyOn(second, "destroy");
  pending[0](null);
  await waitFor(() => expect(pending).toHaveLength(2));
  expect(staleLanguage).not.toHaveBeenCalled();
  expect(currentLanguage).not.toHaveBeenCalled();
  unmount();
  pending[1](null);
  await Promise.resolve();
  expect(currentLanguage).not.toHaveBeenCalled();
  expect(destroySecond).toHaveBeenCalledOnce();
});

test.each(["unified", "side-by-side"] as const)(
  "%s visits the first changed hunk, traverses deletion/addition and restores keyed snapshots",
  async (mode) => {
    const create = vi.spyOn(editors, "createDiffEditors");
    const scroll = vi.spyOn(EditorView, "scrollIntoView");
    const prefix =
      Array.from({ length: 40 }, (_, i) => `unchanged ${i}`).join("\n") + "\n";
    const middle =
      Array.from({ length: 40 }, (_, i) => `context ${i}`).join("\n") + "\n";
    const positions = new Map<
      string,
      import("./ReviewDiffEditors").DiffPosition
    >();
    const input = {
      ...props,
      mode,
      left: prefix + "deleted\n" + middle,
      right: prefix + middle + "added\n",
      positions,
    };
    const { rerender } = render(
      <ReviewDiffEditors {...input} navigationKey="candidate:full:a:mode" />,
    );
    expect(screen.getByRole("status")).toHaveTextContent("1 / 2 changes");
    expect(scroll).toHaveBeenCalledWith(prefix.length, { y: "center" });
    screen.getByRole("button", { name: "Next change" }).click();
    await waitFor(() =>
      expect(screen.getByRole("status")).toHaveTextContent("2 / 2 changes"),
    );
    expect(screen.getByRole("button", { name: "Next change" })).toBeDisabled();
    const first = create.mock.results[0].value as editors.DiffEditorsController;
    const snapshot = vi.spyOn(first.views().b, "scrollSnapshot");
    first.scrollElement().scrollTop = 10000;
    first.scrollElement().dispatchEvent(new Event("scroll"));
    rerender(
      <ReviewDiffEditors
        key="other"
        {...props}
        positions={positions}
        navigationKey="candidate:full:b:mode"
      />,
    );
    expect(snapshot).toHaveBeenCalled();
    expect(positions.has("candidate:full:a:mode")).toBe(true);
    rerender(
      <ReviewDiffEditors
        key="original"
        {...input}
        navigationKey="candidate:full:a:mode"
      />,
    );
    expect(screen.getByRole("status")).toHaveTextContent("2 / 2 changes");
    screen.getByRole("button", { name: "Previous change" }).click();
    await waitFor(() =>
      expect(screen.getByRole("status")).toHaveTextContent("1 / 2 changes"),
    );
  },
);

test("an explicit reveal overrides cached scroll, but streaming highlights never replay it", () => {
  const create = vi.spyOn(editors, "createDiffEditors");
  const scroll = vi.spyOn(EditorView, "scrollIntoView");
  const positions = new Map<
    string,
    import("./ReviewDiffEditors").DiffPosition
  >();
  const { rerender } = render(
    <ReviewDiffEditors
      {...props}
      positions={positions}
      navigationKey="a"
      reveal={{ pane: "right", line: 2, token: 1 }}
    />,
  );
  rerender(
    <ReviewDiffEditors
      key="b"
      {...props}
      positions={positions}
      navigationKey="b"
    />,
  );
  scroll.mockClear();
  rerender(
    <ReviewDiffEditors
      key="a"
      {...props}
      positions={positions}
      navigationKey="a"
      reveal={{ pane: "right", line: 3, token: 2 }}
    />,
  );
  expect(scroll).toHaveBeenLastCalledWith(9, { y: "center" });
  const builds = create.mock.calls.length;
  scroll.mockClear();
  rerender(
    <ReviewDiffEditors
      key="a"
      {...props}
      positions={positions}
      navigationKey="a"
      reveal={{ pane: "right", line: 3, token: 2 }}
      highlights={{
        left: [],
        right: [
          {
            id: "streamed",
            kind: "finding",
            startLine: 1,
            endLine: 1,
            active: false,
          },
        ],
      }}
    />,
  );
  expect(scroll).not.toHaveBeenCalled();
  expect(create).toHaveBeenCalledTimes(builds);
});

test("initial explicit reveal selects the matching hunk on mount", () => {
  const context =
    Array.from({ length: 40 }, (_, i) => `context ${i}`).join("\n") + "\n";
  render(
    <ReviewDiffEditors
      {...props}
      left={"old\n" + context + "removed\n"}
      right={"new\n" + context + "added\n"}
      reveal={{ pane: "right", line: 42, token: 9 }}
    />,
  );
  expect(screen.getByRole("status")).toHaveTextContent("2 / 2 changes");
  expect(screen.getByRole("button", { name: "Next change" })).toBeDisabled();
});

test("split view scrolls both panes in one native container", () => {
  const create = vi.spyOn(editors, "createDiffEditors");
  render(<ReviewDiffEditors {...props} autoRevealFirstChange={false} />);
  const controller = create.mock.results[0]
    .value as editors.DiffEditorsController;
  const { a, b } = controller.views();
  if (!a) throw new Error("Expected split editors");
  const scroller = controller.scrollElement();
  expect(scroller).toHaveClass("cm-mergeView");
  expect(scroller.contains(a.dom)).toBe(true);
  expect(scroller.contains(b.dom)).toBe(true);
  const paneWrites = vi.fn();
  for (const view of [a, b])
    Object.defineProperty(view.scrollDOM, "scrollTop", {
      configurable: true,
      get: () => 0,
      set: paneWrites,
    });
  const headLine = vi.spyOn(b, "lineBlockAtHeight");
  const baseLine = vi.spyOn(a, "lineBlockAtHeight");
  a.contentDOM.dispatchEvent(new Event("wheel", { bubbles: true }));
  scroller.scrollTop = 160;
  scroller.dispatchEvent(new Event("scroll"));
  expect(paneWrites).not.toHaveBeenCalled();
  expect(headLine).toHaveBeenCalledOnce();
  expect(headLine).toHaveBeenCalledWith(160 + scroller.clientHeight / 2);
  expect(baseLine).not.toHaveBeenCalled();
});

test("scrolling within one change does not re-render the diff", () => {
  const host = vi.spyOn(sharedHost, "DiffEditorsHost");
  const create = vi.spyOn(editors, "createDiffEditors");
  render(
    <ReviewDiffEditors
      {...props}
      mode="unified"
      autoRevealFirstChange={false}
    />,
  );
  const controller = create.mock.results[0]
    .value as editors.DiffEditorsController;
  const scroller = controller.scrollElement();
  scroller.dispatchEvent(new Event("wheel", { bubbles: true }));
  const renders = host.mock.calls.length;
  act(() => {
    for (let top = 0; top <= 60; top += 6) {
      scroller.scrollTop = top;
      scroller.dispatchEvent(new Event("scroll"));
    }
  });
  expect(host.mock.calls.length).toBe(renders);
  expect(screen.getByRole("status")).toHaveTextContent("1 / 1 changes");
});

test("unified scroll remains local", () => {
  const create = vi.spyOn(editors, "createDiffEditors");
  render(<ReviewDiffEditors {...props} mode="unified" />);
  const controller = create.mock.results[0]
    .value as editors.DiffEditorsController;
  const { a, b } = controller.views();
  expect(a).toBeNull();
  b.scrollDOM.scrollTop = 120;
  const write = vi.fn();
  Object.defineProperty(b.scrollDOM, "scrollTop", {
    configurable: true,
    get: () => 120,
    set: write,
  });
  b.scrollDOM.dispatchEvent(new Event("scroll"));
  expect(b.scrollDOM.scrollTop).toBe(120);
  expect(write).not.toHaveBeenCalled();
});

test("split restore returns the shared scroll container to the cached offset", async () => {
  const create = vi.spyOn(editors, "createDiffEditors");
  const positions = new Map<
    string,
    import("./ReviewDiffEditors").DiffPosition
  >();
  const { rerender } = render(
    <ReviewDiffEditors {...props} positions={positions} navigationKey="a" />,
  );
  const first = create.mock.results[0].value as editors.DiffEditorsController;
  first.scrollElement().dispatchEvent(new Event("scroll"));
  rerender(
    <ReviewDiffEditors
      key="b"
      {...props}
      positions={positions}
      navigationKey="b"
    />,
  );
  const cached = positions.get("a");
  if (!cached) throw new Error("Expected cached position");
  positions.set("a", { ...cached, topB: 240 });
  rerender(
    <ReviewDiffEditors
      key="a"
      {...props}
      positions={positions}
      navigationKey="a"
    />,
  );
  const controller = create.mock.results[2]
    .value as editors.DiffEditorsController;
  await waitFor(() => {
    expect(controller.scrollElement().scrollTop).toBe(240);
  });
});

function pendingRestoration() {
  const frames = new Map<number, FrameRequestCallback>();
  let id = 0;
  vi.spyOn(window, "requestAnimationFrame").mockImplementation((callback) => {
    frames.set(++id, callback);
    return id;
  });
  vi.spyOn(window, "cancelAnimationFrame").mockImplementation((key) => {
    frames.delete(key);
  });
  const create = vi.spyOn(editors, "createDiffEditors");
  const positions = new Map<
    string,
    import("./ReviewDiffEditors").DiffPosition
  >();
  const lines = (changed: string) =>
    Array.from({ length: 42 }, (_, i) =>
      i % 6 === 0 ? `${changed} ${i}` : `context ${i}`,
    ).join("\n") + "\n";
  const input = { ...props, left: lines("old"), right: lines("new") };
  const rendered = render(
    <ReviewDiffEditors {...input} positions={positions} navigationKey="a" />,
  );
  const first = create.mock.results[0].value as editors.DiffEditorsController;
  positions.set("a", {
    b: first.views().b.scrollSnapshot(),
    topB: 240,
    chunk: 0,
  });
  rendered.rerender(
    <ReviewDiffEditors
      key="restored"
      {...input}
      positions={positions}
      navigationKey="a"
    />,
  );
  const controller = create.mock.results[1]
    .value as editors.DiffEditorsController;
  const frame = () => {
    const pending = [...frames.values()];
    frames.clear();
    act(() => pending.forEach((callback) => callback(0)));
  };
  return { ...rendered, controller, positions, frame, frames };
}

test("restores absolute offsets after late measured anchor movement without caching transient scroll", () => {
  const { controller, positions, frame } = pendingRestoration();
  const { b } = controller.views();
  const scroller = controller.scrollElement();
  let top = 0;
  const writes = vi.fn((value: number) => {
    top = value;
  });
  Object.defineProperty(scroller, "scrollTop", {
    configurable: true,
    get: () => top,
    set: writes,
  });
  const measure = vi.spyOn(b, "lineBlockAtHeight");
  measure.mockImplementationOnce(() => {
    top = 260;
    return { from: 0 } as ReturnType<EditorView["lineBlockAtHeight"]>;
  });
  frame();
  expect(measure).toHaveBeenCalledWith(240);
  expect(scroller.scrollTop).toBe(240);
  top = 260;
  scroller.dispatchEvent(new Event("scroll"));
  expect(positions.get("a")?.topB).toBe(240);
  frame();
  expect(scroller.scrollTop).toBe(240);
  for (let i = 0; i < 4; i++) frame();
  expect(scroller.scrollTop).toBe(240);
  expect(positions.get("a")?.topB).toBe(240);
  const finished = writes.mock.calls.length;
  for (let i = 0; i < 5; i++) frame();
  expect(writes).toHaveBeenCalledTimes(finished);
});

test.each([
  "wheel",
  "pointerdown",
  "touchstart",
  "keydown",
  "scroller-wheel",
  "scroller-pointerdown",
  "scroller-touchstart",
])("%s cancels pending restoration and preserves the user's scroll", (type) => {
  const { controller, positions, frame } = pendingRestoration();
  const { b } = controller.views();
  const event =
    type === "keydown"
      ? new KeyboardEvent(type, { key: "PageDown", bubbles: true })
      : new Event(type.replace("scroller-", ""), { bubbles: true });
  if (type === "touchstart")
    Object.defineProperty(event, "targetTouches", { value: [] });
  (type.startsWith("scroller-") ? b.scrollDOM : b.contentDOM).dispatchEvent(
    event,
  );
  const scroller = controller.scrollElement();
  scroller.scrollTop = 310;
  scroller.dispatchEvent(new Event("scroll"));
  for (let i = 0; i < 5; i++) frame();
  expect(scroller.scrollTop).toBe(310);
  expect(positions.get("a")?.topB).toBe(310);
});

test.each(["reveal", "hunk", "unmount", "replacement"] as const)(
  "%s cancels pending restoration before it can overwrite newer navigation",
  (action) => {
    const { controller, positions, frame, rerender, unmount } =
      pendingRestoration();
    const { b } = controller.views();
    const measured = vi.spyOn(b, "lineBlockAtHeight");
    if (action === "unmount") unmount();
    else if (action === "hunk")
      screen.getByRole("button", { name: "Next change" }).click();
    else
      rerender(
        <ReviewDiffEditors
          key="restored"
          {...props}
          positions={positions}
          navigationKey={action === "replacement" ? "b" : "a"}
          path={action === "replacement" ? "other.txt" : props.path}
          reveal={
            action === "reveal" ? { pane: "right", line: 3, token: 1 } : null
          }
        />,
      );
    measured.mockClear();
    for (let i = 0; i < 5; i++) frame();
    expect(measured).not.toHaveBeenCalled();
    if (action === "unmount" || action === "replacement")
      expect(positions.get("a")?.topB).toBe(240);
  },
);

test("bounded restoration preserves the cached offset when a hidden pane clamps scrolling", () => {
  const { controller, positions, frame } = pendingRestoration();
  const writes = vi.fn();
  Object.defineProperty(controller.scrollElement(), "scrollTop", {
    configurable: true,
    get: () => 0,
    set: writes,
  });
  for (let i = 0; i < 20; i++) frame();
  expect(writes).toHaveBeenCalledTimes(12);
  expect(positions.get("a")?.topB).toBe(240);
});

test("queued clamped restoration scroll after timeout cannot replace the desired cache", () => {
  const { controller, positions, frame } = pendingRestoration();
  const scroller = controller.scrollElement();
  let limit = 100;
  let top = 0;
  const writes = vi.fn((value: number) => {
    top = Math.min(value, limit);
  });
  Object.defineProperty(scroller, "scrollTop", {
    configurable: true,
    get: () => top,
    set: writes,
  });
  for (let i = 0; i < 11; i++) frame();
  limit = 180;
  frame();
  for (let i = 0; i < 3; i++) frame();
  expect(writes).toHaveBeenCalledTimes(12);
  expect(scroller.scrollTop).toBe(180);
  scroller.dispatchEvent(new Event("scroll"));
  expect(positions.get("a")?.topB).toBe(240);
  scroller.dispatchEvent(new Event("wheel"));
  scroller.scrollTop = 160;
  scroller.dispatchEvent(new Event("scroll"));
  expect(positions.get("a")?.topB).toBe(160);
});

const longFile = (changed: Partial<Record<number, string>>) =>
  Array.from({ length: 60 }, (_, i) => changed[i + 1] ?? `line ${i + 1}`)
    .join("\n")
    .concat("\n");

test("collapses unchanged context but never hides anchored lines", () => {
  const create = vi.spyOn(editors, "createDiffEditors");
  const input = {
    ...props,
    mode: "unified" as const,
    left: longFile({}),
    right: longFile({ 1: "first", 30: "middle", 60: "last" }),
    highlights: {
      left: [],
      right: [
        {
          id: "f2",
          kind: "finding" as const,
          startLine: 10,
          endLine: 10,
          active: false,
        },
      ],
    },
  };
  const { rerender } = render(<ReviewDiffEditors {...input} />);
  const controller = create.mock.results[0]
    .value as editors.DiffEditorsController;
  expect(create.mock.calls[0][0]).toMatchObject({
    collapseUnchanged: true,
    presentation: "github",
  });
  expect(screen.getByTestId("review-diff-editors")).not.toHaveClass(
    gitStyles.jetbrains,
  );
  expect(controller.collapsedCount()).toBe(1);
  rerender(
    <ReviewDiffEditors
      {...input}
      reveal={{ pane: "right", line: 45, token: 3 }}
    />,
  );
  expect(controller.collapsedCount()).toBe(0);
  expect(create).toHaveBeenCalledTimes(1);
});

test("expands context for discussions added later", () => {
  const create = vi.spyOn(editors, "createDiffEditors");
  const input = {
    ...props,
    mode: "unified" as const,
    left: longFile({}),
    right: longFile({ 1: "first", 60: "last" }),
  };
  const { rerender } = render(<ReviewDiffEditors {...input} />);
  const controller = create.mock.results[0]
    .value as editors.DiffEditorsController;
  expect(controller.collapsedCount()).toBe(1);
  rerender(
    <ReviewDiffEditors
      {...input}
      inlineHosts={{
        left: [],
        right: [{ id: "t1", endLine: 20, host: document.createElement("div") }],
      }}
    />,
  );
  expect(controller.collapsedCount()).toBe(0);
});

test("expand all and collapse keep the line being read and the current change", async () => {
  const create = vi.spyOn(editors, "createDiffEditors");
  render(
    <ReviewDiffEditors
      {...props}
      mode="unified"
      navigationKey="file"
      positions={new Map()}
      left={longFile({})}
      right={longFile({ 1: "first", 30: "middle", 60: "last" })}
    />,
  );
  expect(
    screen.getByLabelText("3 lines added, 3 lines removed"),
  ).toBeInTheDocument();
  screen.getByRole("button", { name: "Next change" }).click();
  await waitFor(() =>
    expect(screen.getByRole("status")).toHaveTextContent("2 / 3 changes"),
  );
  const reading = (controller: editors.DiffEditorsController, line: number) => {
    const { b } = controller.views();
    vi.spyOn(b, "lineBlockAtHeight").mockReturnValue(
      b.lineBlockAt(b.state.doc.line(line).from),
    );
  };
  const collapsed = create.mock.results[0]
    .value as editors.DiffEditorsController;
  reading(collapsed, 31);
  const scroll = vi.spyOn(EditorView, "scrollIntoView");
  screen.getByRole("button", { name: "Expand all" }).click();
  await waitFor(() => expect(create).toHaveBeenCalledTimes(2));
  expect(create.mock.calls[1][0]).toMatchObject({ collapseUnchanged: false });
  const full = create.mock.results[1].value as editors.DiffEditorsController;
  expect(full.collapsedCount()).toBe(0);
  expect(screen.getByRole("status")).toHaveTextContent("2 / 3 changes");
  expect(scroll).toHaveBeenLastCalledWith(
    full.views().b.state.doc.line(31).from,
    { y: "start", yMargin: 0 },
  );
  expect(
    screen.getByRole("button", { name: "Collapse unchanged" }),
  ).toHaveAttribute("aria-pressed", "true");
  reading(full, 45);
  screen.getByRole("button", { name: "Collapse unchanged" }).click();
  await waitFor(() => expect(create).toHaveBeenCalledTimes(3));
  const again = create.mock.results[2].value as editors.DiffEditorsController;
  expect(again.collapsedCount()).toBeGreaterThan(0);
  expect(scroll).toHaveBeenLastCalledWith(
    again.views().b.state.doc.line(31).from,
    { y: "start", yMargin: 0 },
  );
  expect(screen.getByRole("status")).toHaveTextContent("2 / 3 changes");
  reading(again, 28);
  again.scrollElement().dispatchEvent(new Event("wheel"));
  screen.getByRole("button", { name: "Expand all" }).click();
  await waitFor(() => expect(create).toHaveBeenCalledTimes(4));
  const last = create.mock.results[3].value as editors.DiffEditorsController;
  expect(scroll).toHaveBeenLastCalledWith(
    last.views().b.state.doc.line(28).from,
    { y: "start", yMargin: 0 },
  );
});

test("a reading position is not carried over to another file", async () => {
  const create = vi.spyOn(editors, "createDiffEditors");
  const reading = (controller: editors.DiffEditorsController, line: number) => {
    const { b } = controller.views();
    vi.spyOn(b, "lineBlockAtHeight").mockReturnValue(
      b.lineBlockAt(b.state.doc.line(line).from),
    );
  };
  const first = {
    ...props,
    mode: "unified" as const,
    path: "first.txt",
    left: longFile({}),
    right: longFile({ 1: "first", 30: "middle", 60: "last" }),
  };
  const { rerender } = render(<ReviewDiffEditors {...first} />);
  reading(create.mock.results[0].value as editors.DiffEditorsController, 31);
  screen.getByRole("button", { name: "Expand all" }).click();
  await waitFor(() => expect(create).toHaveBeenCalledTimes(2));
  rerender(
    <ReviewDiffEditors
      {...first}
      path="second.txt"
      right={longFile({ 1: "other", 40: "changed", 60: "end" })}
    />,
  );
  await waitFor(() => expect(create).toHaveBeenCalledTimes(3));
  const second = create.mock.results[2].value as editors.DiffEditorsController;
  reading(second, 12);
  const scroll = vi.spyOn(EditorView, "scrollIntoView");
  screen.getByRole("button", { name: "Collapse unchanged" }).click();
  await waitFor(() => expect(create).toHaveBeenCalledTimes(4));
  const collapsed = create.mock.results[3]
    .value as editors.DiffEditorsController;
  expect(scroll).toHaveBeenLastCalledWith(
    collapsed.views().b.state.doc.line(12).from,
    { y: "start", yMargin: 0 },
  );
});

test("expand all keeps a long deleted block where it was being read", async () => {
  const buildEditors = editors.createDiffEditors;
  const create = vi.spyOn(editors, "createDiffEditors");
  const removed = Object.fromEntries(
    Array.from({ length: 12 }, (_, i) => [i + 20, null]),
  );
  const shorter = Array.from({ length: 60 }, (_, i) => i + 1)
    .filter((n) => !(n in removed))
    .map((n) => (n === 1 ? "first" : `line ${n}`))
    .join("\n")
    .concat("\n");
  render(
    <ReviewDiffEditors
      {...props}
      mode="unified"
      left={longFile({})}
      right={shorter}
    />,
  );
  const collapsed = create.mock.results[0]
    .value as editors.DiffEditorsController;
  const { b } = collapsed.views();
  const after = b.state.doc.line(20).from;
  const block = b.lineBlockAt(after);
  if (!Array.isArray(block.type))
    throw new Error("Expected the deleted lines above line 20");
  const text = (block.type as readonly (typeof block)[]).find(
    (part) => part.type === BlockType.Text,
  );
  if (!text) throw new Error("Expected the line text after the deletion");
  expect(text.top).toBeGreaterThan(block.top);
  const top = Math.max(
    0,
    collapsed.scrollElement().getBoundingClientRect().top - b.documentTop,
  );
  vi.spyOn(b, "lineBlockAtHeight").mockReturnValue({
    ...block,
    top: top - 25,
    height: 200,
  } as typeof block);
  create.mockImplementationOnce((config) => {
    const controller = buildEditors(config);
    const view = controller.views().b;
    const measure = view.lineBlockAt.bind(view);
    const target = view.state.doc.line(20).from;
    let reads = 0;
    vi.spyOn(view, "lineBlockAt").mockImplementation((pos) => {
      const real = measure(pos);
      if (pos !== target) return real;
      return Object.assign(
        Object.create(Object.getPrototypeOf(real) as object) as typeof real,
        real,
        { top: ++reads > 2 ? 450 : 400 },
      );
    });
    return controller;
  });
  screen.getByRole("button", { name: "Expand all" }).click();
  await waitFor(() => expect(create).toHaveBeenCalledTimes(2));
  const full = create.mock.results[1].value as editors.DiffEditorsController;
  const view = full.views().b;
  const scroller = full.scrollElement();
  const base = view.documentTop - scroller.getBoundingClientRect().top;
  await waitFor(() =>
    expect(scroller.scrollTop).toBe(Math.round(base + 450 + 25)),
  );
});

test("a pending reading position is dropped when the file changes with the toggle", async () => {
  const create = vi.spyOn(editors, "createDiffEditors");
  const first = {
    ...props,
    mode: "unified" as const,
    path: "first.txt",
    left: longFile({}),
    right: longFile({ 1: "first", 30: "middle", 60: "last" }),
  };
  function Harness() {
    const [other, setOther] = useState(false);
    return (
      <>
        <button
          type="button"
          onClick={() => {
            screen.getByRole("button", { name: "Expand all" }).click();
            setOther(true);
          }}
        >
          Expand and switch
        </button>
        <ReviewDiffEditors
          {...first}
          path={other ? "second.txt" : first.path}
          right={other ? longFile({ 1: "other", 40: "changed" }) : first.right}
        />
      </>
    );
  }
  render(<Harness />);
  const collapsed = create.mock.results[0]
    .value as editors.DiffEditorsController;
  const { b } = collapsed.views();
  vi.spyOn(b, "lineBlockAtHeight").mockReturnValue(
    b.lineBlockAt(b.state.doc.line(31).from),
  );
  const scroll = vi.spyOn(EditorView, "scrollIntoView");
  act(() => screen.getByRole("button", { name: "Expand and switch" }).click());
  await waitFor(() => expect(create).toHaveBeenCalledTimes(2));
  expect(scroll).not.toHaveBeenCalledWith(
    expect.anything(),
    expect.objectContaining({ y: "start" }),
  );
});

test("a reveal that arrives with an expand all rebuild still wins", async () => {
  const create = vi.spyOn(editors, "createDiffEditors");
  const input = {
    ...props,
    mode: "unified" as const,
    left: longFile({}),
    right: longFile({ 1: "first", 30: "middle", 60: "last" }),
  };
  function Harness() {
    const [reveal, setReveal] = useState<RevealRequest | null>(null);
    return (
      <>
        <button
          type="button"
          onClick={() => {
            setReveal({ pane: "right", line: 50, token: 9 });
            screen.getByRole("button", { name: "Expand all" }).click();
          }}
        >
          Reveal and expand
        </button>
        <ReviewDiffEditors {...input} reveal={reveal} />
      </>
    );
  }
  render(<Harness />);
  const scroll = vi.spyOn(EditorView, "scrollIntoView");
  act(() => screen.getByRole("button", { name: "Reveal and expand" }).click());
  await waitFor(() => expect(create).toHaveBeenCalledTimes(2));
  const full = create.mock.results[1].value as editors.DiffEditorsController;
  const target = full.views().b.state.doc.line(50).from;
  expect(scroll).toHaveBeenCalledWith(target, { y: "center" });
  expect(scroll).not.toHaveBeenCalledWith(
    expect.anything(),
    expect.objectContaining({ y: "start" }),
  );
});

const sizedFile = (length: number, changed: Partial<Record<number, string>>) =>
  Array.from({ length }, (_, i) => changed[i + 1] ?? `line ${i + 1}`)
    .join("\n")
    .concat("\n");

test("a long anchored range keeps every region it covers expanded", () => {
  const create = vi.spyOn(editors, "createDiffEditors");
  render(
    <ReviewDiffEditors
      {...props}
      mode="unified"
      left={sizedFile(2600, {})}
      right={sizedFile(2600, {
        1: "first",
        1100: "second",
        2200: "third",
        2600: "fourth",
      })}
      highlights={{
        left: [],
        right: [
          {
            id: "wide",
            kind: "finding",
            startLine: 10,
            endLine: 2350,
            active: false,
          },
        ],
      }}
    />,
  );
  const controller = create.mock.results[0]
    .value as editors.DiffEditorsController;
  expect(controller.collapsedCount()).toBe(0);
});

test("unified view keeps old-side anchors in unchanged context expanded", () => {
  const create = vi.spyOn(editors, "createDiffEditors");
  render(
    <ReviewDiffEditors
      {...props}
      mode="unified"
      left={longFile({})}
      right={longFile({ 1: "first", 60: "last" })}
      highlights={{
        left: [
          {
            id: "old",
            kind: "finding",
            startLine: 30,
            endLine: 30,
            active: false,
          },
        ],
        right: [],
      }}
    />,
  );
  const controller = create.mock.results[0]
    .value as editors.DiffEditorsController;
  expect(controller.collapsedCount()).toBe(0);
});

test("counts a new file without a final newline as added lines only", () => {
  render(<ReviewDiffEditors {...props} mode="unified" left="" right="only" />);
  expect(
    screen.getByLabelText("1 line added, 0 lines removed"),
  ).toBeInTheDocument();
});
