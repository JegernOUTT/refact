import { describe, expect, it } from "vitest";
import { render, screen, within } from "../../../utils/test-utils";
import { setUpStore } from "../../../app/store";
import { BuddySpeechDecisions } from "../BuddySettingsActivity";
import {
  speechIntentLabel,
  speechReasonLabel,
} from "../BuddySettingsPanelLabels";
import type { SpeechDecisionRecord } from "../types";
import { seedBuddyState } from "./buddyStateBusFixture";
import { makePulse, makeSnapshot } from "./buddyHomeFixtures";

const pulse = (at: string): SpeechDecisionRecord => ({
  at,
  intent: "memory_pulse_commentary",
  allowed: true,
  reason: "allowed",
  preview: "",
  source: "pulse",
});

describe("Buddy speech decisions", () => {
  it("folds consecutive identical decisions into one row with a count", () => {
    const store = setUpStore();
    seedBuddyState(store, makeSnapshot(makePulse()), {
      speech_decisions: [
        pulse("2026-12-10T10:00:00Z"),
        {
          at: "2026-12-11T10:00:00Z",
          intent: "chat_reaction",
          allowed: false,
          reason: "quiet_hours",
          preview: "Nice catch",
          source: "chat",
        },
        pulse("2026-12-12T10:00:00Z"),
        pulse("2026-12-13T10:00:00Z"),
        pulse("2026-12-14T10:00:00Z"),
      ],
    });

    render(<BuddySpeechDecisions name="Pixel" />, { store });

    const section = screen.getByTestId("buddy-speech-decisions");
    expect(
      within(section).getAllByText(
        speechIntentLabel("memory_pulse_commentary"),
      ),
    ).toHaveLength(2);
    expect(within(section).getAllByText("3 times")).toHaveLength(1);
    expect(within(section).getByText("Nice catch")).toBeInTheDocument();
    expect(
      within(section).getByText(speechReasonLabel("quiet_hours", false)),
    ).toBeInTheDocument();
  });
});
