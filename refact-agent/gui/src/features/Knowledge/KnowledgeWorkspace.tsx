import { useEffect, useMemo, useRef, useState } from "react";
import { X } from "lucide-react";

import {
  Button,
  ErrorState,
  FieldError,
  IconButton,
  LoadingState,
  Select,
  Sheet,
  Surface,
  Tabs,
} from "../../components/ui";
import {
  knowledgeGraphApi,
  type MemoryDetails,
  type MemoryNode,
  useGetKnowledgeGraphQuery,
  useRelinkMemoriesMutation,
} from "../../services/refact/knowledgeGraphApi";
import type { KnowledgeMemoRecord } from "../../services/refact/types";
import { useAppDispatch } from "../../hooks/useAppDispatch";
import { useAppSelector } from "../../hooks/useAppSelector";
import { useAccountNavigation } from "../Users/AccountNavigation";
import { selectHost } from "../Config/configSlice";
import { KnowledgeGraphView } from "./KnowledgeGraphView";
import { isActiveKnowledgeDocNode } from "./knowledgeGraphFilters";
import { MemoryDetailsEditor } from "./MemoryDetailsEditor";
import { MemoryListView } from "./MemoryListView";
import { MemoryTagFilter } from "./MemoryTagFilter";
import styles from "./KnowledgeWorkspace.module.css";

type KnowledgeTab = "memories" | "graph" | "superseded";
type MemorySortKey = "date" | "kind" | "title" | "tagCount";

const sortLabels: Record<MemorySortKey, string> = {
  date: "Updated/Created",
  kind: "Kind",
  title: "Title",
  tagCount: "Tag count",
};

function nodeToRecord(
  node: MemoryNode,
  details: MemoryDetails = { content: "" },
) {
  return {
    ...details,
    memid: node.id,
    tags: node.tags ?? [],
    has_source: node.has_source,
    title: node.title ?? node.label,
    kind: node.kind ?? node.node_type.replace("doc_", ""),
    file_path: node.file_path,
    created: node.created,
  };
}

function timestampValue(value: string | undefined): number {
  if (!value) return 0;
  const timestamp = Date.parse(value);
  return Number.isNaN(timestamp) ? 0 : timestamp;
}

function compareText(left: string | undefined, right: string | undefined) {
  return (left ?? "").localeCompare(right ?? "", undefined, {
    sensitivity: "base",
  });
}

function memoryMatchesTags(
  memory: KnowledgeMemoRecord,
  selectedTags: Set<string>,
) {
  if (selectedTags.size === 0) return true;
  return [...selectedTags].every((tag) => memory.tags.includes(tag));
}

function sortMemories(memories: KnowledgeMemoRecord[], sortKey: MemorySortKey) {
  return [...memories].sort((left, right) => {
    switch (sortKey) {
      case "date":
        return timestampValue(right.created) - timestampValue(left.created);
      case "kind":
        return (
          compareText(left.kind, right.kind) ||
          compareText(left.title, right.title)
        );
      case "title":
        return compareText(left.title, right.title);
      case "tagCount":
        return (
          right.tags.length - left.tags.length ||
          compareText(left.title, right.title)
        );
    }
  });
}

function ProjectedMemoryDetails({ node }: { node: MemoryNode }) {
  const hasContent = Boolean(node.content?.trim());
  return (
    <div className={styles.projectedDetails}>
      {node.kind && <div>Kind: {node.kind}</div>}
      {node.tags && node.tags.length > 0 && (
        <div>Tags: {node.tags.join(", ")}</div>
      )}
      {node.created && <div>Created: {node.created}</div>}
      {node.file_path && <div>File: {node.file_path}</div>}
      <Sheet.Description>
        {hasContent
          ? "Content from the knowledge graph"
          : "Full content is unavailable in this view."}
      </Sheet.Description>
      {hasContent && (
        <div className={styles.projectedContent}>{node.content}</div>
      )}
    </div>
  );
}

export function KnowledgeWorkspace() {
  const host = useAppSelector(selectHost);
  const { readKnowledge, editKnowledge: canEdit } = useAccountNavigation(host);
  if (!readKnowledge) {
    return <ErrorState title="You don’t have access to Knowledge" />;
  }
  return <KnowledgeContent key={canEdit ? "edit" : "read"} canEdit={canEdit} />;
}

