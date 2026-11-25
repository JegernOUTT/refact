import { useEffect, useRef, useState } from "react";
import { Flex, Text } from "@radix-ui/themes";
import { Button, Dialog } from "../../components/ui";
import { useAppSelector } from "../../hooks";
import { selectConfig } from "../Config/configSlice";
import {
  boardOwnerRequests,
  OwnerRecoveryError,
  type BoardOwnerStatus,
  type OwnerRecoveryIdentity,
  type TaskBoard,
  type TrajectoryInfo,
} from "../../services/refact/tasks";

interface OwnerPanelProps {
  taskId: string;
  board: TaskBoard;
  planners?: TrajectoryInfo[];
  onOpenOwner: (chatId: string) => void;
}

export function BoardOwnerPanel(props: OwnerPanelProps) {
  const { board, planners, onOpenOwner } = props;
  const owner = board.owner_chat_id;
  const listed = planners?.find(
    (row) => row.id === owner && row.task_role === "planner",
  );
  const config = useAppSelector(selectConfig);
  const [review, setReview] = useState<{
    taskId: string;
    config: typeof config;
    status: Promise<BoardOwnerStatus>;
  } | null>(null);
  const open = review?.taskId === props.taskId && review.config === config;
  const [notice, setNotice] = useState("");
  return (
    <Flex
      gap="2"
      p="2"
      align="center"
      wrap="wrap"
      role="region"
      aria-label="Board ownership"
    >
      <Text size="2">
        Board owner: <strong>{owner ?? "No owner recorded"}</strong>
      </Text>
      <Button
        variant="soft"
        size="sm"
        disabled={!listed}
        onClick={() => owner && onOpenOwner(owner)}
      >
        Open owning planner
      </Button>
      <Dialog
        open={open}
        onOpenChange={(next) => {
          if (!next) {
            setReview(null);
            return;
          }
          setReview({
            taskId: props.taskId,
            config,
            status: boardOwnerRequests(config, props.taskId).status(),
          });
        }}
      >
        <Dialog.Trigger asChild>
          <Button variant="soft" size="sm" onClick={() => setNotice("")}>
            Review ownership
          </Button>
        </Dialog.Trigger>
        {open && (
          <OwnerReview
            {...props}
            initialStatus={review.status}
            close={() => setReview(null)}
            onRecovered={(target) => {
              setReview(null);
              setNotice(`Board owner changed to ${target}.`);
            }}
          />
        )}
      </Dialog>
      {notice && (
        <Text size="2" role="status">
          {notice}
        </Text>
      )}
    </Flex>
  );
}

