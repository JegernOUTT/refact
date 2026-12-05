import React, { useState, useEffect } from "react";
import { ArrowLeft, Code, Info, SlidersHorizontal } from "lucide-react";
import { skipToken } from "@reduxjs/toolkit/query";
import {
  Button,
  FieldError,
  FieldSelect,
  FieldStack,
  FieldSwitch,
  FieldText,
  FieldTextarea,
  Icon,
  SegmentedControl,
} from "../../../components/ui";
import {
  useGetSkillQuery,
  useSaveSkillMutation,
  useValidateSkillMutation,
  type SkillDetail,
  type SkillAuthorDraft,
} from "../../../services/refact/extensions";
import { useGetDraftQuery } from "../../../services/refact/buddy";
import { StringListEditor } from "../../Customization/components/StringListEditor";
import { Spinner } from "../../../components/Spinner";
import { SkillAuthorEditorTests } from "./SkillAuthorEditorTests";
import { editSkillForm, readSkillForm } from "./skillEditorDocument";
import { BuddyDraftPreview } from "../../Buddy/BuddyDraftPreview";
import styles from "./SkillEditor.module.css";
import shell from "./editorShell.module.css";
import featureStyles from "../../featureUi.module.css";

type EditorView = "form" | "raw";

type SkillFormProps = {
  data: SkillDetail;
  onChange: (patch: Partial<SkillDetail>) => void;
  disabled: boolean;
};

const SkillForm: React.FC<SkillFormProps> = ({ data, onChange, disabled }) => {
  return (
    <div className={`${shell.formContainer} rf-stagger`}>
      <FieldStack
        label="Name"
        control={
          <FieldText value={data.name} onChange={(value) => value} disabled />
        }
      />

      <FieldStack
        label="Description"
        control={
          <FieldTextarea
            value={data.description}
            onChange={(description) => onChange({ description })}
            placeholder="Describe what this skill does..."
            disabled={disabled}
          />
        }
      />

      <div className={styles.switchRow}>
        <FieldStack
          label="User Invocable"
          control={
            <FieldSwitch
              checked={data.user_invocable}
              onChange={(user_invocable) => onChange({ user_invocable })}
              disabled={disabled}
            />
          }
        />
      </div>

      <FieldStack
        label="Argument Hint"
        control={
          <FieldText
            value={data.argument_hint}
            onChange={(argument_hint) => onChange({ argument_hint })}
            placeholder="e.g., [file_path]"
            disabled={disabled}
          />
        }
      />

      {!disabled && (
        <StringListEditor
          value={data.allowed_tools}
          onChange={(tools) => onChange({ allowed_tools: tools })}
          label="Allowed Tools"
          placeholder="Add tool..."
        />
      )}
      {disabled && data.allowed_tools.length > 0 && (
        <p>Allowed tools: {data.allowed_tools.join(", ")}</p>
      )}

      <FieldStack
        label="Model (optional)"
        control={
          <FieldText
            value={data.model ?? ""}
            onChange={(model) => onChange({ model: model || null })}
            placeholder="Leave blank to use default"
            disabled={disabled}
          />
        }
      />

      <FieldStack
        label="Context"
        control={
          <FieldSelect
            value={data.context ?? "none"}
            onChange={(value) =>
              onChange({ context: value === "none" ? null : value })
            }
            disabled={disabled}
            options={[
              { value: "none", label: "None" },
              { value: "inline", label: "Inline" },
              { value: "fork", label: "Fork (run in subagent)" },
            ]}
          />
        }
      />

      {data.context === "fork" && (
        <FieldStack
          label="Agent (optional)"
          control={
            <FieldText
              value={data.agent ?? ""}
              onChange={(agent) => onChange({ agent: agent || null })}
              placeholder="subagent"
              disabled={disabled}
            />
          }
        />
      )}

      <FieldStack
        label="Body"
        control={
          <textarea
            className={styles.bodyTextarea}
            value={data.body}
            onChange={(event) => onChange({ body: event.target.value })}
            placeholder="Markdown content for the skill..."
            disabled={disabled}
            spellCheck={false}
          />
        }
      />
    </div>
  );
};

