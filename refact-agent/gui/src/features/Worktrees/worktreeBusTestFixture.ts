import { createElement, useLayoutEffect, type PropsWithChildren } from "react";
import { onTestFinished } from "vitest";
import { useStore } from "react-redux";
import type { AppStore } from "../../app/store";
import {
  startEventBus,
  stopEventBus,
} from "../../services/refact/eventBus/store";
import type {
  WorkspaceWorktreesSnapshot,
  WorktreeInventory,
  WorktreeListResponse,
} from "../../services/refact/worktrees";
import { server } from "../../utils/mockServer";
import { render } from "../../utils/test-utils";
import { workspaceBusFixture } from "../Workspace/FilesPanel/workspaceBusFixture";

export function renderOnWorktreeBus(
  ...[ui, options]: Parameters<typeof render>
) {
  function BusLifetime({ children }: PropsWithChildren) {
    const store = useStore.withTypes<AppStore>()();
    useLayoutEffect(
      () => () => {
        store.dispatch(stopEventBus());
      },
      [store],
    );
    return children;
  }
  const view = render(createElement(BusLifetime, null, ui), options);
  view.store.dispatch(startEventBus());
  return {
    ...view,
    rerender: (next: typeof ui) =>
      view.rerender(createElement(BusLifetime, null, next)),
  };
}

export function installWorktreeBus(
  ...args: Parameters<typeof workspaceBusFixture>
) {
  const bus = workspaceBusFixture(...args);
  server.use(...bus.handlers);
  onTestFinished(() => bus.close());
  return bus;
}

export function inventorySnapshot(
  list: WorktreeListResponse,
  worktrees: WorktreeInventory["worktrees"] = [],
): WorkspaceWorktreesSnapshot {
  return {
    list,
    summary: {
      project_hash: list.project_hash,
      source_workspace_root: list.source_workspace_root,
      generated_at: "2026-04-30T00:00:00Z",
      summary: {
        total_registered: list.worktrees.length,
        total_discovered: 0,
        total: worktrees.length,
        clean: worktrees.filter(({ status }) => !status.dirty).length,
        dirty: worktrees.filter(({ status }) => status.dirty).length,
        unknown: 0,
        stale: 0,
        conflicted: 0,
        shared: 0,
        abandoned_clean: 0,
        changed_files: 0,
        additions: 0,
        deletions: 0,
        missing_registry_paths: 0,
        unregistered_cache_dirs: 0,
        merged_branches: 0,
      },
      worktrees,
      cleanup_candidates: [],
    },
  };
}
