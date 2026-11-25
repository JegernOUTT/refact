import { onTestFinished } from "vitest";
import { coreBusFixture } from "../../__tests__/coreBusFixture";
import {
  ORGANIZATION_ASSIGNMENTS_VARIANT,
  type Assignment,
  type OrganizationItem,
} from "../../services/refact/organization";
import { server } from "../../utils/mockServer";

type Kind = "topics" | "tags" | "items";
type Params = { cursor?: string; kind?: "topics" | "tags" };

export const emptyAssignment = (item: OrganizationItem): Assignment => ({
  item,
  topic_id: null,
  tag_ids: [],
  topic_locked: false,
  tags_locked: false,
});

export function defaultOrganizationProjection(kind: Kind) {
  return kind === "items"
    ? { revision: 1, assignments: [], truncated: false }
    : { revision: 1, items: [], next_cursor: null };
}

export function organizationFixture(
  snapshot: (
    kind: Kind,
    variant: string,
    params: Params,
  ) => unknown = defaultOrganizationProjection,
) {
  const bus = coreBusFixture([], ({ topic, scope }) => {
    if (
      topic !== "workspace.organization" ||
      scope.kind !== "project" ||
      !scope.variant
    )
      return;
    const variant = scope.variant;
    if (variant === ORGANIZATION_ASSIGNMENTS_VARIANT) {
      const payload = snapshot("items", variant, {});
      return payload === undefined ? undefined : { topic, variant, payload };
    }
    if (!variant.startsWith("org-taxonomy-")) return;
    const encoded = variant.slice("org-taxonomy-".length);
    const bytes = Uint8Array.from(
      atob(encoded.replace(/-/g, "+").replace(/_/g, "/")),
      (char) => char.charCodeAt(0),
    );
    const params = JSON.parse(new TextDecoder().decode(bytes)) as Params;
    if (!params.kind) return;
    const payload = snapshot(params.kind, variant, params);
    if (payload !== undefined) return { topic, variant, payload };
  });
  server.use(...bus.handlers);
  onTestFinished(() => bus.close());
  return bus;
}
