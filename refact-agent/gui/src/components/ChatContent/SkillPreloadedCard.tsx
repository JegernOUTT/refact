import { Zap } from "lucide-react";
import { TranscriptItem } from "./TranscriptItem";

export function SkillPreloadedCard({ name }: { name: string }) {
  return (
    <TranscriptItem
      data-testid="skill-preloaded-card"
      icon={<Zap aria-hidden />}
      meta="Built-in startup"
      target={name}
      verb="Skill preloaded"
    />
  );
}
