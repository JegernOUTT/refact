export type ActiveSkillSummary = {
  id: string;
  revision: string;
  origin: string;
};

export interface SkillsStatusResponse {
  skills_available: number;
  skills_included: string[];
  skills_enabled: boolean;
  active_skill: string | null;
  active_skills?: ActiveSkillSummary[];
  automatic_context_off?: boolean;
}
