import { useState, useEffect, useLayoutEffect, useMemo } from "react";
import { useDebounceCallback } from "usehooks-ts";
import type { AppDispatch } from "../../app/store";
import { useAppDispatch } from "../../hooks/useAppDispatch";
import { useAppSelector } from "../../hooks/useAppSelector";
import { useHasCaps } from "../../hooks/useHasCaps";
import { usePaneSurfaceActive } from "../../features/Workspace/PaneHeaderContext";
import { addCheckboxValuesToInput } from "./utils";
import type { Checkboxes } from "./useCheckBoxes";
import { getEngineEndpointIdentity } from "../../services/refact/apiUrl";
import {
  type CommandCompletionResponse,
  type CommandPreviewRequest,
  type CompletionArgs,
  commandsApi,
} from "../../services/refact/commands";
import type {
  ChatContextFile,
  UserMessage,
  UserMessageContentWithImage,
} from "../../services/refact/types";
import {
  selectModelById,
  selectThreadModeById,
  selectThreadImagesById,
  selectThreadWorktreeById,
  useThreadId,
} from "../../features/Chat/Thread";
import { isLocalDraftChatId } from "../../features/Chat/Thread/draftSettings";
import { formatMessagesForLsp } from "../../features/Chat/Thread/utils";

const completionDebounceOptions = { leading: true, maxWait: 250 };
const previewDebounceOptions = { leading: true };
const emptyCommands: CommandCompletionResponse = {
  completions: [],
  replace: [0, 0],
  is_cmd_executable: false,
};
const emptyFiles: (ChatContextFile | string)[] = [];

let nextTypingRequestId = 0;

const wireChatId = (chatId?: string) =>
  chatId && isLocalDraftChatId(chatId) ? undefined : chatId;

function startCompletion(dispatch: AppDispatch, args: CompletionArgs) {
  const ownedArgs = {
    ...args,
    chat_id: wireChatId(args.chat_id),
    typingChatId: args.chat_id,
    typingRequestId: ++nextTypingRequestId,
  };
  return dispatch(
    commandsApi.endpoints.getCommandCompletion.initiate(ownedArgs, {
      subscribe: false,
    }),
  );
}

function startPreview(dispatch: AppDispatch, args: CommandPreviewRequest) {
  const ownedArgs = {
    ...args,
    meta: { ...args.meta, chat_id: wireChatId(args.meta.chat_id) },
    typingChatId: args.meta.chat_id,
    typingRequestId: ++nextTypingRequestId,
  };
  return dispatch(
    commandsApi.endpoints.getCommandPreview.initiate(ownedArgs, {
      subscribe: false,
    }),
  );
}

type TypingResult<T> =
  | { status: "pending" }
  | { status: "ready"; data: T }
  | { status: "failed" };

function useTypingRequest<Args extends object, Data>(
  args: Args | null,
  start: (
    dispatch: AppDispatch,
    args: Args,
  ) => { abort: () => void; unwrap: () => Promise<Data | undefined> },
): TypingResult<Data> {
  const dispatch = useAppDispatch();
  const [settled, setSettled] = useState<{
    args: Args;
    result: TypingResult<Data>;
  }>();

  useEffect(() => {
    if (!args) return;
    const request = start(dispatch, args);
    let current = true;
    let pending = true;
    void request.unwrap().then(
      (data) => {
        pending = false;
        if (!current) return;
        setSettled({
          args,
          result:
            data === undefined
              ? { status: "failed" }
              : { status: "ready", data },
        });
      },
      () => {
        pending = false;
        if (current) setSettled({ args, result: { status: "failed" } });
      },
    );
    return () => {
      current = false;
      if (pending) request.abort();
    };
  }, [args, dispatch, start]);

  return args && settled?.args === args
    ? settled.result
    : { status: "pending" };
}

