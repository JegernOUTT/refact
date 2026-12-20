import React from "react";
import { Flex, Text } from "@radix-ui/themes";
import { AudioLines, FileText } from "lucide-react";
import { Markdown } from "../Markdown";
import { Icon } from "../ui";
import type { VoiceSpeaker } from "./ChatContentDisplayItems";
import styles from "./PlainText.module.css";
import { TranscriptClamp, TranscriptItem } from "./TranscriptItem";

export type PlainTextProps = {
  children: string;
  id?: string;
  voiceSpeaker?: VoiceSpeaker;
  voiceAuthor?: string;
  defaultOpen?: boolean;
};

const PREVIEW_CHARS = 100;

export const PlainText: React.FC<PlainTextProps> = ({
  children,
  id,
  voiceSpeaker,
  voiceAuthor,
  defaultOpen = false,
}) => {
  if (voiceSpeaker) {
    const user = voiceSpeaker === "user";
    return (
      <Flex
        className={styles.voice}
        data-plain-text-id={id}
        data-voice-speaker={voiceSpeaker}
        align="baseline"
        wrap="wrap"
      >
        <Flex as="span" align="center" className={styles.label}>
          <Icon icon={AudioLines} size="sm" tone="muted" />
          <bdi>{user ? voiceAuthor ?? "User" : "Assistant"}</bdi> · Voice
        </Flex>
        <Text className={styles.transcript}>{children}</Text>
      </Flex>
    );
  }

  const flat = children.replace(/\s+/gu, " ").trim();
  const preview =
    flat.length > PREVIEW_CHARS ? `${flat.slice(0, PREVIEW_CHARS)}…` : flat;

  return (
    <TranscriptItem
      data-plain-text-id={id}
      data-testid="plain-text"
      defaultOpen={defaultOpen}
      icon={<FileText aria-hidden />}
      openKey={id ? `plaintext:${id}` : undefined}
      output={
        <TranscriptClamp lineCount={children.split("\n").length}>
          <Markdown inert showLineNumbers={false} variant="tool" wrap>
            {children}
          </Markdown>
        </TranscriptClamp>
      }
      sectionLabels={{ output: "Text" }}
      status="done"
      target={preview || "Plain text"}
      verb="Note"
    />
  );
};
