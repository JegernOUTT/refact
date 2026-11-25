export const inactiveBuddyStateFrame = {
  topic: "buddy.state",
  payload: {
    schema_version: 1,
    revision: 1,
    enabled: false,
    service: "uninitialized",
    snapshot: {
      enabled: false,
      settings: { enabled: false },
      state: {
        identity: { name: "Buddy", created_at: "", palette_index: 0 },
        progression: {
          stage: 0,
          stage_name: "Egg",
          level: 1,
          xp: 0,
          xp_next: 20,
        },
        semantic: { mood: "idle", focus: "", headline: "", last_active: "" },
      },
      active_drafts: [],
    },
    speech_decisions: [],
    activities: [],
    diagnostics: [],
    conversations: { entries: [], diagnostics: null },
    receipts: { receipts: [], next_after: null, authority: "legacy" },
    briefing: { briefing: null, authority: "legacy" },
    opportunities: { opportunities: [], next_after: null, authority: "legacy" },
    truncated: false,
  },
} as const;
