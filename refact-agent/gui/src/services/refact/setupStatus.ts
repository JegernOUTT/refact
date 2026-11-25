import { useBusProjection } from "./eventBus/store";

export type SetupStatusDetail = {
  project_root?: string | null;
  has_agents_md: boolean;
  has_knowledge: boolean;
  has_trajectories: boolean;
};

export type SetupStatusResponse = {
  configured: boolean;
  reasons: string[];
  detail: SetupStatusDetail;
};

export function useGetSetupStatusQuery(
  _arg?: undefined,
  options?: { skip?: boolean },
) {
  return useBusProjection<SetupStatusResponse>(
    options?.skip ? undefined : { topic: "setup.status" },
  );
}
