import { nanoid } from "@reduxjs/toolkit";
import type { AppStore, RootState } from "../../app/store";
import { getEventBusAccount } from "../../services/refact/eventBus/account";
import { selectBusAccessDenied } from "../../services/refact/eventBus/store";
import {
  markSharedWorkspaceMigrationComplete,
  sharedWorkspaceCacheState,
} from "../../utils/chatUiPersistence";
import { isRestoringAppWorkspace } from "../Apps/appWorkspacePersistence";
import { revokePendingSubmissionAuthority } from "../Chat/PendingSubmission/state";
import { newOrdinaryChat } from "../Chat/Thread/actions";
import { resolveProjectRoot } from "../Chat/currentProject";
import { push } from "../Pages/pagesSlice";
import {
  DEFAULT_WORKSPACE_ID,
  DEFAULT_WORKSPACE_NAME,
  selectActiveWorkspaceId,
  selectNamedWorkspaces,
  switchWorkspace,
} from "./namedWorkspaces";
import {
  isLocalWorkspaceFile,
  portableWorkspace,
  receiveCatalog,
  surfaces,
  type SavedWorkspace,
  type SharedWorkspace,
} from "./sharedLayout";
import { WorkspaceRequestError, type WorkspaceApi } from "./sharedWorkspaceApi";
import {
  dismissClosedResource,
  resourceInterest,
  workspaceSyncChanged,
  type ClosedResource,
} from "./sharedWorkspaceStatus";
import { selectFocusedWorkspaceSurfaceKey } from "./workspaceSlice";
import { workspaceRecovery, type PendingEdit } from "./workspaceRecovery";

const SETTLE_MS = 250;
const INITIAL_RETRY_MS = 2000;
const MAX_RETRY_MS = 60000;

type SyncFailure = "load" | "save" | "denied";

function transient(error: unknown) {
  if (error instanceof WorkspaceRequestError)
    return [408, 429, 500, 502, 503, 504].includes(error.status);
  return (
    error instanceof TypeError ||
    (error instanceof DOMException && error.name === "AbortError")
  );
}

function signature({ name, layout }: SharedWorkspace) {
  return JSON.stringify([
    name,
    layout.activeTabId,
    layout.tabs.map((key) => [key, layout.groups[key]?.root]),
  ]);
}

function matches(a?: SharedWorkspace | null, b?: SharedWorkspace | null) {
  return a && b ? signature(a) === signature(b) : !a && !b;
}

function sameRecord(a?: SavedWorkspace | null, b?: SavedWorkspace | null) {
  return (
    a?.revision === b?.revision &&
    a?.projection === b?.projection &&
    matches(a, b)
  );
}

function visibleEdit(edit: PendingEdit, saved?: SavedWorkspace) {
  if (edit.blocked === "denied") return false;
  if (!edit.base) return !saved;
  if (!saved) return false;
  if (!edit.blocked || !edit.local) return true;
  const allowed = surfaces(saved.layout);
  return [...surfaces(edit.local.layout)].every((key) => allowed.has(key));
}

function rejection(error: unknown) {
  if (!(error instanceof WorkspaceRequestError)) return;
  if (error.status === 409) return "conflict" as const;
  if ([400, 401, 403, 404, 413, 422].includes(error.status))
    return "denied" as const;
}

function closedSelection(
  state: RootState,
  withdrawn: readonly (SharedWorkspace | null)[],
): ClosedResource | undefined {
  if (selectActiveWorkspaceId(state) !== DEFAULT_WORKSPACE_ID) return;
  const key = selectFocusedWorkspaceSurfaceKey(state);
  if (!key || !withdrawn.some((item) => item && surfaces(item.layout).has(key)))
    return;
  const page = state.pages.at(-1);
  if (
    page?.name !== "chat" &&
    !(page?.name === "task workspace" && key === `task:${page.taskId}`)
  )
    return;
  const kind = key.startsWith("chat:")
    ? "chat"
    : key.startsWith("task:")
      ? "task"
      : undefined;
  if (!kind) return;
  const id = key.slice(kind.length + 1);
  const denied = selectBusAccessDenied(state, resourceInterest({ kind, id }));
  return { kind, id, denied };
}

