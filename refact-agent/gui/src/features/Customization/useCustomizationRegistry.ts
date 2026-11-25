import type {
  ConfigItem,
  ConfigKind,
  RegistryResponse,
} from "../../services/refact/customization";
import { useBusProjection } from "../../services/refact/eventBus/store";
import { topicKeyId } from "../../services/refact/eventBus/protocol";
import { useAppSelector } from "../../hooks";

const topic = { topic: "catalog.customization" as const };
const configKinds = [
  "modes",
  "subagents",
  "toolbox_commands",
  "code_lens",
] as const;

const object = (value: unknown): value is Record<string, unknown> =>
  typeof value === "object" && value !== null && !Array.isArray(value);

function isItem(value: unknown, kind: ConfigKind): value is ConfigItem {
  return (
    object(value) &&
    typeof value.id === "string" &&
    value.kind === kind &&
    typeof value.title === "string" &&
    typeof value.specific === "boolean" &&
    (value.scope === "global" || value.scope === "local") &&
    (typeof value.global_revision === "string" ||
      value.global_revision === null) &&
    (typeof value.local_revision === "string" || value.local_revision === null)
  );
}

function isRegistry(value: unknown): value is RegistryResponse {
  return (
    object(value) &&
    typeof value.has_project_root === "boolean" &&
    (value.has_project_root
      ? typeof value.project_revision === "string"
      : value.project_revision === null) &&
    typeof value.error_count === "number" &&
    Number.isSafeInteger(value.error_count) &&
    value.error_count >= 0 &&
    configKinds.every((kind) => {
      const entries = value[kind];
      return (
        Array.isArray(entries) &&
        entries.every((entry: unknown) => isItem(entry, kind))
      );
    })
  );
}

export function useCustomizationRegistry() {
  const query = useBusProjection<unknown>(topic);
  const continuity = useAppSelector(({ eventBus }) => {
    const identity = eventBus.identity;
    if (!identity?.project_id) return undefined;
    const frame =
      eventBus.byKey[
        topicKeyId({
          ...topic,
          scope: { kind: "project", project_id: identity.project_id },
        })
      ]?.frame;
    return frame && frame.type !== "unavailable"
      ? JSON.stringify([identity.instance_id, identity.project_id, frame.epoch])
      : undefined;
  });
  const registry = object(query.data) ? query.data.registry : undefined;
  const data =
    !query.isFetching && !query.isError && isRegistry(registry)
      ? registry
      : undefined;
  return {
    data,
    continuity,
    isLoading: query.isFetching,
    isError:
      query.isError ||
      (!query.isFetching && query.data !== undefined && data === undefined),
  };
}
