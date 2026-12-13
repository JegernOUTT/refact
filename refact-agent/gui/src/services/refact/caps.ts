import type { AppDispatch, RootState } from "../../app/store";
import { createApi, fakeBaseQuery } from "@reduxjs/toolkit/query/react";
import { createAction, createSelector } from "@reduxjs/toolkit";
import { useCallback, useState } from "react";
import { useAppSelector } from "../../hooks/useAppSelector";
import { isRecord } from "../../utils/isRecord";
import type { CodeChatModel } from "./models";
import { buildApiUrl, hasUsableEngineEndpoint } from "./apiUrl";
import { readMetadataSection } from "./clientState";
import { selectBusProjection, subscribeToBus } from "./eventBus/store";
import type { ModelPricing } from "./providers";

export const capsInterest = { topic: "catalog.caps" };

export const capsApi = createApi({
  reducerPath: "caps",
  tagTypes: ["CAPS"],
  baseQuery: fakeBaseQuery<{ status: "CUSTOM_ERROR"; error: string }>(),
  keepUnusedDataFor: 0,
  endpoints: (builder) => ({
    getCaps: builder.query<CapsModelSnapshot, undefined>({
      queryFn: async (_args, api) => {
        if (!hasUsableEngineEndpoint((api.getState() as RootState).config)) {
          return {
            error: { status: "CUSTOM_ERROR", error: "No engine endpoint" },
          };
        }
        const snapshot = await new Promise<CapsModelSnapshot | undefined>(
          (resolve) => {
            const lifecycle: { dispose?: () => void; settled: boolean } = {
              settled: false,
            };
            const finish = (data?: CapsModelSnapshot) => {
              if (lifecycle.settled) return;
              lifecycle.settled = true;
              clearTimeout(deadline);
              api.signal.removeEventListener("abort", abort);
              lifecycle.dispose?.();
              resolve(data);
            };
            const abort = () => finish();
            if (api.signal.aborted) {
              resolve(undefined);
              return;
            }
            const deadline = setTimeout(abort, 10_000);
            api.signal.addEventListener("abort", abort, { once: true });
            const dispose = (api.dispatch as AppDispatch)(
              subscribeToBus(capsInterest, (frame) => {
                const raw = readMetadataSection(frame.payload, "caps");
                if (frame.type === "unavailable") finish();
                else if (raw !== null) finish(readCapsSnapshot(raw));
              }),
            );
            lifecycle.dispose = dispose;
            if (lifecycle.settled) dispose();
          },
        );
        return snapshot
          ? { data: snapshot }
          : {
              error: {
                status: "CUSTOM_ERROR",
                error: "Model capabilities are unavailable",
              },
            };
      },
    }),
  }),
});

export const capsEndpoints = capsApi.endpoints;

export { useGetCapsQuery } from "../../hooks/useGetCapsQuery";

export type CapCost = ModelPricing;

type CapsMetadata = {
  features?: string[];
  pending_model_discovery?: string[];
};

function isCapsMetadata(json: unknown): json is CapsMetadata {
  if (json === null) return true;
  if (typeof json !== "object") return false;
  return true;
}

export type CapsModelMetadata = Omit<CodeChatModel, "tokenizer"> & {
  supports_file_upload?: boolean;
  supports_pdf?: boolean;
  supports_vision?: boolean;
  supports_audio?: boolean;
  supports_video?: boolean;
  max_thinking_tokens?: number | null;
  supports_temperature?: boolean;
};

export type CapsModelSnapshot = {
  caps_version: number;
  chat_default_model: string;
  chat_models: Record<string, CapsModelMetadata>;
  chat_model_2: string;
  task_planner_agent_model: string;
  chat_thinking_model: string;
  chat_light_model: string;
  chat_buddy_model: string;
  chat_memory_model?: string;
  metadata: CapsMetadata | null;
};

export const capsModelSnapshotReceived = createAction<CapsModelSnapshot>(
  "caps/modelSnapshotReceived",
);

export type CapsResponse = CapsModelSnapshot & {
  chat_models: Record<string, CodeChatModel>;
  code_chat_default_system_prompt: string;
  endpoint_chat_passthrough: string;
  endpoint_style: string;
  endpoint_template: string;
  running_models: string[];
  tokenizer_path_template: string;
  tokenizer_rewrite_path: Record<string, unknown>;
  customization: string;
};

