import { skipToken } from "@reduxjs/toolkit/query";
import { useCallback, useEffect, useState } from "react";

import {
  useGetGitDiffQuery,
  useGetGitFileQuery,
  type GitFileResponse,
} from "../../../../services/refact/gitRead";
import type { GitDiffDescriptor, GitDiffSide } from "./gitDiffDescriptor";

type SideQuery = {
  data: GitFileResponse | undefined;
  error: unknown;
  liveUpdateError: string | undefined;
  isFetching: boolean;
  refetch: () => void;
};

const FILE_IDENTITY_WAIT_MS = 300;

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
  const pendingKey =
    side && source && projection.isLoading
      ? JSON.stringify([root, side.path, side.rev])
      : undefined;
  const [fallbackKey, setFallbackKey] = useState<string>();
  const waiting = pendingKey !== undefined && pendingKey !== fallbackKey;
  useEffect(() => {
    if (!waiting) return;
    const timer = setTimeout(
      () => setFallbackKey(pendingKey),
      FILE_IDENTITY_WAIT_MS,
    );
    return () => clearTimeout(timer);
  }, [pendingKey, waiting]);

  const query = useGetGitFileQuery(
    side && !waiting
      ? { root, path: side.path, rev: side.rev, fileIdentity: identity }
      : skipToken,
    { refetchOnMountOrArgChange: Boolean(source) && identity === undefined },
  );
  const { refetch: refetchProjection } = projection;
  const { refetch: refetchFile } = query;
  const refetch = useCallback(() => {
    if (waiting) setFallbackKey(pendingKey);
    else if (side) void refetchFile();
    if (source && identity === undefined) refetchProjection();
  }, [
    identity,
    pendingKey,
    refetchProjection,
    refetchFile,
    side,
    source,
    waiting,
  ]);
  const previous = query.isFetching ? query.data : undefined;
  const data =
    query.currentData ??
    (side &&
    previous?.root === root &&
    previous.path === side.path &&
    previous.rev === side.rev
      ? previous
      : undefined);
  return {
    data,
    error: side ? query.error : undefined,
    liveUpdateError: side ? projection.error?.message : undefined,
    isFetching: Boolean(side) && query.isFetching,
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
