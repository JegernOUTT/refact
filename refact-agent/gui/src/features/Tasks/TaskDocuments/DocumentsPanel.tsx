import React, { useCallback, useMemo, useRef, useState } from "react";
import classNames from "classnames";
import { Clock, Pencil, Pin, Plus, Trash2 } from "lucide-react";
import { Markdown } from "../../../components/Markdown";
import { Checkbox } from "../../../components/Checkbox";
import {
  Badge,
  Button,
  Dialog,
  ErrorState,
  Flex,
  IconButton,
  Popover,
  Select,
  Spinner,
  Surface,
  Text,
  Tooltip,
} from "../../../components/ui";
import type { BadgeTone } from "../../../components/ui";
import {
  COLLAPSE_ANIMATION_MS,
  useDelayedUnmount,
} from "../../../components/shared/useDelayedUnmount";
import { DocumentEditor } from "./DocumentEditor";
import { skipToken } from "@reduxjs/toolkit/query";
import { useAppSelector } from "../../../hooks/useAppSelector";
import { getEngineEndpointIdentity } from "../../../services/refact/apiUrl";
import {
  type TaskDocumentSummary,
  useDeleteTaskDocumentMutation,
  taskDocumentsApi,
  useTaskDocuments,
  usePinTaskDocumentMutation,
} from "../../../services/refact/taskDocumentsApi";
import {
  DOCUMENT_KINDS,
  documentKindColor,
} from "../../../services/refact/taskKinds";
import styles from "./TaskDocuments.module.css";

const ALL_VALUE = "all";

function formatUpdatedAt(value: string): string {
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return value;
  return date.toLocaleString(undefined, {
    month: "short",
    day: "numeric",
    hour: "2-digit",
    minute: "2-digit",
  });
}

function badgeTone(color: ReturnType<typeof documentKindColor>): BadgeTone {
  if (color === "red") return "danger";
  if (color === "amber") return "warning";
  if (color === "gray") return "muted";
  if (color === "green" || color === "teal") return "success";
  return "accent";
}

type DocumentRowProps = {
  document: TaskDocumentSummary;
  isExpanded: boolean;
  expandedContent?: string;
  isExpandedLoading: boolean;
  isExpandedError: boolean;
  isExpandedStale: boolean;
  onReloadExpanded: () => void;
  isActionPending: boolean;
  hasDeleteError: boolean;
  onToggleExpand: () => void;
  onPin: (slug: string, pinned: boolean) => void | Promise<void>;
  onEdit: (slug: string) => void;
  onHistory: (slug: string) => void;
  onDelete: (slug: string) => Promise<boolean>;
};