export function useCommandCompletionAndPreviewFiles(
  draft: string,
  checkboxes: Checkboxes,
  addFilesToInput: (str: string) => string,
  enabled: boolean,
) {
  const hasCaps = useHasCaps();
  const active = usePaneSurfaceActive();
  const chatId = useThreadId();
  const endpoint = useAppSelector((state) =>
    getEngineEndpointIdentity(state.config),
  );
  const apiKey = useAppSelector((state) => state.config.apiKey);
  const workspace = useAppSelector((state) => {
    const { name, projectRoot, workspaceRoots } = state.current_project;
    const worktree = selectThreadWorktreeById(state, chatId);
    return JSON.stringify([
      name || state.config.currentWorkspaceName,
      projectRoot,
      workspaceRoots,
      worktree?.id,
      worktree?.root,
    ]);
  });
  const canRequest = enabled && hasCaps && active;
  const boundary = useMemo(
    () => ({ chatId, endpoint, apiKey, workspace, canRequest }),
    [chatId, endpoint, apiKey, workspace, canRequest],
  );
  const owner = useMemo(() => ({ draft, boundary }), [draft, boundary]);
  const [command, setCommand] = useState<{
    owner: typeof owner;
    args: CompletionArgs;
  } | null>(null);
  const debounceCommand = useDebounceCallback(
    setCommand,
    500,
    completionDebounceOptions,
  );
  const requestCompletion = useMemo(
    () =>
      Object.assign(
        (query: string, cursor: number) => {
          if (owner.boundary.canRequest && query === owner.draft) {
            debounceCommand({
              owner,
              args: { query, cursor, chat_id: owner.boundary.chatId },
            });
          }
        },
        {
          cancel: debounceCommand.cancel,
          isPending: debounceCommand.isPending,
          flush: debounceCommand.flush,
        },
      ),
    [debounceCommand, owner],
  );
  const completion = useTypingRequest(
    boundary.canRequest && draft.trim() && command?.owner === owner
      ? command.args
      : null,
    startCompletion,
  );

  const attachedImages = useAppSelector((state) =>
    selectThreadImagesById(state, chatId),
  );
  const mode = useAppSelector((state) => selectThreadModeById(state, chatId));
  const model = useAppSelector((state) => selectModelById(state, chatId));
  const text = addCheckboxValuesToInput(addFilesToInput(draft), checkboxes);
  const preview = useMemo(() => ({ owner, text }), [owner, text]);
  const previewCanDebounce = draft === "" || command?.owner === owner;
  const [initialPreview] = useState(() =>
    previewCanDebounce ? preview : null,
  );
  const [debouncedPreview, setDebouncedPreview] = useState(initialPreview);
  const debouncePreview = useDebounceCallback(
    setDebouncedPreview,
    500,
    previewDebounceOptions,
  );
  useLayoutEffect(
    () => () => {
      debounceCommand.cancel();
      debouncePreview.cancel();
    },
    [boundary, debounceCommand, debouncePreview],
  );
  useEffect(() => {
    if (initialPreview === null) debouncePreview(null);
  }, [debouncePreview, initialPreview]);
  useEffect(() => {
    if (canRequest && previewCanDebounce) debouncePreview(preview);
  }, [canRequest, debouncePreview, preview, previewCanDebounce]);

  const previewEligible = canRequest && Boolean(text.trim());
  const previewArgs = useMemo((): CommandPreviewRequest | null => {
    if (!previewEligible || debouncedPreview !== preview) return null;
    const images: UserMessageContentWithImage[] = attachedImages
      .filter((img) => typeof img.content === "string")
      .map((img) => ({
        type: "image_url",
        image_url: { url: img.content as string },
      }));
    const message: UserMessage = {
      role: "user",
      content:
        images.length === 0
          ? preview.text
          : [...images, { type: "text", text: preview.text }],
    };
    return {
      messages: formatMessagesForLsp([message]),
      meta: { chat_id: chatId, chat_mode: mode ?? "AGENT" },
      model,
    };
  }, [
    attachedImages,
    chatId,
    debouncedPreview,
    mode,
    model,
    preview,
    previewEligible,
  ]);
  const previewResult = useTypingRequest(previewArgs, startPreview);

  return {
    commands: completion.status === "ready" ? completion.data : emptyCommands,
    completionStatus: canRequest && draft.trim() ? completion.status : "idle",
    requestCompletion,
    previewFiles:
      previewResult.status === "ready" ? previewResult.data.files : emptyFiles,
    previewStatus: previewEligible ? previewResult.status : "idle",
  };
}