function skillEditorError(error: unknown) {
  const data = (error as { data?: unknown } | null)?.data;
  const payload = data as { detail?: unknown; error?: unknown } | null;
  const detail = payload?.detail ?? payload?.error ?? data;
  return typeof detail === "string"
    ? detail
    : "Could not complete the skill action.";
}

type SkillEditorProps = {
  name: string;
  onBack: () => void;
  draftId?: string;
};

export const SkillEditor: React.FC<SkillEditorProps> = ({
  name,
  onBack,
  draftId,
}) => {
  const { currentData: data, isLoading, error } = useGetSkillQuery({ name });
  const {
    currentData: draft,
    isLoading: draftLoading,
    error: draftError,
  } = useGetDraftQuery(draftId ?? skipToken);
  const [saveSkill, { isLoading: isSaving }] = useSaveSkillMutation();
  const [view, setView] = useState<EditorView>("form");
  const [scratch, setScratch] = useState<string | null>(null);
  const [saveError, setSaveError] = useState<string | null>(null);
  const [approved, setApproved] = useState<{
    content: string;
    warnings: string[];
  } | null>(null);
  const [validateSkill, { isLoading: isValidating }] =
    useValidateSkillMutation();
  const [showTests, setShowTests] = useState(false);
  const draftExpired = draftError !== undefined;
  const rawContent =
    scratch ??
    (draft?.kind === "skill" ? draft.yaml_or_json : data?.raw_content ?? "");
  const localData = data ? readSkillForm(rawContent, data) : null;
  const validated = approved?.content === rawContent ? approved : null;
  const busy = isSaving || isValidating;
  const scope =
    data?.scope === "local" || data?.scope === "global"
      ? data.scope
      : data?.source === "global_refact"
        ? "global"
        : undefined;

  useEffect(() => {
    if (draft?.kind === "skill") setView("raw");
  }, [draft]);

  function changeContent(content: string) {
    setScratch(content);
    setApproved(null);
    setSaveError(null);
  }

  async function handleSave() {
    setSaveError(null);
    const body = { raw_content: rawContent, scope, draft_id: draftId };
    try {
      if (!validated) {
        const { warnings } = await validateSkill({ name, body }).unwrap();
        setApproved({ content: rawContent, warnings });
        return;
      }
      await saveSkill({ name, body }).unwrap();
      setApproved(null);
    } catch (error) {
      setSaveError(skillEditorError(error));
    }
  }

  if (isLoading || draftLoading) return <Spinner spinning />;
  if (!data && draft?.kind !== "skill") {
    return (
      <div
        className={`${featureStyles.callout} ${featureStyles.calloutDanger}`}
      >
        <Icon icon={Info} size="sm" tone="danger" />
        {error !== undefined ? "Failed to load skill" : "Loading..."}
      </div>
    );
  }

  if (draft && draft.kind !== "skill") {
    return (
      <div
        className={`${featureStyles.callout} ${featureStyles.calloutDanger}`}
      >
        <Icon icon={Info} size="sm" tone="danger" />
        Draft kind mismatch: expected skill draft
      </div>
    );
  }

  const isBuiltin = data?.source === "builtin_refact";
  const isReadOnly =
    data?.read_only ??
    (isBuiltin || data?.source.startsWith("plugin:") === true);
  const editorDraft: SkillAuthorDraft = isBuiltin
    ? { kind: "shipped" }
    : { kind: "raw", content: rawContent };
  const install = data?.installation;
  const origin = install?.requested;
  const upstream =
    origin?.canonical_reference ??
    origin?.repository ??
    origin?.url ??
    (origin?.owner
      ? `${origin.kind}: ${origin.owner}/${origin.repo ?? origin.slug ?? ""}`
      : undefined) ??
    (origin?.source_id
      ? `${origin.source_id}${origin.item_id ? ` / ${origin.item_id}` : ""}`
      : origin?.path ?? origin?.kind);
  const revision =
    install?.resolved.commit ??
    install?.resolved.version ??
    install?.resolved.source_digest ??
    install?.resolved.bundle_digest ??
    install?.tree_digest;

  return (
    <div className={`${shell.editorPanel} rf-enter`}>
      <Button
        variant="ghost"
        size="sm"
        onClick={onBack}
        className={shell.backToListBtn}
        leftIcon={ArrowLeft}
      >
        Back to list
      </Button>

      {draftExpired && (
        <div
          className={`${featureStyles.callout} ${featureStyles.calloutWarning}`}
        >
          <Icon icon={Info} size="sm" tone="warning" />
          Draft expired
        </div>
      )}

      {draft && <BuddyDraftPreview draft={draft} />}

      {isReadOnly && (
        <div
          className={`${featureStyles.callout} ${featureStyles.calloutAccent}`}
        >
          <Icon icon={Info} size="sm" tone="accent" />
          {isBuiltin
            ? "This skill is shipped with Refact and cannot be edited."
            : "This skill comes from a read-only compatibility source and cannot be edited here."}
        </div>
      )}

      <div className={shell.editorHeader}>
        <h2 className={shell.editorTitle}>{name}</h2>
        <div className={shell.editorActions}>
          {data && (
            <SegmentedControl
              aria-label="Editor view"
              className={shell.editorToggle}
              size="sm"
              value={view}
              onValueChange={(value) => setView(value as EditorView)}
              options={[
                {
                  value: "form",
                  label: <Icon icon={SlidersHorizontal} size="sm" />,
                  iconOnly: true,
                  ariaLabel: "Form editor",
                },
                {
                  value: "raw",
                  label: <Icon icon={Code} size="sm" />,
                  iconOnly: true,
                  ariaLabel: "Raw editor",
                },
              ]}
            />
          )}
          <Button
            type="button"
            size="sm"
            variant="soft"
            aria-expanded={showTests}
            onClick={() => setShowTests((open) => !open)}
            disabled={draftExpired && !!draftId}
          >
            {isBuiltin ? "Run tests" : "Compare draft"}
          </Button>
          {!isReadOnly && (
            <Button
              variant="primary"
              size="sm"
              onClick={() => void handleSave()}
              disabled={busy || draftExpired}
              loading={busy}
            >
              {validated ? "Save skill" : "Validate before saving"}
            </Button>
          )}
        </div>
      </div>

      {data && (
        <p>
          Source: {data.source_label ?? data.source}
          {data.scope && ` · Scope: ${data.scope}`}
        </p>
      )}
      {install && (
        <dl>
          <dt>Tracked source</dt>
          <dd>{upstream}</dd>
          <dt>Installed revision</dt>
          <dd>
            <code>{revision}</code>
          </dd>
          <dt>Installed</dt>
          <dd>
            <time dateTime={new Date(install.installed_at_ms).toISOString()}>
              {new Date(install.installed_at_ms).toLocaleString()}
            </time>
          </dd>
          <dt>Last updated</dt>
          <dd>
            <time dateTime={new Date(install.updated_at_ms).toISOString()}>
              {new Date(install.updated_at_ms).toLocaleString()}
            </time>
          </dd>
        </dl>
      )}
      {saveError && <FieldError>{saveError}</FieldError>}
      {validated && (
        <div role="status">
          <p>
            Validation passed. Confirm Save skill to write this exact draft.
          </p>
          {validated.warnings.length > 0 && (
            <ul>
              {validated.warnings.map((warning) => (
                <li key={warning}>{warning}</li>
              ))}
            </ul>
          )}
        </div>
      )}
      {view === "form" && !localData && (
        <p>
          Structured editing is not available for this frontmatter. The raw
          draft is unchanged.
        </p>
      )}

      {view === "form" && localData ? (
        <SkillForm
          data={localData}
          onChange={(patch) => changeContent(editSkillForm(rawContent, patch))}
          disabled={isReadOnly || busy}
        />
      ) : (
        <textarea
          className={shell.yamlEditor}
          value={rawContent}
          aria-label="Raw skill Markdown"
          onChange={(e) => changeContent(e.target.value)}
          disabled={isReadOnly || busy}
          spellCheck={false}
        />
      )}
      {showTests && (
        <SkillAuthorEditorTests
          name={name}
          draftId={draftId}
          draft={editorDraft}
          installedContent={data?.raw_content}
          shipped={isBuiltin}
        />
      )}
    </div>
  );
};
