import React, { useCallback, useRef } from "react";
import classNames from "classnames";
import { BuddySettingsPanel } from "../BuddySettingsPanel";
import { BuddyAppliedChangesCard } from "../BuddyAppliedChangesCard";
import { BuddyPersonalityPanel } from "../BuddyPersonalityPanel";
import { buddyName } from "../ui";
import { useBuddyNeedRows } from "./buddyNeedRows";
import type {
  BuddyControl,
  BuddyPersonalityProfile,
  BuddyPetState,
  BuddyQuest,
  BuddySettings,
} from "../types";
import styles from "./BuddySettingsSection.module.css";

export const BuddySettingsSection: React.FC<{
  personality: BuddyPersonalityProfile | undefined;
  pet: BuddyPetState | undefined;
  unlockedSkills: string[];
  activeQuest: BuddyQuest | null;
  name: string;
  settings: BuddySettings | undefined;
  onQuestControl: (control: BuddyControl) => Promise<void>;
  onReroll: () => Promise<void>;
}> = ({
  personality,
  pet,
  unlockedSkills,
  activeQuest,
  name,
  settings,
  onQuestControl: handleQuestControl,
  onReroll: handleReroll,
}) => {
  const needRows = useBuddyNeedRows(pet);
  const settingsRef = useRef<HTMLDivElement>(null);
  const displayName = buddyName(name);
  const handleOpenSettings = useCallback(() => {
    const target = settingsRef.current?.querySelector<HTMLElement>(
      "[data-testid='buddy-toggle-proactive']",
    );
    target?.scrollIntoView({ block: "center" });
    target?.focus();
  }, []);
  return (
    <div
      data-section-panel="settings"
      tabIndex={-1}
      className={classNames(styles.section, styles.settingsSection)}
      data-testid="buddy-home-settings-section"
    >
      <BuddyPersonalityPanel
        personality={personality}
        needRows={needRows}
        unlockedSkills={unlockedSkills}
        activeQuest={activeQuest}
        name={displayName}
        settings={settings}
        onQuestControl={(control) => void handleQuestControl(control)}
        onReroll={() => void handleReroll()}
        onOpenSettings={handleOpenSettings}
      />
      <BuddyAppliedChangesCard />
      <div ref={settingsRef} className={styles.settingsSection}>
        <BuddySettingsPanel />
      </div>
    </div>
  );
};
