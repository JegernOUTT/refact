import { z } from "zod";
import type {
  BuddyActivityEntry,
  BuddyBriefing,
  BuddyConversationsList,
  BuddyDraftMetadata,
  BuddyOpportunity,
  BuddyReceipt,
  BuddySnapshot,
  BuddyStateEvent,
  SpeechDecisionRecord,
} from "../types";
import {
  BuddyPayloadError,
  parseBuddyDeltaEnvelope,
  parseBuddySnapshotEnvelope,
} from "./envelope";

const text = z.string();
const count = z.number().int().nonnegative();
const cursor = count.safe().nullable();
const authority = z.enum(["work_items", "legacy"]);
const status = z.enum([
  "new",
  "shown",
  "dismissed",
  "accepted",
  "completed",
  "expired",
]);
const draft = z.object({
  id: text.min(1),
  kind: z.enum([
    "skill",
    "command",
    "delegate",
    "mode",
    "agents_md",
    "defaults_model",
    "hook",
    "pulse_report",
  ]),
  title: text,
  created_at: text,
  expires_at: text,
}) satisfies z.ZodType<BuddyDraftMetadata>;
const speechDecision = z.object({
  at: text,
  intent: text.nullish(),
  allowed: z.boolean(),
  reason: text,
  preview: text,
  source: text,
}) satisfies z.ZodType<SpeechDecisionRecord>;
const activity = z.object({
  icon: text,
  title: text,
  description: text,
  timestamp: text,
  activity_type: text,
  chat_id: text.nullish(),
  failure_category: text.nullish(),
  failure_summary: text.nullish(),
}) satisfies z.ZodType<BuddyActivityEntry>;
const conversations = z.object({
  entries: z.array(
    z.object({
      id: text,
      kind: text,
      flow: text.optional(),
      title: text,
      created_at: text,
      updated_at: text,
      status: z.enum(["active", "completed", "failed"]),
      message_count: count,
      icon: text,
      badge: text.nullable(),
    }),
  ),
  diagnostics: z
    .object({
      invalid_json: count,
      missing_id: count,
      repaired_id_alias: count,
      empty_conversation: count,
      quarantined: count,
    })
    .nullable(),
}) satisfies z.ZodType<BuddyConversationsList>;
const receipt = z.object({
  id: text,
  action_kind: text,
  target_path: text,
  created_at: text,
  undone: z.boolean(),
  undone_at: text.nullish(),
}) satisfies z.ZodType<BuddyReceipt>;
const object = z.object({}).passthrough();
const control = z
  .object({
    id: text,
    label: text,
    action: text,
    action_param: text.nullish(),
    style: text,
  })
  .transform(({ action_param, ...rest }) => ({
    ...rest,
    action_param: action_param ?? undefined,
  }));
const speech = z
  .object({
    id: text,
    text,
    mood: text,
    scope: text,
    persistent: z.boolean(),
    ttl_seconds: count,
    dedupe_key: text.nullish(),
    created_at: text,
    controls: z.array(control).optional(),
    chat_id: text.nullish(),
    speech_intent: text.nullish(),
    editorial_delivery_required: z.boolean().optional(),
  })
  .transform(
    ({ dedupe_key, chat_id, speech_intent, controls, ...rest }, ctx) => {
      if (rest.editorial_delivery_required !== true && !controls) {
        ctx.addIssue({
          code: z.ZodIssueCode.custom,
          path: ["controls"],
          message: "Missing speech controls",
        });
        return z.NEVER;
      }
      const editorial = rest.editorial_delivery_required === true;
      return {
        ...rest,
        text: editorial ? "" : rest.text,
        controls: editorial ? [] : controls ?? [],
        dedupe_key: editorial ? undefined : dedupe_key ?? undefined,
        chat_id: chat_id ?? undefined,
        speech_intent: speech_intent ?? undefined,
      };
    },
  );
