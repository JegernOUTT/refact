import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { useStore } from "react-redux";
import type { AppStore } from "../../../app/store";
import { useAppSelector } from "../../../hooks";
import { browserShellErrorMessage } from "../../../services/refact/browserShellApi";
import {
  findApi,
  type FindRequest,
} from "../../../services/refact/browserShell/find";
import { findResultReceived, selectShellFind } from "./browserShellSlice";
import type { ShellTabProps } from "./types";

export const MAX_FIND_QUERY_LENGTH = 1000;
const FIND_DEBOUNCE_MS = 120;
let issuedSequence = 0;
const useAppStore = useStore.withTypes<AppStore>();

type QueryOptions = { query: string; match_case: boolean; whole_word: boolean };
const emptyQuery: QueryOptions = {
  query: "",
  match_case: false,
  whole_word: false,
};

type Pending = {
  queue: Promise<void>;
  timer?: ReturnType<typeof setTimeout>;
  flush?: () => void;
  latest: number;
  open: boolean;
  disposed: boolean;
  needsClear: boolean;
};

function isDisposed(work: Pending) {
  return work.disposed;
}

function nextSequence(store: AppStore, runtimeId: string, tabId: string) {
  const previous =
    selectShellFind(store.getState(), runtimeId, tabId)?.find_seq ?? 0;
  issuedSequence = Math.max(previous, issuedSequence) + 1;
  return issuedSequence;
}

export function useFind({ runtimeId, tabId }: ShellTabProps, open: boolean) {
  const store = useAppStore();
  const [options, setOptions] = useState(emptyQuery);
  const [latest, setLatest] = useState(0);
  const [error, setError] = useState<string>();
  const pending = useRef<Pending>({
    queue: Promise.resolve(),
    latest: 0,
    open: false,
    disposed: false,
    needsClear: false,
  });
  const result = useAppSelector((state) =>
    selectShellFind(state, runtimeId, tabId),
  );

  useLayoutEffect(() => {
    pending.current.open = open;
  }, [open]);

  useEffect(() => {
    const work = pending.current;
    work.disposed = false;
    return () => {
      work.disposed = true;
      clearTimeout(work.timer);
      work.flush = undefined;
      if (!runtimeId || (!work.open && !work.needsClear)) return;

      const body: FindRequest = {
        runtime_id: runtimeId,
        tab_id: tabId,
        ...emptyQuery,
        action: "clear",
        find_seq: nextSequence(store, runtimeId, tabId),
      };
      void work.queue.then(() => {
        void store.dispatch(
          findApi.endpoints.findInPage.initiate(body, { track: false }),
        );
      });
    };
  }, [runtimeId, store, tabId]);

  function send(
    action: FindRequest["action"],
    next: QueryOptions,
    debounce = false,
  ) {
    if (!runtimeId) return;
    const work = pending.current;
    const find_seq = nextSequence(store, runtimeId, tabId);
    work.latest = find_seq;
    setLatest(find_seq);
    setError(undefined);
    clearTimeout(work.timer);
    work.flush = undefined;
    const enqueue = () => {
      work.flush = undefined;
      work.queue = work.queue.then(async () => {
        if (work.disposed) return;
        if (action !== "clear") work.needsClear = true;
        const body = {
          runtime_id: runtimeId,
          tab_id: tabId,
          ...next,
          action,
          find_seq,
        };
        try {
          const reply = await store
            .dispatch(
              findApi.endpoints.findInPage.initiate(body, { track: false }),
            )
            .unwrap();
          if (action === "clear") work.needsClear = false;
          if (isDisposed(work)) return;
          const live = selectShellFind(store.getState(), runtimeId, tabId);
          if (
            reply.find_seq === find_seq &&
            find_seq === work.latest &&
            (!live || live.find_seq < find_seq)
          ) {
            store.dispatch(
              findResultReceived({
                ...reply,
                runtime_id: runtimeId,
                tab_id: tabId,
              }),
            );
          }
        } catch (cause) {
          if (!isDisposed(work) && find_seq === work.latest)
            setError(browserShellErrorMessage(cause));
        }
      });
    };
    if (debounce) {
      work.flush = enqueue;
      work.timer = setTimeout(enqueue, FIND_DEBOUNCE_MS);
    } else enqueue();
  }

  function update(patch: Partial<QueryOptions>, debounce = false) {
    const next = { ...options, ...patch };
    setOptions(next);
    if (next.query) send("find", next, debounce);
    else send("clear", next);
  }

  function cycle(action: "next" | "prev") {
    if (!options.query) return false;
    pending.current.flush?.();
    send(action, options);
    return true;
  }

  return {
    options,
    counts: result?.find_seq === latest ? result : undefined,
    error,
    update,
    cycle,
    clear: () => {
      const next = { ...options, query: "" };
      setOptions(next);
      send("clear", next);
    },
  };
}
