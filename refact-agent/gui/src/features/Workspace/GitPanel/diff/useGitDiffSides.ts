import { skipToken } from "@reduxjs/toolkit/query";
import { useCallback } from "react";

import {
  useGetGitDiffQuery,
  useGetGitFileQuery,
  type GitFileResponse,
} from "../../../../services/refact/gitRead";
import type { GitDiffDescriptor, GitDiffSide } from "./gitDiffDescriptor";

type SideQuery = {
  data: GitFileResponse | undefined;
  error: unknown;
  isLoading: boolean;
  isFetching: boolean;
  refetch: () => void;
};

function identitySide(rev: string) {
  switch (rev) {
    case "HEAD":
      return "head";
    case "INDEX":
      return "index";
    case "WORKTREE":
      return "worktree";
    default:
      return undefined;
  }
}

function useSideQuery(root: string, side: GitDiffSide | null): SideQuery {
  const source = side && identitySide(side.rev);
  const projection = useGetGitDiffQuery(
    side && source ? { root, path: side.path } : skipToken,
  );
  const identity =
    side && source
      ? projection.data?.roots.find((item) => item.root === root)
          ?.file_identities?.[side.path]?.[source]
      : undefined;
  const waiting = Boolean(source) && identity === undefined;
  const query = useGetGitFileQuery(
    side && !waiting
      ? { root, path: side.path, rev: side.rev, fileIdentity: identity }
      : skipToken,
  );
  const { refetch: refetchProjection } = projection;
  const { refetch: refetchFile } = query;
  const refetch = useCallback(() => {
    if (waiting) refetchProjection();
    else if (side) void refetchFile();
  }, [refetchProjection, refetchFile, side, waiting]);
  return {
    data: side ? query.currentData : undefined,
    error: side ? projection.error ?? query.error : undefined,
    isLoading:
      Boolean(side) &&
      (waiting
        ? projection.isLoading
        : query.isLoading || (query.isFetching && !query.currentData)),
    isFetching: Boolean(side) && (projection.isFetching || query.isFetching),
    refetch,
  };
}

export function useGitDiffSides(descriptor: GitDiffDescriptor) {
  const left = useSideQuery(descriptor.root, descriptor.left);
  const right = useSideQuery(descriptor.root, descriptor.right);
  const refreshAll = useCallback(() => {
    left.refetch();
    right.refetch();
  }, [left, right]);

  return { left, right, refreshAll };
}
