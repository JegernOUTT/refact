import { useAppSelector } from "../../hooks/useAppSelector";
import { selectModelById } from "../../features/Chat/Thread/selectors";
import { chatActivityIdentity } from "../../services/refact/trajectories";
import { selectIsCompanionChat, useThreadId } from "../../features/Chat/Thread";

export function useImageAttachmentScope() {
  const chatId = useThreadId();
  const identity = useAppSelector(chatActivityIdentity);
  const companion = useAppSelector((state) =>
    selectIsCompanionChat(state, chatId),
  );
  const allowed = !companion;
  const model = useAppSelector((state) => selectModelById(state, chatId));
  const key = JSON.stringify([chatId, identity, allowed, model]);
  return { chatId, key, allowed, companion };
}
