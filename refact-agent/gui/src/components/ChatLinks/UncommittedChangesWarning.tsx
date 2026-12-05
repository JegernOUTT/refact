import React from "react";
import { useAppSelector } from "../../hooks/useAppSelector";
import { useGetLinksFromLsp } from "../../hooks/useLinksFromLsp";
import { Markdown } from "../Markdown";
import { Flex, Separator } from "../LongTailPrimitives";
import {
  selectIsStreaming,
  selectIsWaiting,
  selectHasMessagesById,
  selectCurrentThreadId,
  selectThreadMode,
} from "../../features/Chat";
import { getErrorMessage } from "../../features/Errors/errorsSlice";
import { getInformationMessage } from "../../features/Errors/informationSlice";

export const UncommittedChangesWarning = React.memo(
  function UncommittedChangesWarning() {
    const isStreaming = useAppSelector(selectIsStreaming);
    const isWaiting = useAppSelector(selectIsWaiting);
    const linksRequest = useGetLinksFromLsp();
    const error = useAppSelector(getErrorMessage);
    const information = useAppSelector(getInformationMessage);
    const currentMode = useAppSelector(selectThreadMode);
    const hasMessages = useAppSelector((state) =>
      selectHasMessagesById(state, selectCurrentThreadId(state)),
    );
    const isAgentBaseline = currentMode === "agent";

    const hasCallout = React.useMemo(() => {
      return !!error || !!information;
    }, [error, information]);

    if (
      !isAgentBaseline ||
      hasMessages ||
      hasCallout ||
      isStreaming ||
      isWaiting ||
      linksRequest.isFetching ||
      linksRequest.isLoading ||
      !linksRequest.data?.uncommited_changes_warning
    ) {
      return false;
    }

    return (
      <Flex py="4" gap="4" direction="column" justify="between">
        <Separator size="4" />
        <Markdown>{linksRequest.data.uncommited_changes_warning}</Markdown>
      </Flex>
    );
  },
);
