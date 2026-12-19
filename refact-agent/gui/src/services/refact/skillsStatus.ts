export type ActiveSkillSummary = {
  id: string;
  revision: string;
  origin: string;
};

export interface SkillsStatusResponse {
  skills_available: number;
  // Older engines reported registry availability and omitted slot counts.
  skills_free_slots?: number;
  skills_slot_limit?: number;
  skills_included: string[];
  skills_enabled: boolean;
  active_skill: string | null;
  active_skills?: ActiveSkillSummary[];
  automatic_context_off?: boolean;
}
