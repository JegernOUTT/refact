import { useEffect, useRef } from "react";
import { useAppDispatch, useAppSelector } from "./index";
import {
  selectUserMessageCountById,
  selectAutoEnrichmentEnabledById,
  selectMemoryEnrichmentUserTouchedById,
  setAutoEnrichmentEnabled,
  useThreadId,
} from "../features/Chat/Thread";

export function useFirstSendAutoFlip() {
  const dispatch = useAppDispatch();
  const chatId = useThreadId();
  const userCount = useAppSelector((state) =>
    selectUserMessageCountById(state, chatId),
  );
  const autoEnabled = useAppSelector((state) =>
    selectAutoEnrichmentEnabledById(state, chatId),
  );
  const userTouched = useAppSelector((state) =>
    selectMemoryEnrichmentUserTouchedById(state, chatId),
  );

  const draft = useAppSelector(
    (state) => state.chat.threads[chatId]?.draft_settings,
  );
  const prev = useRef({ chatId, userCount: 0 });

  useEffect(() => {
    if (
      !draft &&
      (prev.current.chatId !== chatId || prev.current.userCount === 0) &&
      userCount === 1 &&
      autoEnabled &&
      !userTouched &&
      chatId
    ) {
      dispatch(setAutoEnrichmentEnabled({ chatId, value: false }));
    }

    if (!draft) prev.current = { chatId, userCount };
  }, [userCount, autoEnabled, userTouched, chatId, draft, dispatch]);
}
