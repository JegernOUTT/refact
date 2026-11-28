import { createSelector } from "@reduxjs/toolkit";
import { shallowEqual } from "react-redux";
import { selectMessagesById, useThreadId } from "../features/Chat/Thread";
import {
  getTotalTokenMeteringForMessages,
  getTotalUsdMeteringForMessages,
} from "../utils/getMetering";
import { useAppSelector } from "./useAppSelector";

const selectTokenMetering = createSelector(
  [selectMessagesById],
  getTotalTokenMeteringForMessages,
);
const selectUsdMetering = createSelector(
  [selectMessagesById],
  getTotalUsdMeteringForMessages,
);

export const useTotalTokenMeteringForChat = () => {
  const chatId = useThreadId();
  return useAppSelector(
    (state) => selectTokenMetering(state, chatId),
    shallowEqual,
  );
};

export const useTotalUsdForChat = () => {
  const chatId = useThreadId();
  return useAppSelector(
    (state) => selectUsdMetering(state, chatId),
    shallowEqual,
  );
};
