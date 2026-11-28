import { coreBusFixture } from "../../../__tests__/coreBusFixture";
import type { Topic } from "../../../services/refact/eventBus/protocol";

export const workspaceBusUnavailable = Symbol("workspaceBusUnavailable");

type WorkspaceKey = {
  topic: Topic;
  scope: { variant?: string; project_id: string; resource_id?: string };
};

export function variantParams(variant?: string) {
  if (!variant) return { kind: "", params: new URLSearchParams() };
  const offset = variant.indexOf("-");
  const encoded = variant
    .slice(offset + 1)
    .replace(/-/gu, "+")
    .replace(/_/gu, "/");
  const bytes = Uint8Array.from(atob(encoded), (char) => char.charCodeAt(0));
  const data = JSON.parse(new TextDecoder().decode(bytes)) as Record<
    string,
    unknown
  >;
  const params = new URLSearchParams();
  for (const [key, value] of Object.entries(data)) {
    if (value === undefined || value === null) continue;
    for (const item of Array.isArray(value) ? value : [value]) {
      if (
        typeof item === "string" ||
        typeof item === "number" ||
        typeof item === "boolean"
      )
        params.append(key, String(item));
    }
  }
  return { kind: variant.slice(0, offset), params };
}

export function workspaceBusFixture(resolve: (key: WorkspaceKey) => unknown) {
  const fixture = coreBusFixture([], async ({ topic, scope }) => {
    if (scope.kind !== "project") return undefined;
    const payload: unknown = await resolve({ topic, scope });
    if (payload === undefined) return undefined;
    const variant = scope.variant;
    return payload === workspaceBusUnavailable
      ? {
          topic,
          resource_id: scope.resource_id,
          variant,
          type: "unavailable",
          payload: { code: "unavailable" },
        }
      : { topic, resource_id: scope.resource_id, variant, payload };
  });
  return {
    ...fixture,
    push(topic: Topic, variant: string | undefined, payload: unknown) {
      if (payload === workspaceBusUnavailable) {
        fixture.topicError(topic, "unavailable", variant);
      } else {
        fixture.push({ topic, variant, payload });
      }
    },
  };
}
