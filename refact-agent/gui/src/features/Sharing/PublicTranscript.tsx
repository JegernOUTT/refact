import { Container } from "@radix-ui/themes";
import { ChatAuthorByline } from "../../components/ChatContent/ChatAuthor";
import { MessageWrapper } from "../../components/ChatContent/MessageFooter";
import {
  AssistantProse,
  ExpandableMessageText,
  UserMessageLayout,
} from "../../components/ChatContent/MessageLayout";
import { Markdown } from "../../components/Markdown";
import type { PublicView } from "../../services/refact/publicShareApi";
import styles from "./PublicShareRoutes.module.css";

type Transcript = Extract<PublicView, { kind: "message" | "chat" }>;

function PublicMessage({
  role,
  author,
  atMs,
  text,
}: Transcript["messages"][number]) {
  const body = (
    <Markdown inert linkPolicy="display">
      {text}
    </Markdown>
  );
  if (role === "user")
    return (
      <UserMessageLayout author={{ name: author ?? "User", atMs }}>
        <ExpandableMessageText dir="auto" text={text}>
          {body}
        </ExpandableMessageText>
      </UserMessageLayout>
    );
  return (
    <MessageWrapper>
      <AssistantProse>
        <ChatAuthorByline
          name={author ?? "Assistant"}
          kind="agent"
          atMs={atMs}
        />
        <div dir="auto">{body}</div>
      </AssistantProse>
    </MessageWrapper>
  );
}

export function PublicTranscript({ kind, mode, messages }: Transcript) {
  return (
    <Container>
      <section className={styles.transcript}>
        <h1>{kind === "message" ? "Shared message" : "Shared chat"}</h1>
        <p className={styles.meta}>
          Read-only · {mode === "live" ? "Live" : "Snapshot"}
        </p>
        {messages.map((message, index) => (
          <article key={index}>
            <PublicMessage {...message} />
          </article>
        ))}
      </section>
    </Container>
  );
}
