import { useCallback } from "react";
import { useAppDispatch } from "../../hooks/useAppDispatch";
import { useBuddyProjection } from "../../features/Buddy/bus/useBuddyProjection";
import { isRecord } from "../../utils/isRecord";
import { buddyApi } from "./buddy";
import { buildApiUrlFromState, type EngineApiConfig } from "./apiUrl";
import { buddyOperatorIdentity } from "./buddyOperator";

export type EditorialFeedback = "useful" | "noisy" | "less_like_this";
export type PanelEditorialClaim =
  | { claimed: false }
  | {
      claimed: true;
      text: string;
    };
export type EditorialIdentity = {
  endpoint_identity: string;
  project: import("../../features/Buddy/operatorTypes").ProjectIdentity;
  worker: import("../../features/Buddy/operatorTypes").WorkerIdentity;
};
type State = Parameters<typeof buddyOperatorIdentity>[0];
export function assertEditorialIdentity(
  state: unknown,
  identity: string,
): void {
  if (buddyOperatorIdentity(state as State) !== identity)
    throw new Error("Project connection changed");
}
export function parseEditorialAck(
  value: unknown,
  field: "claimed" | "recorded",
): boolean {
  if (!value || typeof value !== "object" || Array.isArray(value))
    throw new Error("Invalid editorial acknowledgement");
  const v = value as Record<string, unknown>;
  if (
    Object.keys(v).length !== 2 ||
    typeof v[field] !== "boolean" ||
    v.permission_granted !== false
  )
    throw new Error("Editorial feedback cannot grant permission");
  return v[field];
}

export function parsePanelEditorialClaim(value: unknown): PanelEditorialClaim {
  if (isRecord(value) && value.permission_granted === false) {
    if (value.claimed === false && Object.keys(value).length === 2)
      return { claimed: false };
    if (
      value.claimed === true &&
      Object.keys(value).length === 3 &&
      typeof value.text === "string" &&
      value.text.trim() !== ""
    )
      return { claimed: true, text: value.text };
  }
  throw new Error("Invalid editorial panel claim");
}

export function validateSpeechId(id: string): void {
  if (!/^[a-zA-Z0-9_:-]{1,128}$/.test(id))
    throw new Error("Invalid speech identity");
}
type EditorialMetrics = {
  generated: number;
  eligible: number;
  selected: number;
  delivered: number;
  skipped: number;
};

function metricCount(value: unknown): number {
  if (typeof value !== "number" || !Number.isSafeInteger(value) || value < 0)
    throw new Error("Invalid editorial metric");
  return value;
}

export function parseBuddyEditorialBody(body: Record<string, unknown>): {
  privileged: boolean;
  metrics: EditorialMetrics | null;
} {
  const { metrics, privileged } = body;
  if (typeof privileged !== "boolean")
    throw new Error("Invalid editorial privilege flag");
  if (metrics === null) return { privileged, metrics: null };
  if (!isRecord(metrics)) throw new Error("Invalid editorial metrics");
  return {
    privileged,
    metrics: {
      generated: metricCount(metrics.generated),
      eligible: metricCount(metrics.eligible),
      selected: metricCount(metrics.selected),
      delivered: metricCount(metrics.delivered),
      skipped: metricCount(metrics.skipped),
    },
  };
}

export function useBuddyEditorialProjection(skip = false) {
  return useBuddyProjection("buddy.editorial", parseBuddyEditorialBody, skip);
}

export const buddyEditorialApi = buddyApi.injectEndpoints({
  endpoints: (builder) => ({
    claimBuddyEditorial: builder.mutation<
      PanelEditorialClaim | boolean,
      EditorialIdentity & {
        speech_id: string;
        surface: "panel" | "notification";
      }
    >({
      queryFn: async (args, api, _options, baseQuery) => {
        try {
          assertEditorialIdentity(api.getState(), args.endpoint_identity);
          validateSpeechId(args.speech_id);
          if (!["panel", "notification"].includes(args.surface))
            throw new Error("Avatar delivery is not activated");
          const result = await baseQuery({
            url: buildApiUrlFromState(
              api.getState() as { config: EngineApiConfig },
              "/v1/buddy/editorial/claim",
            ),
            method: "POST",
            body: {
              project: args.project,
              worker: args.worker,
              speech_id: args.speech_id,
              surface: args.surface,
            },
          });
          assertEditorialIdentity(api.getState(), args.endpoint_identity);
          if (result.error) return { error: result.error };
          return {
            data:
              args.surface === "panel"
                ? parsePanelEditorialClaim(result.data)
                : parseEditorialAck(result.data, "claimed"),
          };
        } catch {
          return {
            error: {
              status: "CUSTOM_ERROR",
              error: "Editorial delivery unconfirmed; speech withheld",
            },
          };
        }
      },
    }),
    feedbackBuddyEditorial: builder.mutation<
      boolean,
      EditorialIdentity & { speech_id: string; feedback: EditorialFeedback }
    >({
      queryFn: async (args, api, _options, baseQuery) => {
        try {
          assertEditorialIdentity(api.getState(), args.endpoint_identity);
          validateSpeechId(args.speech_id);
          if (!["useful", "noisy", "less_like_this"].includes(args.feedback))
            throw new Error("Invalid feedback");
          const result = await baseQuery({
            url: buildApiUrlFromState(
              api.getState() as { config: EngineApiConfig },
              "/v1/buddy/editorial/feedback",
            ),
            method: "POST",
            body: {
              project: args.project,
              worker: args.worker,
              speech_id: args.speech_id,
              feedback: args.feedback,
            },
          });
          assertEditorialIdentity(api.getState(), args.endpoint_identity);
          if (result.error) return { error: result.error };
          return { data: parseEditorialAck(result.data, "recorded") };
        } catch {
          return {
            error: {
              status: "CUSTOM_ERROR",
              error: "Editorial feedback unconfirmed",
            },
          };
        }
      },
    }),
  }),
});
const { initiate: initiateClaim } =
  buddyEditorialApi.endpoints.claimBuddyEditorial;
export function useClaimBuddyEditorial() {
  const dispatch = useAppDispatch();
  return useCallback(
    (args: Parameters<typeof initiateClaim>[0]) =>
      dispatch(initiateClaim(args, { track: false })),
    [dispatch],
  );
}
export const { useFeedbackBuddyEditorialMutation } = buddyEditorialApi;
