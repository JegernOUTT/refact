import { useAppSelector } from "../../../hooks/useAppSelector";
import { selectHost } from "../../Config/configSlice";
import { useAccountNavigation } from "../../Users/AccountNavigation";

export function useAccessProject() {
  const host = useAppSelector(selectHost);
  const { users, caller } = useAccountNavigation(host);
  if (!users || !caller || caller.account.role !== "admin") return null;
  const { projectId, mount, setupIdentity } = users;
  return {
    projectId,
    mount,
    identity: JSON.stringify([
      setupIdentity,
      projectId,
      mount,
      caller.kind,
      caller.account.id,
    ]),
  };
}
