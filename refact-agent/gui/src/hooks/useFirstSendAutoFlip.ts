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

  const prevUserCountRef = useRef(0);

  useEffect(() => {
    if (
      prevUserCountRef.current === 0 &&
      userCount === 1 &&
      autoEnabled &&
      !userTouched &&
      chatId
    ) {
      dispatch(setAutoEnrichmentEnabled({ chatId, value: false }));
    }

    prevUserCountRef.current = userCount;
  }, [userCount, autoEnabled, userTouched, chatId, dispatch]);
}