function isFiniteNumber(value: unknown): value is number {
  return typeof value === "number" && Number.isFinite(value);
}

function isStringArray(value: unknown): value is string[] {
  return (
    Array.isArray(value) && value.every((item) => typeof item === "string")
  );
}

function readPendingModelDiscovery(value: unknown): string[] {
  if (!Array.isArray(value) || value.length > 64) return [];
  const ids = new Set<string>();
  for (const id of value) {
    if (
      typeof id === "string" &&
      id.length <= 64 &&
      /^[a-z0-9]/.test(id) &&
      !/[^a-z0-9_-]/.test(id) &&
      id !== "defaults" &&
      id !== "refact"
    ) {
      ids.add(id);
    }
  }
  return [...ids];
}

function readPricingTier(value: Record<string, unknown>) {
  return {
    ...(isFiniteNumber(value.prompt) ? { prompt: value.prompt } : {}),
    ...(isFiniteNumber(value.generated) ? { generated: value.generated } : {}),
    ...(isFiniteNumber(value.cache_read)
      ? { cache_read: value.cache_read }
      : {}),
    ...(isFiniteNumber(value.cache_creation)
      ? { cache_creation: value.cache_creation }
      : {}),
  };
}

function readModel(id: string, value: unknown): CapsModelMetadata | undefined {
  if (
    !isRecord(value) ||
    value.id !== id ||
    value.type !== "chat" ||
    typeof value.name !== "string" ||
    !isFiniteNumber(value.n_ctx) ||
    value.n_ctx < 0 ||
    typeof value.enabled !== "boolean" ||
    typeof value.supports_tools !== "boolean" ||
    typeof value.supports_multimodality !== "boolean" ||
    typeof value.supports_clicks !== "boolean" ||
    typeof value.supports_agent !== "boolean"
  )
    return undefined;

  const price = value.pricing;
  const pricing =
    isRecord(price) &&
    isFiniteNumber(price.prompt) &&
    isFiniteNumber(price.generated)
      ? {
          ...readPricingTier(price),
          prompt: price.prompt,
          generated: price.generated,
          ...(isRecord(price.context_over_200k)
            ? { context_over_200k: readPricingTier(price.context_over_200k) }
            : {}),
        }
      : undefined;
  return {
    id,
    type: "chat",
    name: value.name,
    display_name:
      typeof value.display_name === "string" ? value.display_name : null,
    n_ctx: value.n_ctx,
    enabled: value.enabled,
    supports_tools: value.supports_tools,
    supports_multimodality: value.supports_multimodality,
    ...(typeof value.supports_file_upload === "boolean"
      ? { supports_file_upload: value.supports_file_upload }
      : {}),
    ...(typeof value.supports_pdf === "boolean"
      ? { supports_pdf: value.supports_pdf }
      : {}),
    ...(typeof value.supports_vision === "boolean"
      ? { supports_vision: value.supports_vision }
      : {}),
    ...(typeof value.supports_audio === "boolean"
      ? { supports_audio: value.supports_audio }
      : {}),
    ...(typeof value.supports_video === "boolean"
      ? { supports_video: value.supports_video }
      : {}),
    supports_clicks: value.supports_clicks,
    supports_agent: value.supports_agent,
    reasoning_effort_options: isStringArray(value.reasoning_effort_options)
      ? value.reasoning_effort_options
      : null,
    supports_thinking_budget: value.supports_thinking_budget === true,
    supports_adaptive_thinking_budget:
      value.supports_adaptive_thinking_budget === true,
    max_thinking_tokens: isFiniteNumber(value.max_thinking_tokens)
      ? value.max_thinking_tokens
      : null,
    supports_temperature: value.supports_temperature === true,
    default_temperature: isFiniteNumber(value.default_temperature)
      ? value.default_temperature
      : null,
    default_frequency_penalty: isFiniteNumber(value.default_frequency_penalty)
      ? value.default_frequency_penalty
      : null,
    default_max_tokens: isFiniteNumber(value.default_max_tokens)
      ? value.default_max_tokens
      : null,
    max_output_tokens: isFiniteNumber(value.max_output_tokens)
      ? value.max_output_tokens
      : null,
    ...(pricing ? { pricing } : {}),
  };
}

