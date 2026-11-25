import type { ProjectBrowserFrame } from "../../services/refact/browser";

export type PaneRole = "owner" | "other" | "claiming";

type Viewport = ProjectBrowserFrame["viewport"];

/** What one frame says about the pane: `pane_owner` is derived from the frame's `owner_viewer_id`. */
type OwnershipHeader = {
  pane_owner?: boolean;
  owner_epoch?: number;
  spatial_input?: boolean;
  viewport: Viewport;
  spatial_revision?: string;
  url?: string;
};
type Qualifies = (viewport: Viewport) => boolean;

const fenceOf = ({ spatial_revision, url, viewport }: OwnershipHeader) =>
  JSON.stringify([
    spatial_revision,
    url,
    viewport.width,
    viewport.height,
    viewport.device_scale_factor,
  ]);

export type PaneOwnership = ReturnType<typeof createPaneOwnership>;

export function createPaneOwnership(
  onRole: (role: PaneRole) => void,
  onClaimConfirmed: () => void,
) {
  let role: PaneRole = "owner";
  let claim = 0;
  let confirmed = false;
  let connection = 0;
  let confirmedAfter = 0;
  let sent = 0;
  let confirmedAt = 0;
  let issued:
    | { id: number; fence: string; viewport: Viewport; qualifies: Qualifies }
    | undefined;
  let newest: number | undefined;
  let denied: number | undefined;
  const become = (next: PaneRole) => {
    if (role === next) return;
    role = next;
    onRole(next);
  };
  const lose = () => {
    claim += 1;
    confirmed = false;
    issued = undefined;
    become("other");
  };
  const observe = (epoch: number | undefined, owned: boolean) => {
    if (epoch === undefined) return true;
    if (!owned && (denied === undefined || epoch > denied)) denied = epoch;
    if (newest !== undefined && epoch < newest) return false;
    newest = epoch;
    return true;
  };
  const issue = (header: OwnershipHeader, qualifies: Qualifies) => {
    const fence = fenceOf(header);
    if (issued?.fence !== fence) {
      if (issued) claim += 1;
      issued = { id: claim, fence, viewport: header.viewport, qualifies };
    } else issued.qualifies = qualifies;
    return issued.id;
  };
  const revoke = () => {
    if (!issued) return;
    issued = undefined;
    claim += 1;
  };
  return {
    role: () => role,
    reset: () => {
      claim += 1;
      confirmed = false;
      issued = undefined;
      newest = undefined;
      denied = undefined;
      become("owner");
    },
    startClaim: () => {
      if (role !== "other") return undefined;
      claim += 1;
      confirmed = false;
      issued = undefined;
      become("claiming");
      return claim;
    },
    abandonClaim: () => {
      if (role === "claiming") lose();
    },
    claimAnswered: (id: number, ownedElsewhere: boolean, epoch?: number) => {
      if (role !== "claiming" || id !== claim || confirmed) return;
      const current = observe(epoch, !ownedElsewhere);
      if (ownedElsewhere || !current) {
        lose();
        return;
      }
      confirmed = true;
      confirmedAfter = connection;
      confirmedAt = sent;
      onClaimConfirmed();
    },
    resizeSent: () => ++sent,
    resizeAnswered: (
      ownedElsewhere: boolean,
      request: number,
      epoch?: number,
    ) => {
      if (!observe(epoch, !ownedElsewhere)) return;
      if (
        ownedElsewhere &&
        (role !== "claiming" || (confirmed && request > confirmedAt))
      )
        lose();
    },
    connectionStarted: () => ++connection,
    header: (header: OwnershipHeader, from: number, qualifies: Qualifies) => {
      if (
        header.pane_owner !== undefined &&
        !observe(header.owner_epoch, header.pane_owner)
      )
        return undefined;
      if (role === "owner") {
        if (header.pane_owner === false) lose();
        return undefined;
      }
      const eligible = () =>
        header.pane_owner === true &&
        header.spatial_input !== false &&
        qualifies(header.viewport);
      if (role === "other") {
        if (header.pane_owner === false) {
          lose();
          return undefined;
        }
        if (
          denied !== undefined &&
          header.owner_epoch !== undefined &&
          header.owner_epoch > denied &&
          eligible()
        )
          return issue(header, qualifies);
        revoke();
        return undefined;
      }
      if (!confirmed || from <= confirmedAfter) return undefined;
      if (header.pane_owner === false) {
        lose();
        return undefined;
      }
      if (eligible()) return issue(header, qualifies);
      revoke();
      return undefined;
    },
    presented: (id: number, epoch?: number) => {
      if (issued?.id !== id) return;
      if (denied !== undefined && (epoch === undefined || epoch <= denied))
        return;
      if (!issued.qualifies(issued.viewport)) return;
      if ((role === "claiming" && confirmed) || role === "other") {
        issued = undefined;
        become("owner");
      }
    },
  };
}
