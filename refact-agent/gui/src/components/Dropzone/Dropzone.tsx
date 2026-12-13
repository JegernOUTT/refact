import React, {
  createContext,
  isValidElement,
  useCallback,
  useRef,
} from "react";
import { Paperclip, X } from "lucide-react";
import { DropzoneInputProps, FileRejection, useDropzone } from "react-dropzone";
import { useAppSelector } from "../../hooks/useAppSelector";
import { selectIsCompanionChat, useThreadId } from "../../features/Chat/Thread";
import {
  ComposerAttachmentsContext,
  useAttachedImages,
} from "../../hooks/useAttachedImages";
import { useAttachedFiles } from "../ChatForm/useCheckBoxes";
import { TruncateLeft } from "../Text";
import { Button, Icon } from "../ui";
import { MAX_ATTACHMENT_FILE_SIZE } from "../../utils/attachmentFiles";
import { ComposerTrigger, KitTooltip } from "../ComposerKit";
import styles from "./Dropzone.module.css";
import { ImageAttachmentEditorProvider } from "../ImageAttachmentEditor/ImageAttachmentEditorProvider";

export const FileUploadContext = createContext<{
  open: () => void;

  getInputProps: (props?: DropzoneInputProps) => DropzoneInputProps;
}>({
  open: () => ({}),
  getInputProps: () => ({}),
});

type DropzoneProviderProps = React.PropsWithChildren<{
  asChild?: boolean;
  attachments?: React.ContextType<typeof ComposerAttachmentsContext>;
}>;

export const DropzoneProvider: React.FC<DropzoneProviderProps> = ({
  attachments,
  ...props
}) => (
  <ComposerAttachmentsContext.Provider value={attachments ?? {}}>
    <ImageAttachmentEditorProvider>
      <DropzoneRoot {...props} />
    </ImageAttachmentEditorProvider>
  </ComposerAttachmentsContext.Provider>
);

const DropzoneRoot: React.FC<
  React.PropsWithChildren<{ asChild?: boolean }>
> = ({ asChild, ...props }) => {
  const {
    setError,
    processFiles,
    attachmentSession,
    attachmentsLocked,
    isCurrent,
  } = useAttachedImages();
  const ingress = useRef(new WeakMap<object, object>());
  const fileDialogSession = useRef<object>();
  const chatId = useThreadId();
  const textOnly = useAppSelector((state) =>
    selectIsCompanionChat(state, chatId),
  );

  const onDrop = useCallback(
    (
      acceptedFiles: File[],
      fileRejections: FileRejection[],
      event: object,
    ): void => {
      if (!isCurrent() || ingress.current.get(event) !== attachmentSession)
        return;
      if (textOnly) {
        if (acceptedFiles.length > 0 || fileRejections.length > 0) {
          setError("Buddy accepts text messages only");
        }
        return;
      }
      const rejectedFileMessages: string[] = [];
      processFiles(acceptedFiles);

      if (fileRejections.length) {
        rejectedFileMessages.push(
          ...fileRejections.map((file) => {
            const err = file.errors.reduce<string>((acc, cur) => {
              return acc + `${cur.code} ${cur.message}\n`;
            }, "");
            return `could not attach ${file.file.name}: ${err}`;
          }),
        );
      }

      if (rejectedFileMessages.length > 0) {
        setError(rejectedFileMessages.join("\n"));
      }
    },
    [textOnly, isCurrent, attachmentSession, processFiles, setError],
  );

  const dropzone = useDropzone({
    disabled: false,
    noClick: true,
    noKeyboard: true,
    onDrop,
    onFileDialogCancel: () => {
      fileDialogSession.current = undefined;
    },
    maxSize: MAX_ATTACHMENT_FILE_SIZE,
  });

  const rootProps = dropzone.getRootProps({
    onDrop: (event) => ingress.current.set(event, attachmentSession),
  });
  const children = props.children;
  const root =
    asChild && isValidElement<{ className?: string }>(children) ? (
      React.cloneElement(children, {
        ...rootProps,
        ...children.props,
      })
    ) : (
      <div {...rootProps} {...props} />
    );

  return (
    <FileUploadContext.Provider
      value={{
        open: () => {
          if (!isCurrent()) return;
          fileDialogSession.current = attachmentSession;
          dropzone.open();
        },
        getInputProps: ({ onChange, ...props } = {}) =>
          dropzone.getInputProps({
            ...props,
            disabled: attachmentsLocked,
            onChange: (event) => {
              ingress.current.set(
                event,
                fileDialogSession.current ?? attachmentSession,
              );
              fileDialogSession.current = undefined;
              onChange?.(event);
            },
          }),
      }}
    >
      {root}
    </FileUploadContext.Provider>
  );
};

export const DropzoneConsumer = FileUploadContext.Consumer;

export const AttachFilesButton = () => {
  const attachFileOnClick = useCallback(
    (
      event: { preventDefault: () => void; stopPropagation: () => void },
      open: () => void,
    ) => {
      event.preventDefault();
      event.stopPropagation();
      open();
    },
    [],
  );

  return (
    <DropzoneConsumer>
      {({ open, getInputProps }) => {
        const inputProps = getInputProps();
        return (
          <>
            <input {...inputProps} className={styles.hiddenInput} />
            <KitTooltip label="Attach files">
              <ComposerTrigger
                iconOnly
                aria-label="Attach files"
                disabled={inputProps.disabled}
                icon={Paperclip}
                onClick={(event) => {
                  attachFileOnClick(event, open);
                }}
              />
            </KitTooltip>
          </>
        );
      }}
    </DropzoneConsumer>
  );
};

type FileListProps = {
  attachedFiles: ReturnType<typeof useAttachedFiles>;
};

export const FileList: React.FC<FileListProps> = ({ attachedFiles }) => {
  const { images, removeImage } = useAttachedImages();
  if (images.length === 0 && attachedFiles.files.length === 0) return null;
  return (
    <div className={styles.fileList} data-testid="attached_file_list">
      {images.map((file, index) => {
        const key = `image-${file.name}-${index}`;
        return (
          <FileButton
            key={key}
            onClick={() => removeImage(index)}
            fileName={file.name}
          />
        );
      })}
      {attachedFiles.files.map((file, index) => {
        const key = `file-${file.path}-${index}`;
        return (
          <FileButton
            key={key}
            fileName={file.name}
            onClick={() => attachedFiles.removeFile(file)}
          />
        );
      })}
    </div>
  );
};

const FileButton: React.FC<{ fileName: string; onClick: () => void }> = ({
  fileName,
  onClick,
}) => {
  return (
    <Button
      className={styles.fileChip}
      size="sm"
      type="button"
      variant="soft"
      onClick={onClick}
    >
      <TruncateLeft wrap="wrap">{fileName}</TruncateLeft>
      <Icon className={styles.fileChipIcon} icon={X} size="sm" tone="muted" />
    </Button>
  );
};
