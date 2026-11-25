import { useBusProjection } from "../services/refact/eventBus/store";
import {
  isCustomPromptsResponse,
  type CustomPromptsResponse,
} from "../services/refact/prompts";

const customization = { topic: "catalog.customization" };

export const useGetPromptsQuery = () => {
  const query = useBusProjection<CustomPromptsResponse>(customization);
  const invalid =
    query.data !== undefined && !isCustomPromptsResponse(query.data);
  return {
    ...query,
    data: query.isError || invalid ? undefined : query.data?.system_prompts,
    isSuccess: query.isSuccess && !query.isError && !invalid,
    isError: query.isError || invalid,
    error: invalid ? "Invalid customization projection" : query.error,
  };
};
