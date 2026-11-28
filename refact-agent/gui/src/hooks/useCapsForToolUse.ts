import { useCallback, useMemo } from "react";
import {
  selectModelById,
  selectThreadModeById,
} from "../features/Chat/Thread/selectors";
import { useAppSelector, useGetCapsQuery, useAppDispatch } from ".";
import { useThreadId } from "../features/Chat/Thread";
import { useGetChatModesQuery } from "../services/refact/chatModes";

import { setChatModel } from "../features/Chat";
import {
  enabledChatModels,
  resolveNewChatModel,
} from "../features/Chat/Thread/composerModel";

export const PAID_AGENT_LIST = [
  "gpt-4o",
  "claude-3-5-sonnet",
  "grok-2-1212",
  "grok-beta",
  "gemini-2.0-flash-exp",
  "claude-3-7-sonnet",
];

export const UNLIMITED_PRO_MODELS_LIST = ["gpt-4o-mini"];

export function useCapsForToolUse() {
  const caps = useGetCapsQuery();
  const modesQuery = useGetChatModesQuery(undefined);
  const chatId = useThreadId();
  const currentMode = useAppSelector((state) =>
    selectThreadModeById(state, chatId),
  );
  const dispatch = useAppDispatch();

  const defaultCap = caps.data?.chat_default_model ?? "";
  const draft = useAppSelector(
    (state) => state.chat.threads[chatId]?.draft_settings,
  );
  const selectedModel = useAppSelector((state) =>
    selectModelById(state, chatId),
  );
  const isNewChat = useAppSelector((state) => {
    const runtime = state.chat.threads[chatId];
    return runtime?.locally_created === true && !runtime.thread.messages.length;
  });
  const usableModels = useMemo(
    () => (caps.data ? enabledChatModels(caps.data) : []),
    [caps.data],
  );
  const resolution =
    isNewChat && caps.data
      ? draft?.seed.model
        ? { model: draft.seed.model }
        : resolveNewChatModel(caps.data, selectedModel, usableModels)
      : { model: selectedModel || defaultCap };
  const currentModel = resolution.model;
  const providerSeparator = currentModel.indexOf("/");
  const currentModelDiscoveryPending =
    draft?.error?.code === "draft_model_discovering" ||
    (caps.data !== undefined &&
      providerSeparator > 0 &&
      providerSeparator < currentModel.length - 1 &&
      !Object.prototype.hasOwnProperty.call(
        caps.data.chat_models,
        currentModel,
      ) &&
      caps.data.metadata?.pending_model_discovery?.includes(
        currentModel.slice(0, providerSeparator),
      ) === true);

  const modeInfo = useMemo(() => {
    if (!modesQuery.data?.modes) return null;
    return modesQuery.data.modes.find((m) => m.id === currentMode) ?? null;
  }, [modesQuery.data?.modes, currentMode]);

  const modeRequiresTools = useMemo(() => {
    if (!modeInfo) return false;
    return modeInfo.tools_count > 0;
  }, [modeInfo]);

  const modeRequiresAgent = useMemo(() => {
    if (!modeInfo) return false;
    return modeInfo.ui.tags.includes("editing");
  }, [modeInfo]);

  const setCapModel = useCallback(
    (value: string) => {
      const model =
        caps.data?.chat_default_model === value
          ? caps.data.chat_default_model
          : value;
      const tokens = caps.data?.chat_models[value]?.n_ctx;
      const previousTokens = caps.data?.chat_models[currentModel]?.n_ctx;
      dispatch(
        setChatModel({
          chatId,
          model,
          modelMaxContextTokens: tokens,
          previousModelMaxContextTokens: previousTokens,
        }),
      );
    },
    [
      caps.data?.chat_default_model,
      caps.data?.chat_models,
      chatId,
      currentModel,
      dispatch,
    ],
  );

  const isMultimodalitySupportedForCurrentModel = useMemo(() => {
    const models = caps.data?.chat_models;
    const item = models?.[currentModel];
    if (!item) return false;
    if (!item.supports_multimodality) return false;
    return true;
  }, [caps.data?.chat_models, currentModel]);

  const modelsSupportingTools = useMemo(() => {
    const models = caps.data?.chat_models ?? {};
    return Object.entries(models)
      .filter(([_, value]) => value.supports_tools)
      .map(([key]) => key);
  }, [caps.data?.chat_models]);

  const modelsSupportingAgent = useMemo(() => {
    const models = caps.data?.chat_models ?? {};
    return Object.entries(models)
      .filter(([_, value]) => value.supports_agent)
      .map(([key]) => key);
  }, [caps.data?.chat_models]);

  const usableModelsForPlan = useMemo(() => {
    return usableModels.map((model) => {
      return {
        value: model,
        disabled: false,
        textValue: model,
      };
    });
  }, [usableModels]);

  return {
    usableModels,
    usableModelsForPlan,
    draft,
    currentModel,
    currentModelDiscoveryPending,
    setCapModel,
    isMultimodalitySupportedForCurrentModel,
    loading: !caps.data && (caps.isFetching || caps.isLoading),
    uninitialized: caps.isUninitialized,
    data: caps.data,
    modelsSupportingTools,
    modelsSupportingAgent,
    modeRequiresTools,
    modeRequiresAgent,
  };
}
