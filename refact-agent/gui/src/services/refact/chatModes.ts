import { createApi, fakeBaseQuery } from "@reduxjs/toolkit/query";
import { isChatModesMetadata, readMetadataSection } from "./clientState";
import { useBusProjection } from "./eventBus/store";

export type ChatModeThreadDefaults = {
  include_project_info: boolean;
  auto_approve_editing_tools: boolean;
  auto_approve_dangerous_commands: boolean;
};

export type ChatModeUi = {
  order: number;
  tags: string[];
};

export type ChatModeInfo = {
  id: string;
  title: string;
  description: string;
  tools_count: number;
  thread_defaults: ChatModeThreadDefaults;
  ui: ChatModeUi;
};

export type ChatModeError = {
  file_path: string;
  error: string;
};

export type ChatModesMetadata = {
  modes: ChatModeInfo[];
};

export type ChatModesResponse = ChatModesMetadata & {
  errors: ChatModeError[];
};

export const chatModesApi = createApi({
  reducerPath: "chatModes",
  baseQuery: fakeBaseQuery(),
  endpoints: () => ({}),
});

const modes = { topic: "catalog.modes" };

export function useGetChatModesQuery(_arg?: undefined) {
  const query = useBusProjection<unknown>(modes);
  const value = readMetadataSection(query.data, "modes");
  const data = !query.isError && isChatModesMetadata(value) ? value : undefined;
  const status = data
    ? "ready"
    : query.isError || query.data !== undefined
      ? "unavailable"
      : query.isLoading || query.isFetching
        ? "connecting"
        : "inactive";
  return { status, data, isLoading: status === "connecting" } as const;
}
