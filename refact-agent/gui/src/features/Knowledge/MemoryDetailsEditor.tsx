import { useEffect, useState } from "react";
import { AlertTriangle, X } from "lucide-react";

import {
  Badge,
  Button,
  ButtonGroup,
  Dialog,
  FieldStack,
  FieldText,
  FieldTextarea,
  Icon,
  IconButton,
  Surface,
} from "../../components/ui";
import type { KnowledgeMemoRecord } from "../../services/refact/types";
import {
  type MemoryDetails,
  useDeleteMemoryMutation,
  useUpdateMemoryMutation,
} from "../../services/refact/knowledgeGraphApi";
import styles from "./MemoryDetailsEditor.module.css";

interface MemoryDetailsEditorProps {
  memory: (KnowledgeMemoRecord & MemoryDetails) | null;
  replacementTitle?: string;
  onMemoryUpdated?: () => void;
  onMemoryDeleted?: () => void;
  onMemoryRestored?: () => void;
}

interface DraftMemory {
  title: string;
  content: string;
  tags: string[];
  kind: string;
}

export function MemoryDetailsEditor({
  memory,
  replacementTitle,
  onMemoryUpdated,
  onMemoryDeleted,
  onMemoryRestored,
}: MemoryDetailsEditorProps) {
  const [draft, setDraft] = useState<DraftMemory>({
    title: "",
    content: "",
    tags: [],
    kind: "code",
  });
  const [isDirty, setIsDirty] = useState(false);
  const [isDeleteOpen, setIsDeleteOpen] = useState(false);
  const [errorMessage, setErrorMessage] = useState<string | null>(null);
  const [tagsInput, setTagsInput] = useState("");

  const [updateMemory, { isLoading: isSaving }] = useUpdateMemoryMutation();
  const [deleteMemory, { isLoading: isDeleting }] = useDeleteMemoryMutation();

  useEffect(() => {
    if (!memory) {
      setDraft({ title: "", content: "", tags: [], kind: "code" });
      setIsDirty(false);
      setErrorMessage(null);
      setTagsInput("");
    } else {
      setDraft({
        title: memory.title ?? "",
        content: memory.content,
        tags: memory.tags,
        kind: memory.kind ?? "code",
      });
      setIsDirty(false);
      setErrorMessage(null);
      setTagsInput(memory.tags.join(", "));
    }
  }, [memory]);

  const handleFieldChange = (
    field: keyof DraftMemory,
    value: string | string[],
  ) => {
    setDraft((prev) => ({ ...prev, [field]: value }));
    setIsDirty(true);
    setErrorMessage(null);
  };

  const parseTags = (input: string): string[] => {
    return input
      .split(/[,\n]/)
      .map((tag) => tag.trim())
      .filter((tag) => tag.length > 0)
      .filter((tag, index, self) => self.indexOf(tag) === index);
  };

  const handleTagsBlur = () => {
    const parsed = parseTags(tagsInput);
    handleFieldChange("tags", parsed);
  };

  const handleRemoveTag = (tagToRemove: string) => {
    const newTags = draft.tags.filter((tag) => tag !== tagToRemove);
    handleFieldChange("tags", newTags);
    setTagsInput(newTags.join(", "));
  };

  const handleSave = () => {
    if (
      !memory?.file_path ||
      !draft.title ||
      !draft.content ||
      isSaving ||
      isDeleting
    ) {
      return;
    }

    setErrorMessage(null);
    void updateMemory({
      file_path: memory.file_path,
      title: draft.title,
      content: draft.content,
      tags: draft.tags,
      kind: draft.kind,
      filenames: [memory.file_path],
    })
      .unwrap()
      .then(() => {
        setIsDirty(false);
        onMemoryUpdated?.();
      })
      .catch(() => {
        setErrorMessage("Failed to save memory");
      });
  };

  const handleRestore = () => {
    if (!memory?.file_path || !memory.can_restore || isSaving || isDeleting)
      return;

    setErrorMessage(null);
    void updateMemory({
      file_path: memory.file_path,
      status: "active",
      auto_link: false,
    })
      .unwrap()
      .then(() => onMemoryRestored?.())
      .catch(() => setErrorMessage("Failed to restore memory"));
  };

  const handleDelete = (archive: boolean) => {
    if (!memory?.file_path || isDeleting || isSaving) return;

    setErrorMessage(null);
    void deleteMemory({
      file_path: memory.file_path,
      archive,
    })
      .unwrap()
      .then(() => {
        setIsDeleteOpen(false);
        onMemoryDeleted?.();
      })
      .catch(() => {
        setErrorMessage(
          archive ? "Failed to archive memory" : "Failed to delete memory",
        );
      });
  };

  if (!memory) {
    return (
      <Surface className={styles.container} radius="none" animated>
        <p className={styles.emptyState}>No memory selected</p>
      </Surface>
    );
  }

  const canSave = Boolean(
    memory.file_path && isDirty && draft.title && draft.content,
  );
  const canDelete = Boolean(memory.file_path);
  const superseded = Boolean(memory.superseded_by);
  const evidence = [
    ["Source trajectory", memory.source_trajectory_id],
    [
      "Source chat",
      memory.source_chat_id !== memory.source_trajectory_id &&
        memory.source_chat_id,
    ],
    ["Messages (zero-based)", memory.source_message_range],
    [
      "Superseded by",
      replacementTitle
        ? `${replacementTitle} (${memory.superseded_by})`
        : memory.superseded_by,
    ],
    ["Reason", memory.supersession_reason],
  ] as const;

  return (
    <Surface className={styles.container} radius="none" animated>
      <div className={styles.scrollArea}>
        {evidence.map(([label, value]) =>
          value ? (
            <FieldStack key={label} label={label}>
              <Surface
                className={styles.readOnlyValue}
                radius="control"
                variant="glass"
              >
                {value}
              </Surface>
            </FieldStack>
          ) : null,
        )}
        {!superseded && memory.can_undo_creation && (
          <FieldStack
            label="Undo creation"
            helper="Archive this memory to remove it from search without deleting the file."
          >
            <Button
              variant="soft"
              onClick={() => handleDelete(true)}
              disabled={!canDelete || isDirty || isSaving || isDeleting}
            >
              Undo creation (archive)
            </Button>
          </FieldStack>
        )}
        <FieldStack
          label={
            <>
              TITLE{" "}
              {isDirty ? (
                <span className={styles.dirtyIndicator}>●</span>
              ) : null}
            </>
          }
        >
          <FieldText
            value={draft.title}
            readOnly={superseded}
            onChange={(value) => handleFieldChange("title", value)}
            placeholder="Untitled"
            className={styles.input}
          />
        </FieldStack>

        <FieldStack label="KIND">
          <Surface
            className={styles.readOnlyValue}
            radius="control"
            variant="glass"
          >
            {draft.kind}
          </Surface>
        </FieldStack>

        <FieldStack label="CREATED">
          <Surface
            className={styles.readOnlyValue}
            radius="control"
            variant="glass"
          >
            {memory.created ?? "—"}
          </Surface>
        </FieldStack>

        <FieldStack label="TAGS">
          {draft.tags.length > 0 ? (
            <div className={styles.tagsContainer}>
              {draft.tags.map((tag) => (
                <Badge key={tag} tone="accent" className={styles.tag}>
                  {tag}
                  {!superseded && (
                    <IconButton
                      className={styles.tagRemove}
                      icon={X}
                      size="sm"
                      variant="plain"
                      onClick={() => handleRemoveTag(tag)}
                      aria-label={`Remove ${tag}`}
                    />
                  )}
                </Badge>
              ))}
            </div>
          ) : null}
          {!superseded && (
            <FieldText
              value={tagsInput}
              onChange={setTagsInput}
              onBlur={handleTagsBlur}
              placeholder="comma, separated, tags"
              className={styles.input}
            />
          )}
        </FieldStack>

        <FieldStack label="FILE PATH">
          <Surface
            className={styles.readOnlyValue}
            radius="control"
            variant="glass"
          >
            {memory.file_path ?? (
              <span className={styles.warning}>
                <Icon icon={AlertTriangle} size="sm" tone="warning" /> This
                memory has no file path and cannot be edited
              </span>
            )}
          </Surface>
        </FieldStack>

        <FieldStack label="CONTENT">
          <FieldTextarea
            value={draft.content}
            readOnly={superseded}
            onChange={(value) => handleFieldChange("content", value)}
            className={styles.textarea}
            placeholder="Memory content..."
          />
        </FieldStack>
      </div>

      {errorMessage ? (
        <p className={styles.warning} role="alert">
          {errorMessage}
        </p>
      ) : null}

      <div className={styles.actions}>
        {superseded ? (
          <Button
            className={styles.actionButton}
            onClick={handleRestore}
            disabled={
              !memory.file_path || !memory.can_restore || isSaving || isDeleting
            }
            loading={isSaving}
            variant="primary"
          >
            Restore memory
          </Button>
        ) : (
          <>
            <Button
              className={styles.actionButton}
              onClick={handleSave}
              disabled={!canSave || isSaving || isDeleting}
              loading={isSaving}
              variant="primary"
            >
              Save
            </Button>
            <Button
              className={styles.actionButton}
              variant="danger"
              onClick={() => setIsDeleteOpen(true)}
              disabled={!canDelete || isSaving || isDeleting}
              loading={isDeleting}
            >
              Delete
            </Button>
          </>
        )}
      </div>

      {isDeleteOpen ? (
        <Dialog open={isDeleteOpen} onOpenChange={setIsDeleteOpen}>
          <Dialog.Content maxWidth="420px">
            <Dialog.Title>Delete Memory</Dialog.Title>
            <div className={styles.dialogBody}>
              <p>What would you like to do?</p>
              <ButtonGroup className={styles.dialogActions}>
                <Button
                  variant="ghost"
                  onClick={() => setIsDeleteOpen(false)}
                  disabled={isDeleting}
                >
                  Cancel
                </Button>
                <Button
                  variant="soft"
                  onClick={() => handleDelete(true)}
                  loading={isDeleting}
                >
                  Archive
                </Button>
                <Button
                  variant="danger"
                  onClick={() => handleDelete(false)}
                  loading={isDeleting}
                >
                  Permanently Delete
                </Button>
              </ButtonGroup>
            </div>
          </Dialog.Content>
        </Dialog>
      ) : null}
    </Surface>
  );
}