const runtimeEvent = z
  .object({
    id: text,
    signal_type: text,
    title: text,
    source: text,
    status: text,
    priority: text,
    created_at: text,
    controls: z.array(control).optional(),
  })
  .passthrough();
const diagnostic = z
  .object({
    error_type: text,
    error_message: text,
    source_file: text.nullable(),
    tool_name: text.nullable(),
    chat_id: text.nullable(),
    collected_at: text,
    severity: z.enum(["low", "medium", "high", "critical"]),
  })
  .passthrough();
const page = z.union([
  z.object({
    type: z.enum([
      "buddy",
      "stats",
      "settings",
      "customization",
      "providers",
      "default_models",
      "integrations",
      "extensions",
      "marketplace_hub",
      "marketplace",
      "skills_marketplace",
      "commands_marketplace",
      "delegates_marketplace",
      "tasks_list",
      "knowledge_graph",
      "worktrees",
    ]),
  }),
  z.object({ type: z.literal("task_workspace"), task_id: text.min(1) }),
  z.object({ type: z.literal("setup_mode"), mode: text.min(1) }),
]);
const priority = z.enum(["low", "normal", "high", "critical"]);
const opportunity = z
  .object({
    id: text,
    kind: text,
    summary: text,
    priority,
    confidence: z.number(),
    fact_keys: z.array(text),
    cooldown_key: text,
    cooldown_secs: count,
    status,
    proposed_actions: z.array(z.object({ kind: text }).passthrough()),
    humor_allowed: z.boolean(),
    related: z.object({
      chat_ids: z.array(text),
      task_ids: z.array(text),
      memory_ids: z.array(text),
      config_paths: z.array(text),
      page: page.nullish(),
    }),
    created_at: text,
    expires_at: text,
  })
  .passthrough();
const suggestion = z.object({
  id: text,
  suggestion_type: text,
  title: text,
  description: text,
  created_at: text,
  dismissed: z.boolean(),
  controls: z.array(control),
  quest: object.nullish(),
});
const settings = z
  .object({
    enabled: z.boolean(),
    humor_level: z.enum(["off", "light", "normal"]).optional(),
    autonomy_level: z
      .enum(["read_only", "suggest", "propose", "safe_auto"])
      .optional(),
    observers: z.record(z.boolean()).optional(),
  })
  .passthrough();
const state = z
  .object({
    identity: z.object({ name: text, created_at: text, palette_index: count }),
    progression: z.object({
      stage: count,
      stage_name: text,
      level: count,
      xp: count,
      xp_next: count,
    }),
    semantic: z.object({
      mood: text,
      focus: text,
      headline: text,
      last_active: text,
    }),
    skills: z
      .object({ unlocked: z.array(text), locked: z.array(text) })
      .optional(),
    pet: object.optional(),
    personality: object.optional(),
    workflow_summaries: z.array(object).optional(),
    recent_activities: z.array(activity).optional(),
    suggestion_state: z.array(suggestion).optional(),
    opportunities: z.array(opportunity).optional(),
    speech_decisions: z.array(speechDecision).optional(),
  })
  .passthrough();
const pulse = z
  .object({
    generated_at: text.nullish(),
    tasks: object,
    trajectories: object,
    memory: object,
    providers: object,
    mcp: object,
    customization: object,
    diagnostics: object,
    git: object,
    worktrees: object,
  })
  .passthrough();
