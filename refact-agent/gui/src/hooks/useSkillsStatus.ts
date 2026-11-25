import { useBusProjection } from "../services/refact/eventBus/store";
import type { SkillsStatusResponse } from "../services/refact/skillsStatus";

const noSkills: string[] = [];

export function useSkillsStatus(chatId: string) {
  const query = useBusProjection<SkillsStatusResponse>(
    chatId ? { topic: "chat.skills", chat_id: chatId } : undefined,
  );
  const data = query.isError ? undefined : query.data;

  return {
    status: query.isError ? "unavailable" : data ? "ready" : "pending",
    skillsEnabled: data?.skills_enabled ?? false,
    skillsAvailable: data?.skills_available ?? 0,
    skillsIncluded: data?.skills_included ?? noSkills,
    activeSkill: data?.active_skill ?? null,
  } as const;
}
