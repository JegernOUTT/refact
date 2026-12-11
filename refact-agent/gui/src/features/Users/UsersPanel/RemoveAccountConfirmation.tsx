import { Button, Dialog } from "../../../components/ui";

export interface RemoveAccountConfirmationProps {
  username: string;
  onCancel: () => void;
  onConfirm: () => void;
}

export function RemoveAccountConfirmation({
  username,
  onCancel,
  onConfirm,
}: RemoveAccountConfirmationProps) {
  return (
    <Dialog
      open
      onOpenChange={(open) => {
        if (!open) onCancel();
      }}
    >
      <Dialog.Content role="alertdialog">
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
