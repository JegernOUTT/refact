export interface SetupAction {
  label: string;
  mode: string;
  target: string;
}

export const SETUP_MODES: SetupAction[] = [
  { label: "Run Setup", mode: "setup", target: "project" },
  { label: "Create Skills", mode: "setup_skills", target: "skills" },
  { label: "Setup AGENTS.md", mode: "setup_agents_md", target: "instructions" },
  { label: "Find MCPs", mode: "setup_mcp", target: "mcp" },
  { label: "Create Commands", mode: "setup_commands", target: "commands" },
  { label: "Create Subagents", mode: "setup_subagents", target: "subagents" },
  { label: "Create Hooks", mode: "setup_hooks", target: "hooks" },
  { label: "Seed Knowledge", mode: "setup_knowledge", target: "knowledge" },
];

export const SETUP_MODE_IDS = new Set(SETUP_MODES.map((m) => m.mode));

export function isValidSetupMode(mode: string): boolean {
  return SETUP_MODE_IDS.has(mode);
}
