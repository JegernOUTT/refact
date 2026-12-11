import { useRef } from "react";

import { Button, Dialog } from "../../../components/ui";

export interface RemoveAccountConfirmationProps {
  username: string;
  returnFocusTo: HTMLElement | null;
  onCancel: () => void;
  onConfirm: () => void;
}

export function RemoveAccountConfirmation({
  username,
  returnFocusTo,
  onCancel,
  onConfirm,
}: RemoveAccountConfirmationProps) {
  const dismissed = useRef(false);
  return (
    <Dialog
      open
      onOpenChange={(open) => {
        if (open) return;
        dismissed.current = true;
        onCancel();
      }}
    >
      <Dialog.Content
        onCloseAutoFocus={(event) => {
          event.preventDefault();
          if (dismissed.current && returnFocusTo?.isConnected) {
            returnFocusTo.focus();
          }
        }}
        role="alertdialog"
      >
        <Dialog.Title>Remove {username}?</Dialog.Title>
        <Dialog.Description>
          {username} loses access right away and needs a new invite to come
          back. Their messages stay in chats with their name.
        </Dialog.Description>
        <Dialog.Footer>
          <Dialog.Close asChild>
            <Button variant="soft">Cancel</Button>
          </Dialog.Close>
          <Button onClick={onConfirm} variant="danger">
            Remove
          </Button>
        </Dialog.Footer>
      </Dialog.Content>
    </Dialog>
  );
}