function OwnerReview({
  board,
  taskId,
  planners,
  onOpenOwner,
  close,
  initialStatus,
  onRecovered,
}: OwnerPanelProps & {
  close: () => void;
  initialStatus: Promise<BoardOwnerStatus>;
  onRecovered: (target: string) => void;
}) {
  const config = useAppSelector(selectConfig);
  const [status, setStatus] = useState<BoardOwnerStatus | null>(null);
  const [statusRequest, setStatusRequest] = useState(initialStatus);
  const [selected, select] = useState("");
  const [confirmation, setConfirmation] = useState<{
    identity: OwnerRecoveryIdentity;
    token: string;
  } | null>(null);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const inFlight = useRef(false);
  const mounted = useRef(false);
  useEffect(() => {
    mounted.current = true;
    let current = true;
    void statusRequest
      .then((result) => {
        if (current) setStatus(result);
      })
      .catch((e: unknown) => {
        if (current)
          setError(
            e instanceof OwnerRecoveryError &&
              (e.status === 401 || e.status === 403)
              ? "Recovery requires an authenticated daemon operator. Open this project through the daemon and sign in before continuing."
              : "Could not verify the recorded owner. Refresh ownership before continuing.",
          );
      });
    return () => {
      current = false;
      mounted.current = false;
    };
  }, [statusRequest]);

  const owner = status?.owner_chat_id;
  const candidates = (planners ?? []).filter(
    (p) => p.task_role === "planner" && p.id !== owner,
  );
  const target = candidates.find((p) => p.id === selected);
  const outdated =
    !!status &&
    ((board.owner_chat_id ?? null) !== owner ||
      (board.owner_epoch ?? 0) !== status.owner_epoch);
  const recoverable =
    status?.owner_state === "missing" || status?.owner_state === "invalid";

  function reload() {
    setConfirmation(null);
    select("");
    setStatus(null);
    setError("");
    setStatusRequest(boardOwnerRequests(config, taskId).status());
  }

  async function submit() {
    if (
      !status ||
      !owner ||
      !recoverable ||
      !target ||
      outdated ||
      error ||
      inFlight.current
    )
      return;
    const requests = boardOwnerRequests(config, taskId);
    inFlight.current = true;
    setBusy(true);
    try {
      if (confirmation) {
        setConfirmation(null);
        await requests.confirm(confirmation.identity, confirmation.token);
        if (mounted.current) onRecovered(confirmation.identity.target_chat_id);
      } else {
        const identity = {
          expected_owner_chat_id: owner,
          expected_owner_epoch: status.owner_epoch,
          target_chat_id: target.id,
        };
        const token = await requests.preview(identity);
        if (mounted.current) setConfirmation({ identity, token });
      }
    } catch (e) {
      if (!mounted.current) return;
      setConfirmation(null);
      select("");
      setError(
        e instanceof OwnerRecoveryError && e.status === 409
          ? "Ownership conflict. Refresh ownership and review the current owner and target again."
          : e instanceof OwnerRecoveryError &&
              (e.status === 401 || e.status === 403)
            ? "Recovery was not authorized. Refresh ownership before starting a new request."
            : e instanceof OwnerRecoveryError &&
                e.status === 400 &&
                !confirmation
              ? "The engine could not validate this replacement. Create a new task planner for this task, then refresh ownership."
              : "Recovery could not be confirmed. Refresh ownership to check the board before starting a new request.",
      );
    } finally {
      inFlight.current = false;
      if (mounted.current) setBusy(false);
    }
  }

  return (
    <Dialog.Content
      maxWidth="560px"
      onEscapeKeyDown={(e) => {
        if (inFlight.current) e.preventDefault();
      }}
      onInteractOutside={(e) => {
        if (inFlight.current) e.preventDefault();
      }}
    >
      <Dialog.Title>
        {confirmation
          ? "Confirm board owner recovery"
          : "Review board ownership"}
      </Dialog.Title>
      <Dialog.Description>
        Task: {taskId}. Opening a chat does not change ownership.
      </Dialog.Description>
      <Flex direction="column" gap="3">
        {status && (
          <Text>
            Recorded owner: <strong>{owner ?? "None"}</strong> · epoch{" "}
            {status.owner_epoch}
          </Text>
        )}
        {error || outdated ? (
          <Text role="alert">
            {error ||
              "Ownership changed while this dialog was open. Refresh ownership to review it again."}
          </Text>
        ) : !status ? (
          <Text role="status">Checking the saved owner…</Text>
        ) : status.owner_state === "unowned" ? (
          <Text>No owner is recorded. There is no owner to recover.</Text>
        ) : status.owner_state === "available" ? (
          <Text>
            This owner is available, even if its chat is idle or offline. For a
            handoff, open the owning planner and ask it to transfer authority to
            a saved planner on this task.
          </Text>
        ) : confirmation ? (
          <Text>
            Replace{" "}
            <strong>{confirmation.identity.expected_owner_chat_id}</strong> with{" "}
            <strong>{confirmation.identity.target_chat_id}</strong> as the
            planner authorized to manage this board?
          </Text>
        ) : (
          <>
            <Text>
              {status.owner_state === "missing"
                ? "The recorded owner’s saved planner is missing."
                : "The recorded owner is not a valid saved planner for this task."}
            </Text>
            {candidates.length ? (
              <select
                aria-label="Replacement planner"
                value={selected}
                disabled={busy}
                onChange={(event) => select(event.target.value)}
              >
                <option value="" disabled>
                  Choose a saved planner
                </option>
                {candidates.map((p) => (
                  <option key={p.id} value={p.id}>
                    {p.title ? `${p.title} (${p.id})` : p.id}
                  </option>
                ))}
              </select>
            ) : (
              <Text>
                No saved replacement planner is available. Create a task
                planner, then review ownership again.
              </Text>
            )}
          </>
        )}
      </Flex>
      <Dialog.Footer>
        <Button variant="soft" disabled={busy} onClick={close}>
          Cancel
        </Button>
        {error || outdated ? (
          <Button variant="soft" disabled={busy} onClick={reload}>
            Refresh ownership
          </Button>
        ) : status?.owner_state === "available" && owner ? (
          <Button
            variant="soft"
            onClick={() => {
              close();
              onOpenOwner(owner);
            }}
          >
            Open owning planner
          </Button>
        ) : recoverable ? (
          <Button
            variant={confirmation ? "danger" : "soft"}
            disabled={!target || busy}
            onClick={() => void submit()}
          >
            {confirmation ? "Confirm recovery" : "Review replacement"}
          </Button>
        ) : null}
      </Dialog.Footer>
    </Dialog.Content>
  );
}