const DocumentRow: React.FC<DocumentRowProps> = ({
  document,
  isExpanded,
  expandedContent,
  isExpandedLoading,
  isExpandedError,
  isExpandedStale,
  onReloadExpanded,
  isActionPending,
  hasDeleteError,
  onToggleExpand,
  onPin,
  onEdit,
  onHistory,
  onDelete,
}) => {
  const pinned = document.pinned;
  const [deleteOpen, setDeleteOpen] = useState(false);
  const { shouldRender, isAnimatingOpen } = useDelayedUnmount(
    isExpanded,
    COLLAPSE_ANIMATION_MS,
  );
  const lastExpandedContent = React.useRef<string | undefined>(expandedContent);
  if (expandedContent !== undefined) {
    lastExpandedContent.current = expandedContent;
  }
  const renderedExpandedContent =
    expandedContent ?? (!isExpanded ? lastExpandedContent.current : undefined);

  return (
    <Surface
      animated="rise"
      className={classNames(styles.row, pinned && styles.rowPinned)}
      data-testid={`document-row-${document.slug}`}
      onClick={onToggleExpand}
      radius="card"
      variant="plain"
    >
      <Flex justify="between" align="start" gap="2" className={styles.rowTop}>
        <Flex align="center" gap="2" wrap="wrap" className={styles.rowHeader}>
          <Tooltip content={pinned ? "Unpin" : "Pin"}>
            <IconButton
              size="sm"
              variant="plain"
              aria-label={pinned ? "Unpin" : "Pin"}
              icon={Pin}
              disabled={isActionPending}
              className={classNames(
                styles.rowIconButton,
                pinned && styles.iconButtonPinned,
              )}
              onClick={(e) => {
                e.stopPropagation();
                void onPin(document.slug, !pinned);
              }}
            />
          </Tooltip>
          <Badge
            tone={badgeTone(documentKindColor(document.kind))}
            data-testid={`kind-badge-${document.slug}`}
          >
            {document.kind}
          </Badge>
          <Text weight="bold" size="2" className={styles.rowTitle}>
            {document.name}
          </Text>
          <Text size="1" className={styles.mutedText}>
            v{document.version}
          </Text>
          <Text size="1" className={styles.mutedText}>
            {formatUpdatedAt(document.updated_at)}
          </Text>
        </Flex>

        <Flex gap="1" align="center" className={styles.rowControls}>
          <Tooltip content="Edit">
            <IconButton
              size="sm"
              variant="plain"
              aria-label="Edit"
              icon={Pencil}
              disabled={isActionPending}
              className={styles.rowIconButton}
              onClick={(e) => {
                e.stopPropagation();
                onEdit(document.slug);
              }}
            />
          </Tooltip>
          <Tooltip content="History">
            <IconButton
              size="sm"
              variant="plain"
              aria-label="History"
              icon={Clock}
              className={styles.rowIconButton}
              onClick={(e) => {
                e.stopPropagation();
                onHistory(document.slug);
              }}
            />
          </Tooltip>
          <Popover
            open={deleteOpen}
            onOpenChange={(open) => {
              if (!isActionPending) setDeleteOpen(open);
            }}
          >
            <Tooltip content="Delete">
              <Popover.Trigger asChild>
                <IconButton
                  size="sm"
                  variant="plain"
                  aria-label="Delete"
                  icon={Trash2}
                  disabled={isActionPending}
                  className={classNames(
                    styles.rowIconButton,
                    styles.dangerIcon,
                  )}
                  onClick={(e) => e.stopPropagation()}
                />
              </Popover.Trigger>
            </Tooltip>
            <Popover.Content className={styles.confirmPopover}>
              <Flex
                direction="column"
                gap="3"
                onClick={(event) => event.stopPropagation()}
              >
                <Text size="2">Delete this document?</Text>
                {hasDeleteError && (
                  <ErrorState title="Delete failed. Please try again or cancel." />
                )}
                <Flex gap="2" wrap="wrap">
                  <Button
                    size="sm"
                    variant="danger"
                    disabled={isActionPending}
                    onClick={() => {
                      void onDelete(document.slug).then((deleted) => {
                        if (deleted) setDeleteOpen(false);
                      });
                    }}
                  >
                    Confirm delete
                  </Button>
                  <Popover.Close asChild>
                    <Button
                      size="sm"
                      variant="plain"
                      disabled={isActionPending}
                    >
                      Cancel
                    </Button>
                  </Popover.Close>
                </Flex>
              </Flex>
            </Popover.Content>
          </Popover>
        </Flex>
      </Flex>

      {shouldRender && (
        <div
          className="rf-expand-grid"
          data-open={isAnimatingOpen}
          data-state={isAnimatingOpen ? "open" : "closed"}
        >
          <div className={styles.content}>
            {isExpanded && isExpandedStale && (
              <Flex gap="2" align="center" wrap="wrap" role="status">
                <Text size="2">A newer document version is available.</Text>
                {!isExpandedError && (
                  <Button
                    variant="soft"
                    disabled={isExpandedLoading}
                    onClick={(event) => {
                      event.stopPropagation();
                      onReloadExpanded();
                    }}
                  >
                    Reload content
                  </Button>
                )}
              </Flex>
            )}
            {isExpandedError ? (
              <ErrorState
                title={`Failed to load document ${document.slug}.`}
                retry={
                  <Button
                    variant="soft"
                    disabled={isExpandedLoading}
                    onClick={(event) => {
                      event.stopPropagation();
                      onReloadExpanded();
                    }}
                  >
                    Retry content
                  </Button>
                }
              />
            ) : isExpandedLoading ? (
              <div className={styles.inlineLoading}>
                <Spinner size="sm" />
              </div>
            ) : renderedExpandedContent !== undefined ? (
              <Markdown canHaveInteractiveElements={false}>
                {renderedExpandedContent}
              </Markdown>
            ) : (
              <Text size="2" className={styles.mutedText}>
                Document content is unavailable.
              </Text>
            )}
          </div>
        </div>
      )}
    </Surface>
  );
};