function KnowledgeContent({ canEdit }: { canEdit: boolean }) {
  const dispatch = useAppDispatch();
  const { data: graph, isLoading, error } = useGetKnowledgeGraphQuery();
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [details, setDetails] = useState<{
    id: string;
    memory: (KnowledgeMemoRecord & MemoryDetails) | null;
    error?: true;
  } | null>(null);
  const detailRequest = useRef<{ abort: () => void } | null>(null);
  useEffect(() => () => detailRequest.current?.abort(), []);
  const [activeTab, setActiveTab] = useState<KnowledgeTab>("memories");
  const [sortKey, setSortKey] = useState<MemorySortKey>("date");
  const [selectedTags, setSelectedTags] = useState<Set<string>>(
    () => new Set(),
  );
  const [relinkMemories, { isLoading: isRelinking }] =
    useRelinkMemoriesMutation();
  const [relinkResult, setRelinkResult] = useState<string | null>(null);

  const allDocNodes = useMemo(() => {
    if (!graph) return [];
    return graph.nodes.filter(isActiveKnowledgeDocNode);
  }, [graph]);

  const memoryRecords = useMemo(
    () => allDocNodes.map((node) => nodeToRecord(node)),
    [allDocNodes],
  );

  const allTags = useMemo(() => {
    return [...new Set(memoryRecords.flatMap((memory) => memory.tags))].sort(
      (left, right) =>
        left.localeCompare(right, undefined, { sensitivity: "base" }),
    );
  }, [memoryRecords]);

  const filteredMemoryRecords = useMemo(() => {
    return sortMemories(
      memoryRecords.filter((memory) => memoryMatchesTags(memory, selectedTags)),
      sortKey,
    );
  }, [memoryRecords, selectedTags, sortKey]);

  const filteredDocNodes = useMemo(() => {
    if (selectedTags.size === 0) return allDocNodes;
    const filteredIds = new Set(
      filteredMemoryRecords.map((memory) => memory.memid),
    );
    return allDocNodes.filter((node) => filteredIds.has(node.id));
  }, [allDocNodes, filteredMemoryRecords, selectedTags]);

  const docDocEdges = useMemo(() => {
    if (!graph) return [];
    const docIds = new Set(filteredDocNodes.map((node) => node.id));
    return graph.edges.filter(
      (edge) => docIds.has(edge.source) && docIds.has(edge.target),
    );
  }, [graph, filteredDocNodes]);

  const linkedIds = useMemo(() => {
    const ids = new Set<string>();
    docDocEdges.forEach((edge) => {
      ids.add(edge.source);
      ids.add(edge.target);
    });
    return ids;
  }, [docDocEdges]);

  const linkedDocNodes = useMemo(
    () => filteredDocNodes.filter((node) => linkedIds.has(node.id)),
    [filteredDocNodes, linkedIds],
  );

  const superseded = useMemo(
    () =>
      sortMemories(
        (graph?.superseded ?? []).map((node) => nodeToRecord(node)),
        "date",
      ),
    [graph],
  );
  const activeTabIndex = { memories: 0, graph: 1, superseded: 2 }[activeTab];
  const visibleNodes =
    activeTab === "superseded" ? graph?.superseded ?? [] : allDocNodes;

  const detailNode = details
    ? visibleNodes.find((node) => node.id === details.id)
    : undefined;
  const replacementId = details?.memory?.superseded_by;
  const replacement = replacementId
    ? allDocNodes.find((node) => node.id === replacementId)
    : undefined;

  const handleOpenMemory = (id: string) => {
    const node = visibleNodes.find((candidate) => candidate.id === id);
    if (!node) return;
    setSelectedId(id);
    detailRequest.current?.abort();
    detailRequest.current = null;
    if (!canEdit) {
      setDetails({ id, memory: null });
      return;
    }
    if (!node.file_path) {
      setDetails({ id, memory: null, error: true });
      return;
    }
    setDetails({ id, memory: null });
    const request = dispatch(
      knowledgeGraphApi.endpoints.readMemory.initiate(
        { file_path: node.file_path },
        { track: false },
      ),
    );
    detailRequest.current = request;
    void request
      .unwrap()
      .then((result) => {
        if (detailRequest.current !== request) return;
        if (
          (node.node_type === "doc_deprecated") !==
          Boolean(result.superseded_by)
        ) {
          setDetails({ id, memory: null, error: true });
          return;
        }
        setDetails({ id, memory: nodeToRecord(node, result) });
      })
      .catch(() => {
        if (detailRequest.current === request)
          setDetails({ id, memory: null, error: true });
      });
  };

  const handleSelectNode = (id: string | null) => {
    if (!canEdit && id !== null) {
      handleOpenMemory(id);
      return;
    }
    setSelectedId(id);
  };

  const handleCloseDetails = () => {
    detailRequest.current?.abort();
    detailRequest.current = null;
    setDetails(null);
  };

  const handleMemoryRemoved = () => {
    handleCloseDetails();
    setSelectedId(null);
  };

  const handleToggleTag = (tag: string) => {
    setSelectedTags((current) => {
      const next = new Set(current);
      if (next.has(tag)) {
        next.delete(tag);
      } else {
        next.add(tag);
      }
      return next;
    });
  };

  const handleClearTags = () => {
    setSelectedTags(new Set());
  };

  const handleRelink = () => {
    setRelinkResult(null);
    void relinkMemories(undefined)
      .unwrap()
      .then((stats) => {
        setRelinkResult(
          `Linked ${stats.links_added} connections across ${stats.docs_updated} memories`,
        );
      })
      .catch(() => {
        setRelinkResult("Failed to rebuild links");
      });
  };

  if (error) {
    return (
      <Surface className={styles.workspace} radius="none">
        <Surface className={styles.error} variant="plain">
          <p>Failed to load knowledge graph</p>
        </Surface>
      </Surface>
    );
  }

  return (
    <Surface className={styles.workspace} radius="none">
      <Tabs
        className={styles.tabs}
        value={activeTab}
        onValueChange={(value) => setActiveTab(value as KnowledgeTab)}
      >
        <Tabs.List
          activeIndex={activeTabIndex}
          className={styles.tabList}
          itemCount={3}
        >
          <Tabs.Trigger value="memories">Memories</Tabs.Trigger>
          <Tabs.Trigger value="graph">Graph</Tabs.Trigger>
          <Tabs.Trigger value="superseded">Superseded</Tabs.Trigger>
        </Tabs.List>

        <Tabs.Content className={styles.tabContent} value="memories">
          {isLoading ? (
            <LoadingState
              className={styles.loadingState}
              label="Loading memories..."
            />
          ) : (
            <Surface className={styles.listSection} variant="plain">
              <div className={styles.controls}>
                <div className={styles.sortControl}>
                  <span className={styles.controlLabel}>Sort</span>
                  <Select
                    value={sortKey}
                    onValueChange={(value) =>
                      setSortKey(value as MemorySortKey)
                    }
                  >
                    <Select.Trigger
                      aria-label="Sort memories"
                      className={styles.sortTrigger}
                    />
                    <Select.Content maxWidth="220px">
                      {Object.entries(sortLabels).map(([value, label]) => (
                        <Select.Item key={value} value={value}>
                          {label}
                        </Select.Item>
                      ))}
                    </Select.Content>
                  </Select>
                </div>

                <MemoryTagFilter
                  allTags={allTags}
                  selectedTags={selectedTags}
                  onToggleTag={handleToggleTag}
                  onClearTags={handleClearTags}
                />
              </div>

              <MemoryListView
                memories={filteredMemoryRecords}
                selectedId={selectedId}
                onSelectId={handleOpenMemory}
                linkedIds={linkedIds}
              />
            </Surface>
          )}
        </Tabs.Content>

        <Tabs.Content className={styles.tabContent} value="graph">
          <Surface className={styles.graphSection} variant="plain">
            <div className={styles.graphToolbar}>
              <span className={styles.graphHint}>
                {relinkResult ?? `${linkedDocNodes.length} linked memories`}
              </span>
              {canEdit && (
                <Button
                  variant="soft"
                  size="sm"
                  onClick={handleRelink}
                  loading={isRelinking}
                >
                  Rebuild links
                </Button>
              )}
            </div>
            <div className={styles.graphBody}>
              <KnowledgeGraphView
                nodes={linkedDocNodes}
                edges={docDocEdges}
                selectedId={selectedId}
                onSelectId={handleSelectNode}
                isLoading={isLoading}
                isActive={activeTab === "graph"}
              />
            </div>
          </Surface>
        </Tabs.Content>
        <Tabs.Content className={styles.tabContent} value="superseded">
          <Surface className={styles.listSection} variant="plain">
            <div className={styles.controls}>
              Superseded memories are excluded from search.
              {canEdit && " Open one to see why or restore it."}
            </div>
            <MemoryListView
              memories={superseded}
              selectedId={selectedId}
              onSelectId={handleOpenMemory}
              linkedIds={new Set()}
            />
          </Surface>
        </Tabs.Content>
      </Tabs>

      <Sheet
        open={detailNode !== undefined}
        onOpenChange={(open) => {
          if (!open) handleCloseDetails();
        }}
      >
        <Sheet.Content
          className={styles.detailsSheet}
          side="right"
          scrollable={false}
          maxWidth="560px"
        >
          <div className={styles.detailsHeader}>
            <Sheet.Title className={styles.detailsTitle}>
              {detailNode?.title ?? detailNode?.label ?? "Memory"}
            </Sheet.Title>
            <Sheet.Close asChild>
              <IconButton
                icon={X}
                aria-label="Close memory details"
                variant="ghost"
                size="sm"
              />
            </Sheet.Close>
          </div>
          <div className={styles.detailsBody}>
            {!canEdit && detailNode ? (
              <ProjectedMemoryDetails node={detailNode} />
            ) : details?.error ? (
              <>
                <FieldError>Failed to load memory content</FieldError>
                {detailNode?.file_path && (
                  <Button
                    onClick={() => handleOpenMemory(detailNode.id)}
                    size="sm"
                    variant="soft"
                  >
                    Retry
                  </Button>
                )}
              </>
            ) : details?.memory &&
              details.memory.file_path === detailNode?.file_path ? (
              <MemoryDetailsEditor
                memory={details.memory}
                replacementTitle={replacement?.title ?? replacement?.label}
                onMemoryDeleted={handleMemoryRemoved}
                onMemoryRestored={handleMemoryRemoved}
              />
            ) : (
              <LoadingState label="Loading memory content..." />
            )}
          </div>
        </Sheet.Content>
      </Sheet>
    </Surface>
  );
}