const snapshot = z.object({
  enabled: z.boolean(),
  state,
  settings,
  storage: z
    .object({ project_root: text, buddy_dir: text, settings_path: text })
    .optional(),
  recent_diagnostics: z.array(diagnostic).optional(),
  active_speech: speech.nullish(),
  runtime_queue: z.array(runtimeEvent).optional(),
  now_playing: runtimeEvent.nullish(),
  pulse: pulse.nullish(),
  opportunities: z.array(opportunity).optional(),
  active_drafts: z.array(draft),
  chat_reaction_debug: object.nullish(),
});
const briefing = z.object({
  date: text,
  generated_at: text,
  job_runs: z.array(object),
  receipts: z.array(receipt),
  top_cards: z.array(object),
  pulse: object,
  spend: object,
});
const body = z.object({
  enabled: z.boolean(),
  service: z.enum(["ready", "uninitialized"]),
  snapshot,
  speech_decisions: z.array(speechDecision),
  activities: z.array(activity),
  diagnostics: z.array(diagnostic).optional(),
  conversations,
  receipts: z.object({
    receipts: z.array(receipt),
    next_after: cursor,
    authority,
  }),
  briefing: z.object({ briefing: briefing.nullable(), authority }),
  opportunities: z.object({
    opportunities: z.array(opportunity),
    next_after: cursor,
    authority,
  }),
  truncated: z.boolean(),
});

export type BuddyStateBody = Omit<
  z.infer<typeof body>,
  "snapshot" | "briefing" | "opportunities"
> & {
  snapshot: BuddySnapshot;
  briefing: {
    briefing: BuddyBriefing | null;
    authority: z.infer<typeof authority>;
  };
  opportunities: {
    opportunities: BuddyOpportunity[];
    next_after: number | null;
    authority: z.infer<typeof authority>;
  };
};

function parse<T>(schema: z.ZodType<T>, value: unknown, label: string): T {
  const result = schema.safeParse(value);
  if (!result.success)
    throw new BuddyPayloadError(`Invalid Buddy state ${label}`);
  return result.data;
}

export function parseBuddyStateBody(
  value: Record<string, unknown>,
): BuddyStateBody {
  return parse(body, value, "snapshot") as unknown as BuddyStateBody;
}

const events = {
  StateUpdated: z.object({ state }),
  ActivityAdded: z.object({ activity }),
  SuggestionAdded: z.object({ suggestion }),
  SuggestionDismissed: z.object({ suggestion_id: text.min(1) }),
  SettingsChanged: z.object({ settings }),
  DiagnosticAdded: z.object({ diagnostic }),
  RuntimeEvent: z.object({ event: runtimeEvent }),
  SpeechUpdated: z.object({ speech }),
  SpeechDecisionsUpdated: z.object({ decisions: z.array(speechDecision) }),
  NavigationRequest: z.object({ page }),
  OpportunityProduced: z.object({ opportunity }),
  OpportunityResolved: z.object({ opportunity_id: text.min(1), status }),
  PulseUpdated: z.object({ pulse }),
  DraftCreated: z.object({ draft }),
  DraftConsumed: z.object({ draft_id: text.min(1) }),
  DraftRemoved: z.object({ draft_id: text.min(1) }),
} satisfies Record<
  BuddyStateEvent["event_type"],
  z.ZodType<Record<string, unknown>>
>;
const eventRecord = z.object({ event_type: text.min(1) }).passthrough();
const batch = z.object({ events: z.array(z.unknown()).max(64) });

function parseEvent(value: unknown): BuddyStateEvent[] {
  const record = parse(eventRecord, value, "event");
  const tag = record.event_type;
  if (tag === "Batch") throw new BuddyPayloadError("Nested Buddy event batch");
  if (!Object.prototype.hasOwnProperty.call(events, tag)) return [];
  const event_type = tag as keyof typeof events;
  const data = parse<unknown>(events[event_type], record, event_type) as Record<
    string,
    unknown
  >;
  return [{ event_type, ...data } as BuddyStateEvent];
}

export function parseBuddyStateSnapshot(value: unknown) {
  return parseBuddySnapshotEnvelope(value, parseBuddyStateBody);
}

export function parseBuddyStateDelta(value: unknown) {
  return parseBuddyDeltaEnvelope(value, (event) => {
    const record = parse(eventRecord, event, "event");
    return record.event_type === "Batch"
      ? parse(batch, record, "event batch").events.flatMap(parseEvent)
      : parseEvent(record);
  });
}
