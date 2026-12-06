import { useId, useState } from "react";
import { skipToken } from "@reduxjs/toolkit/query";
import { Button, FieldText, Text } from "../../../components/ui";
import { useGetSkillLoadDiagnosticsQuery } from "../../../services/refact/extensions";
import { SkillLoadDiagnosticsPanel } from "./SkillLoadDiagnosticsPanel";
import styles from "./SkillLoadDiagnosticsPanel.module.css";

export function SkillLoadDiagnosticsLookup({
  chatId,
  initialName,
}: {
  chatId?: string | null;
  initialName: string;
}) {
  const inputId = useId();
  const [input, setInput] = useState(initialName);
  const [name, setName] = useState("");
  const query = useGetSkillLoadDiagnosticsQuery(
    chatId && name ? { chatId, name } : skipToken,
    { refetchOnMountOrArgChange: true },
  );
  const valid = input.trim().length > 0 && input.trim().length <= 256;

  return (
    <details className={styles.panel}>
      <summary>Why didn’t this skill load?</summary>
      {!chatId ? (
        <Text as="p">Open a chat to check its skill loading diagnostics.</Text>
      ) : (
        <form
          onSubmit={(event) => {
            event.preventDefault();
            if (!valid) return;
            const next = input.trim();
            if (next === name) void query.refetch();
            else setName(next);
          }}
        >
          <label htmlFor={inputId}>Skill ID in the current chat</label>
          <FieldText id={inputId} value={input} onChange={setInput} />
          <Button type="submit" disabled={!valid || query.isFetching}>
            Check skill
          </Button>
          {query.isFetching && <Text role="status">Checking skill…</Text>}
          {query.isError && (
            <Text role="alert">
              Could not check this skill. Check its ID and make sure the chat is
              still open.
            </Text>
          )}
          {!query.isFetching && !query.isError && query.currentData && (
            <>
              <SkillLoadDiagnosticsPanel
                skillName={name}
                diagnostics={query.currentData.diagnostics}
              />
              {query.currentData.truncated && (
                <Text as="p">Only the first matching sources are shown.</Text>
              )}
            </>
          )}
        </form>
      )}
    </details>
  );
}
