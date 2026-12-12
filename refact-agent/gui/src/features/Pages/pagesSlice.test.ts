import { describe, expect, it } from "vitest";
import { openScheduler, pagesSlice, pop, push } from "./pagesSlice";

describe("pagesSlice", () => {
  it("opens Users without identity data and returns to the previous task", () => {
    const task = { name: "task workspace", taskId: "task-1" } as const;
    const stack = pagesSlice.reducer([task], push({ name: "users" }));
    expect(stack).toEqual([task, { name: "users" }]);
    expect(pagesSlice.reducer(stack, pop())).toEqual([task]);
  });

  it("opens scheduler with task deep-link payload", () => {
    const state = pagesSlice.reducer(
      undefined,
      openScheduler({ taskId: "task-1" }),
    );

    expect(state.at(-1)).toEqual({ name: "scheduler", taskId: "task-1" });
  });

  it("opens scheduler without task deep-link payload", () => {
    const state = pagesSlice.reducer(undefined, openScheduler(undefined));

    expect(state.at(-1)).toEqual({ name: "scheduler" });
  });

  it("registers code intelligence page entries", () => {
    const state = pagesSlice.reducer(undefined, push({ name: "code intel" }));

    expect(state.at(-1)).toEqual({ name: "code intel" });
  });

  it("registers performance page entries", () => {
    const state = pagesSlice.reducer(undefined, push({ name: "performance" }));

    expect(state.at(-1)).toEqual({ name: "performance" });
  });
});
