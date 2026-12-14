import { Link2 } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { IconButton, Tooltip } from "../../../components/ui";
import { useAppSelector } from "../../../hooks/useAppSelector";
import {
  publicLinkApi,
  type PublicShareTarget,
} from "../../../services/refact/publicShareApi";
import {
  isCurrentUsersProject,
  type UsersProject,
} from "../../../services/refact/usersApi";
import { copyLink } from "../../../utils/copyPlainText";
import { selectThreadById } from "../../Chat/Thread/selectors";
import { selectHost } from "../../Config/configSlice";
import {
  getChatById,
  isSubagenticChatLike,
  isTaskChatLike,
} from "../../History/historySlice";
import { useAccountNavigation } from "../../Users/AccountNavigation";
import { PublicLinkDialog, type PublicLinkAuthority } from "./PublicLinkDialog";
import { PublicLinks } from "./PublicLinks";

interface Props {
  target: PublicShareTarget;
  className?: string;
}

export function PublicLinkButton(props: Props) {
  const host = useAppSelector(selectHost);
  const { users } = useAccountNavigation(host);
  const available = useAppSelector((state) => {
    if (!users || users.session.mode !== "on") return false;
    const { target } = props;
    if (target.kind === "app") return true;
    const id = target.kind === "message" ? target.chatId : target.id;
    const history = getChatById(state, id);
    const thread = selectThreadById(state, id) ?? history;
    if (
      history?.task_id !== undefined ||
      thread?.task_meta !== undefined ||
      thread?.is_task_chat === true ||
      thread?.buddy_meta !== undefined
    )
      return false;
    if (thread && (thread.mode === "buddy" || isTaskChatLike(thread)))
      return false;
    const link_type = thread?.link_type ?? history?.link_type;
    return link_type
      ? !isSubagenticChatLike({ link_type })
      : !(thread?.parent_id ?? history?.parent_id);
  });
  if (!available || !users || users.session.mode !== "on") return null;
  const { caller } = users.session;
  if (caller.kind === "unauthenticated" || caller.account.role !== "admin")
    return null;
  return (
    <LinkControl
      key={JSON.stringify([
        users.setupIdentity,
        users.mount,
        users.projectId,
        caller.kind,
        caller.account.id,
        props.target,
      ])}
      {...props}
      authority={caller.kind === "owner" ? "owner" : "admin"}
      project={users}
    />
  );
}

function LinkControl({
  target,
  className,
  authority,
  project,
}: Props & { authority: PublicLinkAuthority; project: UsersProject }) {
  const [opening, setOpening] = useState<{
    controller: AbortController;
    trigger: HTMLButtonElement;
  }>();
  const restoringMessageFocus = useRef(false);
  useEffect(() => () => opening?.controller.abort(), [opening]);
  const label = `Public link to this ${target.kind}`;
  const api = opening && publicLinkApi(project, opening.controller.signal);
  return (
    <>
      <Tooltip content={label}>
        <IconButton
          aria-label={label}
          aria-haspopup="dialog"
          className={className}
          icon={Link2}
          size="sm"
          variant="plain"
          onFocus={(event) => {
            if (!restoringMessageFocus.current) return;
            restoringMessageFocus.current = false;
            // Skip Radix's focus tooltip, not the dialog's focus restoration.
            event.preventDefault();
          }}
          onClick={(event) =>
            setOpening({
              controller: new AbortController(),
              trigger: event.currentTarget,
            })
          }
        />
      </Tooltip>
      {opening && api && (
        <PublicLinkDialog
          open
          onOpenChange={(open) => {
            if (open) return;
            restoringMessageFocus.current = target.kind === "message";
            setOpening(undefined);
          }}
          target={target}
          returnFocusTo={opening.trigger}
          authority={authority}
          createLink={(request) => api.create(target, request)}
          copyText={(text) =>
            copyLink(
              text,
              () =>
                !opening.controller.signal.aborted &&
                isCurrentUsersProject(project),
            )
          }
          revokeLink={(id) => api.revoke(id)}
          existingLinks={<PublicLinks project={project} target={target} />}
        />
      )}
    </>
  );
}
