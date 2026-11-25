import { useAppSelector } from "../../../hooks";
import { useGetGitStatusQuery } from "../../../services/refact/gitRead";
import { selectFocusedChatWorkspaceRoots } from "../workspaceSlice";

export function useGitStatus() {
  return useGetGitStatusQuery(useAppSelector(selectFocusedChatWorkspaceRoots));
}
