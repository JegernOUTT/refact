import { useAppSelector } from "../../hooks";
import { selectContextRebuildMessageById } from "../../features/Chat/Thread/selectors";
import { TrajectoryButton } from "../Trajectory/TrajectoryButton";

export function ContextRebuildBanner({ chatId }: { chatId: string }) {
  const message = useAppSelector((state) =>
    selectContextRebuildMessageById(state, chatId),
  );
  if (!message) return null;
  return (
    <div role="alert">
      <p>{message} Original messages remain available below.</p>
      <TrajectoryButton
        label="Rebuild context"
        initialTab="llm-compress"
        chatId={chatId}
      />
    </div>
  );
}