export function readCapsSnapshot(
  value: unknown,
): CapsModelSnapshot | undefined {
  if (
    !isRecord(value) ||
    !isFiniteNumber(value.caps_version) ||
    typeof value.chat_default_model !== "string" ||
    typeof value.chat_model_2 !== "string" ||
    typeof value.task_planner_agent_model !== "string" ||
    typeof value.chat_thinking_model !== "string" ||
    typeof value.chat_light_model !== "string" ||
    typeof value.chat_buddy_model !== "string" ||
    (value.chat_memory_model !== undefined &&
      typeof value.chat_memory_model !== "string") ||
    !isRecord(value.metadata) ||
    !isStringArray(value.metadata.features) ||
    !isRecord(value.chat_models)
  ) {
    return undefined;
  }
  const models = Object.entries(value.chat_models).map(
    ([id, model]) => [id, readModel(id, model)] as const,
  );
  const validModels = models.filter(
    (entry): entry is readonly [string, CapsModelMetadata] =>
      entry[1] !== undefined,
  );
  if (models.length !== validModels.length) return undefined;
  const pendingModelDiscovery = readPendingModelDiscovery(
    value.metadata.pending_model_discovery,
  );
  return {
    caps_version: value.caps_version,
    chat_default_model: value.chat_default_model,
    chat_model_2: value.chat_model_2,
    task_planner_agent_model: value.task_planner_agent_model,
    chat_thinking_model: value.chat_thinking_model,
    chat_light_model: value.chat_light_model,
    chat_buddy_model: value.chat_buddy_model,
    chat_memory_model: value.chat_memory_model ?? "",
    metadata: {
      features: value.metadata.features,
      ...(pendingModelDiscovery.length > 0
        ? { pending_model_discovery: pendingModelDiscovery }
        : {}),
    },
    chat_models: Object.fromEntries(validModels),
  };
}

// Pushed caps snapshots only update the current chat, so other chats read the catalog.
export const selectCapsModelSnapshot = createSelector(
  [(state: RootState) => selectBusProjection<unknown>(state, capsInterest)],
  (payload) => readCapsSnapshot(readMetadataSection(payload, "caps")),
);

export function isCapsResponse(json: unknown): json is CapsResponse {
  if (!json) return false;
  if (typeof json !== "object") return false;
  if (!("metadata" in json)) return false;
  if (!isCapsMetadata(json.metadata)) return false;
  if (!("chat_default_model" in json)) return false;
  if (typeof json.chat_default_model !== "string") return false;
  if (!isOptionalStringField(json, "chat_model_2")) return false;
  if (!isOptionalStringField(json, "task_planner_agent_model")) return false;
  if (!("chat_models" in json)) return false;
  return true;
}

function isOptionalStringField(
  json: Record<string, unknown>,
  field: string,
): boolean {
  return !(field in json) || typeof json[field] === "string";
}

type CapsErrorResponse = {
  detail: string;
};

export function isCapsErrorResponse(json: unknown): json is CapsErrorResponse {
  if (!json) return false;
  if (typeof json !== "object") return false;
  if (!("detail" in json)) return false;
  if (typeof json.detail !== "string") return false;
  return true;
}

export function useRefreshModelCatalog() {
  const config = useAppSelector((state) => state.config);
  const [isRefreshing, setIsRefreshing] = useState(false);
  const [error, setError] = useState<string>();
  const refresh = useCallback(async () => {
    if (!hasUsableEngineEndpoint(config)) return;
    setIsRefreshing(true);
    setError(undefined);
    try {
      const headers = new Headers();
      if (config.apiKey)
        headers.set("Authorization", `Bearer ${config.apiKey}`);
      const result = await fetch(
        buildApiUrl(config, "/v1/catalog/caps/refresh"),
        {
          method: "POST",
          headers,
          credentials: "same-origin",
        },
      );
      if (!result.ok)
        setError(`Could not refresh the model catalog (${result.status}).`);
    } catch {
      setError("Could not refresh the model catalog.");
    } finally {
      setIsRefreshing(false);
    }
  }, [config]);
  return { refresh, isRefreshing, error };
}