type DocumentsPanelProps = {
  taskId: string;
};

export const DocumentsPanel: React.FC<DocumentsPanelProps> = ({ taskId }) => {
  const endpoint = useAppSelector((state) =>
    getEngineEndpointIdentity(state.config),
  );
  return (
    <ScopedDocumentsPanel
      key={JSON.stringify([endpoint, taskId])}
      taskId={taskId}
    />
  );
};

const ScopedDocumentsPanel: React.FC<DocumentsPanelProps> = ({ taskId }) => {
  const [kindFilter, setKindFilter] = useState<string>(ALL_VALUE);
  const [pinnedOnly, setPinnedOnly] = useState(false);
  const [expandedSlug, setExpandedSlug] = useState<string | null>(null);
  const [editorOpen, setEditorOpen] = useState(false);
  const [editorMode, setEditorMode] = useState<"create" | "edit">("create");
  const [editorSlug, setEditorSlug] = useState<string | undefined>(undefined);
  const [historyOpen, setHistoryOpen] = useState(false);
  const [historySlug, setHistorySlug] = useState<string | null>(null);
  const [selectedHistoryVersion, setSelectedHistoryVersion] = useState<
    number | null
  >(null);

  const [historyBasis, setHistoryBasis] = useState<TaskDocumentSummary>();
  const [pendingPin, setPendingPin] = useState<{
    slug: string;
    pinned: boolean;
  }>();
  const {
    data,
    error,
    isFetching,
    isError,
    refetch: resetDocuments,
  } = useTaskDocuments(taskId);
  const accessDenied =
    error?.code === "unauthorized" || error?.code === "revoked";
  const [getContent] =
    taskDocumentsApi.endpoints.getTaskDocument.useLazyQuerySubscription();
  const [getEditorContent] =
    taskDocumentsApi.endpoints.getTaskDocument.useLazyQuerySubscription();
  const [getHistoricalContent] =
    taskDocumentsApi.endpoints.getTaskDocument.useLazyQuerySubscription();
  const [getHistory] =
    taskDocumentsApi.endpoints.getTaskDocumentHistory.useLazyQuerySubscription();

  const {
    currentData: expandedDoc,
    isFetching: isExpandedFetching,
    isError: isExpandedError,
    isUninitialized: isExpandedUninitialized,
  } = taskDocumentsApi.endpoints.getTaskDocument.useQueryState(
    expandedSlug ? { taskId, slug: expandedSlug } : skipToken,
  );

  const {
    currentData: historyData,
    isFetching: isHistoryFetching,
    isError: isHistoryError,
    isUninitialized: isHistoryUninitialized,
  } = taskDocumentsApi.endpoints.getTaskDocumentHistory.useQueryState(
    historyOpen && historySlug ? { taskId, slug: historySlug } : skipToken,
  );

  const {
    currentData: selectedHistoryDoc,
    isFetching: isHistoryDocFetching,
    isError: isHistoryDocError,
    isUninitialized: isHistoryDocUninitialized,
  } = taskDocumentsApi.endpoints.getTaskDocument.useQueryState(
    historyOpen && historySlug && selectedHistoryVersion !== null
      ? { taskId, slug: historySlug, version: selectedHistoryVersion }
      : skipToken,
  );
  const currentHistoryDoc =
    selectedHistoryDoc?.slug === historySlug &&
    selectedHistoryDoc.version === selectedHistoryVersion
      ? selectedHistoryDoc
      : undefined;

  const historyRows = historyData?.history;
  const historySummary = data?.documents.find(
    (doc) => doc.slug === historySlug,
  );
  const editorSummary = data?.documents.find((doc) => doc.slug === editorSlug);
  const isHistoryStale = Boolean(
    historyData &&
      data &&
      (historySummary?.version !== historyBasis?.version ||
        historySummary?.created_at !== historyBasis?.created_at),
  );

  const reloadHistory = () => {
    if (!historySlug) return;
    setHistoryBasis(historySummary);
    void getHistory({ taskId, slug: historySlug });
  };

  const loadHistoricalContent = (version: number, force = false) => {
    if (!historySlug) return;
    setSelectedHistoryVersion(version);
    void getHistoricalContent({ taskId, slug: historySlug, version }, !force);
  };

  const closeHistory = useCallback(() => {
    setHistoryOpen(false);
    setSelectedHistoryVersion(null);
  }, []);

  const handleHistoryOpenChange = useCallback(
    (open: boolean) => {
      if (!open) {
        closeHistory();
      } else {
        setHistoryOpen(true);
      }
    },
    [closeHistory],
  );

  const [pinDocument] = usePinTaskDocumentMutation();
  const [deleteDocument] = useDeleteTaskDocumentMutation();
  const actionPending = useRef(false);
  const [isActionPending, setIsActionPending] = useState(false);
  const [actionError, setActionError] = useState<{
    taskId: string;
    slug: string;
    action: "pin" | "delete";
    message: string;
  } | null>(null);

  const sorted = useMemo(() => {
    return (data?.documents ?? [])
      .map((doc) =>
        pendingPin?.slug === doc.slug
          ? { ...doc, pinned: pendingPin.pinned }
          : doc,
      )
      .sort((a, b) => {
        if (a.pinned !== b.pinned) return a.pinned ? -1 : 1;
        return b.updated_at.localeCompare(a.updated_at);
      });
  }, [data?.documents, pendingPin]);

  const visible = useMemo(() => {
    return sorted.filter((doc) => {
      if (kindFilter !== ALL_VALUE && doc.kind !== kindFilter) return false;
      if (pinnedOnly && !doc.pinned) return false;
      return true;
    });
  }, [sorted, kindFilter, pinnedOnly]);

  const handleToggleExpand = (slug: string) => {
    if (expandedSlug === slug) {
      setExpandedSlug(null);
    } else {
      void getContent({ taskId, slug });
      setExpandedSlug(slug);
    }
  };

  const handlePin = useCallback(
    async (slug: string, pinned: boolean) => {
      if (actionPending.current) return;
      actionPending.current = true;
      setIsActionPending(true);
      setActionError(null);
      setPendingPin({ slug, pinned });
      try {
        await pinDocument({ taskId, slug, pinned }).unwrap();
      } catch {
        setActionError({
          taskId,
          slug,
          action: "pin",
          message: `Failed to ${
            pinned ? "pin" : "unpin"
          } document ${slug} in task ${taskId}. Please try again.`,
        });
      } finally {
        setPendingPin(undefined);
        actionPending.current = false;
        setIsActionPending(false);
      }
    },
    [pinDocument, taskId],
  );

  const handleEdit = (slug: string) => {
    void getEditorContent({ taskId, slug });
    setEditorSlug(slug);
    setEditorMode("edit");
    setEditorOpen(true);
  };

  const handleHistory = (slug: string) => {
    setHistoryBasis(data?.documents.find((doc) => doc.slug === slug));
    void getHistory({ taskId, slug });
    setHistorySlug(slug);
    setSelectedHistoryVersion(null);
    setHistoryOpen(true);
  };

  const handleDelete = useCallback(
    async (slug: string) => {
      if (actionPending.current) return false;
      actionPending.current = true;
      setIsActionPending(true);
      setActionError(null);
      try {
        await deleteDocument({ taskId, slug }).unwrap();
        return true;
      } catch {
        setActionError({
          taskId,
          slug,
          action: "delete",
          message: `Failed to delete document ${slug} in task ${taskId}. Please try again.`,
        });
        return false;
      } finally {
        actionPending.current = false;
        setIsActionPending(false);
      }
    },
    [deleteDocument, taskId],
  );

  const handleNewDocument = useCallback(() => {
    setEditorSlug(undefined);
    setEditorMode("create");
    setEditorOpen(true);
  }, []);

  return (
    <div className={`${styles.root} rf-enter`}>
      <Text size="2" className={styles.mutedText}>
        Reference documents only. The task goal and its attached plan are the
        authority; editing a document does not update them.
      </Text>
      <Flex justify="between" align="center" gap="2" className={styles.header}>
        <Text weight="bold" size="3">
          {data ? (
            <>
              {visible.length !== sorted.length && `${visible.length} of `}
              {sorted.length} {sorted.length === 1 ? "document" : "documents"}
            </>
          ) : (
            "Documents"
          )}
        </Text>
        <Button
          size="sm"
          variant="soft"
          leftIcon={Plus}
          disabled={isActionPending || accessDenied}
          onClick={handleNewDocument}
        >
          New
        </Button>
        {isActionPending && <Spinner size="sm" label="Updating document" />}
      </Flex>

      <Surface
        animated="rise"
        className={styles.filters}
        radius="card"
        variant="glass"
      >
        <Flex gap="2" align="center" className={styles.filterRow} wrap="wrap">
          <Select value={kindFilter} onValueChange={setKindFilter}>
            <Select.Trigger
              aria-label="Kind filter"
              className={styles.filterControl}
            />
            <Select.Content>
              <Select.Item value={ALL_VALUE}>All kinds</Select.Item>
              {DOCUMENT_KINDS.map((k) => (
                <Select.Item key={k} value={k}>
                  {k}
                </Select.Item>
              ))}
            </Select.Content>
          </Select>
          <Checkbox
            checked={pinnedOnly}
            onCheckedChange={(v) => setPinnedOnly(v === true)}
          >
            Pinned only
          </Checkbox>
          {isFetching && <Spinner size="sm" />}
        </Flex>
      </Surface>

      {(isError || (!isFetching && !data)) && (
        <ErrorState
          title="Failed to load documents."
          variant="compact"
          className={styles.errorState}
          retry={
            <Button
              variant="soft"
              disabled={isFetching}
              onClick={resetDocuments}
            >
              Retry documents
            </Button>
          }
        />
      )}

      {actionError?.taskId === taskId && (
        <ErrorState
          title={actionError.message}
          variant="compact"
          className={styles.errorState}
        />
      )}

      <Flex direction="column" gap="2" className={`${styles.list} rf-stagger`}>
        {isFetching && !data ? (
          <div className={styles.loadingState}>
            <Spinner />
          </div>
        ) : visible.length > 0 ? (
          visible.map((doc) => (
            <DocumentRow
              key={`${taskId}:${doc.slug}`}
              document={doc}
              isExpanded={expandedSlug === doc.slug}
              expandedContent={
                expandedSlug === doc.slug && expandedDoc?.slug === doc.slug
                  ? expandedDoc.content
                  : undefined
              }
              isExpandedLoading={
                expandedSlug === doc.slug && isExpandedFetching
              }
              isExpandedError={
                expandedSlug === doc.slug &&
                (isExpandedError || isExpandedUninitialized)
              }
              isExpandedStale={Boolean(
                expandedSlug === doc.slug &&
                  expandedDoc &&
                  (doc.version > expandedDoc.version ||
                    doc.created_at !== expandedDoc.created_at),
              )}
              onReloadExpanded={() =>
                void getContent({ taskId, slug: doc.slug })
              }
              isActionPending={isActionPending}
              hasDeleteError={
                actionError?.taskId === taskId &&
                actionError.slug === doc.slug &&
                actionError.action === "delete"
              }
              onToggleExpand={() => handleToggleExpand(doc.slug)}
              onPin={handlePin}
              onEdit={handleEdit}
              onHistory={handleHistory}
              onDelete={handleDelete}
            />
          ))
        ) : data ? (
          <Text as="div" className={styles.emptyState}>
            {sorted.length === 0
              ? "No documents yet. Click + New to create a reference document."
              : "No documents match the current filters."}
          </Text>
        ) : null}
      </Flex>

      <DocumentEditor
        taskId={taskId}
        mode={editorMode}
        slug={editorSlug}
        summary={editorSummary}
        documentMissing={Boolean(data && editorSlug && !editorSummary)}
        open={editorOpen && !accessDenied}
        onOpenChange={setEditorOpen}
      />

      <Dialog
        open={historyOpen && !accessDenied}
        onOpenChange={handleHistoryOpenChange}
      >
        <Dialog.Content
          className={styles.historyDialog}
          maxHeight="calc(100dvh - var(--rf-space-5))"
          maxWidth="760px"
        >
          <Dialog.Title>History: {historySlug}</Dialog.Title>
          <Flex gap="3" className={styles.historyBody}>
            <Flex direction="column" gap="2" className={styles.historyList}>
              {isHistoryStale && (
                <Flex direction="column" gap="2" role="status">
                  <Text size="2">Document history has changed.</Text>
                  {!isHistoryError && (
                    <Button
                      variant="soft"
                      disabled={isHistoryFetching}
                      onClick={reloadHistory}
                    >
                      Reload history
                    </Button>
                  )}
                </Flex>
              )}
              {isHistoryError || isHistoryUninitialized ? (
                <ErrorState
                  title={`Failed to load history for ${historySlug ?? ""}.`}
                  retry={
                    <Button
                      variant="soft"
                      disabled={isHistoryFetching}
                      onClick={reloadHistory}
                    >
                      Retry history
                    </Button>
                  }
                />
              ) : isHistoryFetching && historyRows === undefined ? (
                <div className={styles.inlineLoading}>
                  <Spinner size="sm" />
                </div>
              ) : historyRows?.length ? (
                historyRows.map((entry) => (
                  <button
                    key={entry.version}
                    type="button"
                    className={classNames(
                      styles.historyVersionButton,
                      "rf-pressable",
                      selectedHistoryVersion === entry.version &&
                        styles.historyVersionButtonActive,
                    )}
                    onClick={() => loadHistoricalContent(entry.version)}
                  >
                    <Text size="2" weight="medium" as="span">
                      v{entry.version}
                    </Text>
                    <Text size="1" as="span" className={styles.mutedText}>
                      {formatUpdatedAt(entry.updated_at)}
                    </Text>
                  </button>
                ))
              ) : (
                <Text size="2" className={styles.mutedText}>
                  No history available.
                </Text>
              )}
            </Flex>
            <Surface
              className={styles.historyContent}
              radius="card"
              variant="glass"
            >
              {selectedHistoryVersion === null ? (
                <Text size="2" className={styles.mutedText}>
                  Select a version to view its content.
                </Text>
              ) : isHistoryDocError || isHistoryDocUninitialized ? (
                <ErrorState
                  title={`Failed to load historical content for ${
                    historySlug ?? ""
                  } v${selectedHistoryVersion}.`}
                  retry={
                    <Button
                      variant="soft"
                      disabled={isHistoryDocFetching}
                      onClick={() =>
                        loadHistoricalContent(selectedHistoryVersion, true)
                      }
                    >
                      Retry historical content
                    </Button>
                  }
                />
              ) : isHistoryDocFetching ? (
                <div className={styles.inlineLoading}>
                  <Spinner size="sm" />
                </div>
              ) : currentHistoryDoc ? (
                <Markdown canHaveInteractiveElements={false}>
                  {currentHistoryDoc.content}
                </Markdown>
              ) : (
                <Text size="2" className={styles.mutedText}>
                  Historical content is unavailable.
                </Text>
              )}
            </Surface>
          </Flex>
          <Flex justify="end">
            <Dialog.Close asChild>
              <Button size="sm" variant="soft">
                Close
              </Button>
            </Dialog.Close>
          </Flex>
        </Dialog.Content>
      </Dialog>
    </div>
  );
};

export default DocumentsPanel;