export function createWorkspaceSync(
  store: AppStore,
  api: WorkspaceApi,
  current: () => boolean,
  scope = window.location.pathname,
) {
  const { dispatch } = store;
  const getState = () => store.getState();
  const project = getState().current_project;
  const root = resolveProjectRoot(project.projectRoot, project.workspaceRoots);
  const locals = (previous?: ReadonlyMap<string, SharedWorkspace>) =>
    new Map(
      selectNamedWorkspaces(getState()).map((entry) => [
        entry.id,
        portableWorkspace(entry, root, previous?.get(entry.id)?.layout),
      ]),
    );
  let confirmed = new Map<string, SavedWorkspace>();
  let observed = locals();
  let lastState = getState().workspace;
  let started = false;
  let stopped = false;
  let applying = false;
  let etag: string | undefined;
  let unavailable = false;
  const cache = sharedWorkspaceCacheState();
  const { edits, detached, persist } = workspaceRecovery(scope);
  for (const edit of [...edits.values(), ...detached]) {
    if (
      !edit.local ||
      ![...surfaces(edit.local.layout)].some((key) =>
        isLocalWorkspaceFile(key, root),
      )
    )
      continue;
    edit.local = portableWorkspace(edit.local, root, edit.base?.layout);
    if (!matches(edit.local, edit.base)) continue;
    if (edits.get(edit.local.id) === edit) edits.delete(edit.local.id);
    else detached.delete(edit);
  }
  let emptyDefault: PendingEdit | undefined;
  let discard: PendingEdit | undefined;
  let failure: SyncFailure | undefined;
  let failedWriteId: string | undefined;
  let retryAt = 0;
  let retryDelay = INITIAL_RETRY_MS;
  let timer: number | undefined;
  let running: Promise<void> | undefined;
  const alive = () => !stopped && current() && getState().workspaceSync.enabled;
  const blocked = () =>
    [...detached, ...edits.values()].find((edit) => edit.blocked);

  function fail(issue: SyncFailure, error: unknown) {
    failure = issue;
    retryAt = transient(error) ? performance.now() + retryDelay : Infinity;
    retryDelay = Math.min(retryDelay * 2, MAX_RETRY_MS);
  }

  function detach(id: string, edit: PendingEdit) {
    edits.delete(id);
    detached.add(edit);
  }

  function status() {
    if (failedWriteId && !edits.has(failedWriteId)) failedWriteId = undefined;
    const rejected = blocked();
    const issue =
      failure ?? rejected?.blocked ?? (failedWriteId ? "save" : undefined);
    const canSaveCopy = !!(started && !failure && rejected?.local);
    const volatile = !persist(emptyDefault);
    const savedIds = [...confirmed.keys()].filter((id) => observed.has(id));
    const before = getState().workspaceSync;
    if (
      before.enabled &&
      before.ready === started &&
      before.issue === issue &&
      !!before.canSaveCopy === canSaveCopy &&
      !!before.volatile === volatile &&
      !!before.defaultUnavailable === unavailable &&
      before.savedIds.length === savedIds.length &&
      savedIds.every((id, i) => before.savedIds[i] === id)
    )
      return;
    dispatch(
      workspaceSyncChanged({
        enabled: true,
        savedIds,
        issue,
        ready: started,
        canSaveCopy,
        volatile,
        defaultUnavailable: unavailable || undefined,
        closedResource: started ? before.closedResource : undefined,
      }),
    );
  }

  function changed() {
    const state = getState().workspace;
    if (applying || lastState === state || !alive() || !started) return;
    lastState = state;
    const next = locals(observed);
    if (isRestoringAppWorkspace(store)) {
      observed = next;
      return;
    }
    let edited = false;
    for (const id of new Set([...next.keys(), ...observed.keys()])) {
      if (id === DEFAULT_WORKSPACE_ID && unavailable) continue;
      const local = next.get(id) ?? null;
      if (matches(observed.get(id), local)) continue;
      const prior = edits.get(id);
      const base = confirmed.get(id) ?? null;
      edits.set(id, prior ? { ...prior, local } : { base, local });
      edited = true;
    }
    observed = next;
    if (!edited) return;
    status();
    window.clearTimeout(timer);
    timer = window.setTimeout(() => void flush(), SETTLE_MS);
  }

  function install(
    records: SharedWorkspace[],
    keep: ReadonlySet<string>,
    previous = confirmed,
    withdrawn?: readonly (SharedWorkspace | null)[],
    live = false,
  ) {
    applying = true;
    try {
      const before = getState();
      const received = receiveCatalog(
        before,
        records,
        keep,
        root,
        previous,
        live,
      );
      if (started && getEventBusAccount()?.role === "user") {
        const closed = before.workspaceSync.closedResource;
        const saved = confirmed.get(DEFAULT_WORKSPACE_ID);
        if (withdrawn) {
          received.payload.closedResource = closedSelection(before, withdrawn);
          received.payload.clearRemovedChats = true;
          for (const id of received.payload.removed)
            revokePendingSubmissionAuthority(store, id);
        } else if (
          closed &&
          !(saved && surfaces(saved.layout).has(`${closed.kind}:${closed.id}`))
        ) {
          received.payload.closedResource = closed;
        }
      }
      dispatch(received);
      const state = getState();
      if (
        started &&
        !state.workspaceSync.closedResource &&
        !state.workspace.tabs.length &&
        state.pages.at(-1)?.name === "chat"
      )
        dispatch(newOrdinaryChat());
      lastState = getState().workspace;
      observed = locals(
        new Map([
          ...observed,
          ...records.map((record) => [record.id, record] as const),
        ]),
      );
    } finally {
      applying = false;
    }
  }

  async function read() {
    const result = await api.list(
      discard !== undefined || failure !== undefined ? undefined : etag,
    );
    if (!alive() || !result) return;
    etag = result.etag;
    reconcile(result.workspaces, result.defaultUnavailable === true);
  }

  function reconcile(workspaces: SavedWorkspace[], restricted: boolean) {
    const remote = new Map(workspaces.map((item) => [item.id, item]));
    const first = !started;
    const keep = new Set(
      workspaces
        .filter((item) => sameRecord(confirmed.get(item.id), item))
        .map((item) => item.id),
    );
    const wasLocal = first
      ? cache.localDefault || !cache.imported
      : unavailable;
    const changed =
      first ||
      !!failure ||
      !!discard ||
      restricted !== unavailable ||
      keep.size !== confirmed.size ||
      keep.size !== remote.size;
    failure = undefined;
    if (!changed && !edits.size) return;
    unavailable = restricted;
    if (unavailable && wasLocal) keep.add(DEFAULT_WORKSPACE_ID);
    for (const [id, local] of observed) {
      if (remote.has(id) || edits.has(id)) continue;
      const initializeEmpty =
        first && id === DEFAULT_WORKSPACE_ID && !local.layout.tabs.length;
      const canImport =
        id === DEFAULT_WORKSPACE_ID
          ? !unavailable && (wasLocal || initializeEmpty)
          : first && !cache.imported;
      if (!canImport) continue;
      const edit = { base: null, local };
      if (initializeEmpty) emptyDefault = edit;
      edits.set(id, edit);
    }
    if (discard) detached.delete(discard);
    const display = new Map<string, SharedWorkspace>(remote);
    for (const [id, edit] of edits) {
      const saved = remote.get(id);
      const { local, base } = edit;
      keep.delete(id);
      if (
        edit === discard ||
        (edit === emptyDefault && saved !== undefined) ||
        matches(local, saved)
      ) {
        edits.delete(id);
        continue;
      }
      if (id === DEFAULT_WORKSPACE_ID && unavailable) edit.blocked = "denied";
      else if (!sameRecord(base, saved)) edit.blocked ??= "conflict";
      if (!visibleEdit(edit, saved)) {
        detach(id, edit);
        continue;
      }
      if (local) display.set(id, local);
      else display.delete(id);
      if (matches(observed.get(id), local)) keep.add(id);
    }
    if (!unavailable && !display.has(DEFAULT_WORKSPACE_ID))
      display.set(DEFAULT_WORKSPACE_ID, {
        id: DEFAULT_WORKSPACE_ID,
        name: DEFAULT_WORKSPACE_NAME,
        layout: { tabs: [], activeTabId: null, groups: {} },
      });
    discard = undefined;
    const previous = confirmed;
    const withdrawn =
      restricted && !first ? previous.get(DEFAULT_WORKSPACE_ID) : undefined;
    confirmed = remote;
    started = true;
    install(
      [...display.values()],
      keep,
      previous,
      withdrawn ? [withdrawn] : undefined,
      !first,
    );
    status();
    if (!cache.imported || cache.localDefault !== unavailable) {
      markSharedWorkspaceMigrationComplete(unavailable);
      cache.imported = true;
      cache.localDefault = unavailable;
    }
  }

  function rejectWrite(
    id: string,
    error: unknown,
    attempted: PendingEdit,
    copy = false,
  ) {
    const hidden = copy && detached.has(attempted);
    const edit = hidden ? attempted : edits.get(id);
    const reason = rejection(error);
    if (!edit || !reason) {
      if (!copy) failedWriteId = id;
      fail("save", error);
    } else {
      edit.blocked = reason;
      if (reason === "denied" && !hidden) {
        detach(id, edit);
        confirmed.delete(id);
        if (id === DEFAULT_WORKSPACE_ID) unavailable = true;
        const keep = new Set(observed.keys());
        keep.delete(id);
        const withdrawn =
          !copy &&
          id === DEFAULT_WORKSPACE_ID &&
          error instanceof WorkspaceRequestError &&
          error.status === 403
            ? [attempted.base, attempted.local]
            : undefined;
        install([], keep, confirmed, withdrawn);
      }
    }
    status();
    return failure === undefined;
  }

  async function write() {
    while (alive() && !failure) {
      const next = [...edits].find(([, edit]) => !edit.blocked);
      if (!next) return;
      const [id, edit] = next;
      const { base, local } = edit;
      if (matches(base, local)) {
        edits.delete(id);
        status();
        continue;
      }
      etag = undefined;
      let saved: SavedWorkspace | null = null;
      try {
        if (local)
          saved = await api.save(local, base?.revision ?? 0, base?.projection);
        else if (base) await api.remove(id, base.revision, base.projection);
      } catch (error) {
        if (!alive()) return;
        if (!rejectWrite(id, error, edit)) return;
        await read();
        continue;
      }
      if (!alive()) return;
      if (saved) confirmed.set(id, saved);
      else confirmed.delete(id);
      const latest = edits.get(id);
      if (!latest || matches(latest.local, local)) edits.delete(id);
      else latest.base = saved;
      status();
    }
  }

  async function copy(edit: PendingEdit) {
    if (!edit.local || !edit.blocked || !alive()) return;
    const { local } = edit;
    const taken = new Set(
      [...confirmed.values(), ...observed.values()].map((item) =>
        item.name.toLowerCase(),
      ),
    );
    const prefix = local.name.slice(0, 48).trimEnd();
    let name = `${prefix} (copy)`;
    for (let index = 2; taken.has(name.toLowerCase()); index++)
      name = `${prefix} (copy ${index})`;
    etag = undefined;
    let saved: SavedWorkspace;
    try {
      saved = await api.save({ ...local, id: nanoid(), name }, 0);
    } catch (error) {
      if (alive()) rejectWrite(local.id, error, edit, true);
      return;
    }
    if (!alive()) return;
    discard = edit;
    reconcile([...confirmed.values(), saved], unavailable);
  }

  async function perform(refresh: boolean, saveAs?: PendingEdit) {
    try {
      if (saveAs) {
        await copy(saveAs);
        if (!alive() || failure) return;
      }
      if (refresh || !started) await read();
      if (alive()) await write();
    } catch (error) {
      if (!alive()) return;
      if (rejection(error) === "denied") {
        confirmed.clear();
        etag = undefined;
        unavailable = true;
        started = false;
        fail("denied", error);
        status();
        install([], new Set());
        return;
      }
      fail("load", error);
      status();
    }
  }

  function flush(refresh = false, saveAs?: PendingEdit): Promise<void> {
    if (!alive() || (failure && !refresh)) return Promise.resolve();
    if (running) return running;
    window.clearTimeout(timer);
    running = perform(refresh, saveAs).finally(() => {
      running = undefined;
      if (!failure) retryDelay = INITIAL_RETRY_MS;
    });
    return running;
  }
  status();
  const stopWatching = store.subscribe(changed);
  return {
    refresh: () =>
      failure && performance.now() < retryAt ? Promise.resolve() : flush(true),
    save: () => flush(),
    async recover(drop: boolean) {
      const edit = blocked();
      if (running) await running;
      if (!alive()) return;
      if (drop && !failure) discard = edit;
      await flush(true);
    },
    async saveCopy() {
      const edit = blocked();
      if (running) await running;
      if (
        !edit?.local ||
        edit !== blocked() ||
        failure !== undefined ||
        !started
      )
        return;
      await flush(true, edit);
    },
    async open(id: string, cancelled: () => boolean) {
      if (id === DEFAULT_WORKSPACE_ID) return false;
      if (running) await running;
      if (cancelled() || !alive()) return false;
      await flush(true);
      if (
        !alive() ||
        cancelled() ||
        failure === "load" ||
        !confirmed.has(id) ||
        !observed.has(id)
      )
        return false;
      dispatch(switchWorkspace(id));
      if (selectActiveWorkspaceId(getState()) !== id) return false;
      if (getState().pages.at(-1)?.name !== "chat")
        dispatch(push({ name: "chat" }));
      return true;
    },
    stop() {
      stopped = true;
      window.clearTimeout(timer);
      stopWatching();
      if (getState().workspaceSync.closedResource)
        dispatch(dismissClosedResource());
    },
  };
}
