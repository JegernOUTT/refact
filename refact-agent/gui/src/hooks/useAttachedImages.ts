import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useRef,
} from "react";
import { useAppSelector } from "./useAppSelector";
import { useAppDispatch } from "./useAppDispatch";
import {
  selectThreadImagesById,
  selectThreadTextFilesById,
  addThreadAttachment,
  removeThreadAttachments,
  selectThreadAttachments,
  removeThreadImageByIndex,
  resetThreadImages,
  removeThreadTextFileByIndex,
  resetThreadTextFiles,
  type ImageFile,
  type TextFile,
} from "../features/Chat";
import { setError } from "../features/Errors/errorsSlice";
import type { ChatAttachment } from "../services/refact/types";
import { useCapsForToolUse } from "./useCapsForToolUse";
import { useThreadId } from "../features/Chat/Thread";
import {
  createDraftAttachment,
  type DraftAttachment,
  attachmentFileError,
  isSupportedImageFile,
  MAX_ATTACHED_IMAGES,
  selectedFileCount,
} from "../utils/attachmentFiles";

import { ImageAttachmentEditorContext } from "../components/ImageAttachmentEditor/context";
import { useImageAttachmentScope } from "../components/ImageAttachmentEditor/useImageAttachmentScope";

export type EditAttachments = {
  key: number;
  locked: boolean;
  files?: DraftAttachment[];
  storedFiles?: ChatAttachment[];
  insertFile?: (item: DraftAttachment) => void;
  removeFile?: (index: number) => void;
  removeStoredFile?: (index: number) => void;
  images: ImageFile[];
  textFiles: TextFile[];
  insertImage: (image: ImageFile) => void;
  removeImage: (index: number) => void;
  insertTextFile: (file: TextFile) => void;
  removeTextFile: (index: number) => void;
};

export const ComposerAttachmentsContext = createContext<{
  edit?: EditAttachments;
  preserveDraftImages?: boolean;
}>({});

export function useAttachedImages() {
  const { edit, preserveDraftImages } = useContext(ComposerAttachmentsContext);
  const enqueue = useContext(ImageAttachmentEditorContext);
  const scope = useImageAttachmentScope();
  const scopeRef = useRef(scope);
  scopeRef.current = scope;
  const sessionKey = JSON.stringify([scope.key, edit?.key, edit?.locked]);
  const sessionRef = useRef({ key: sessionKey });
  if (sessionRef.current.key !== sessionKey) {
    sessionRef.current = { key: sessionKey };
  }
  const session = sessionRef.current;
  const mounted = useRef(true);
  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);
  const chatId = useThreadId();
  const draftFiles = useAppSelector((state) =>
    selectThreadAttachments(state, chatId),
  );
  const draftImages = useAppSelector((state) =>
    selectThreadImagesById(state, chatId),
  );
  const draftTextFiles = useAppSelector((state) =>
    selectThreadTextFilesById(state, chatId),
  );
  const {
    isMultimodalitySupportedForCurrentModel,
    currentModelDiscoveryPending,
    draft,
    data: capsData,
  } = useCapsForToolUse();
  const dispatch = useAppDispatch();
  const locked = edit?.locked;
  const removeEditImage = edit?.removeImage;
  const removeEditTextFile = edit?.removeTextFile;
  const files = edit ? edit.files ?? [] : draftFiles;
  const fileCount = files.length + selectedFileCount(edit?.storedFiles ?? []);
  const isCurrent = useCallback(
    () => mounted.current && sessionRef.current === session && !locked,
    [locked, session],
  );

  const removeImage = useCallback(
    (index: number) => {
      if (!isCurrent()) return;
      if (removeEditImage) removeEditImage(index);
      else dispatch(removeThreadImageByIndex({ id: chatId, index }));
    },
    [dispatch, chatId, isCurrent, removeEditImage],
  );

  const removeTextFile = useCallback(
    (index: number) => {
      if (!isCurrent()) return;
      if (removeEditTextFile) removeEditTextFile(index);
      else dispatch(removeThreadTextFileByIndex({ id: chatId, index }));
    },
    [dispatch, chatId, isCurrent, removeEditTextFile],
  );

  const handleError = useCallback(
    (error: string) => {
      const action = setError(error);
      dispatch(action);
    },
    [dispatch],
  );

  const processFiles = useCallback(
    (incoming: File[]) => {
      if (!isCurrent()) return;
      if (scopeRef.current.companion) {
        handleError("Buddy accepts text messages only");
        return;
      }
      if (incoming.length + fileCount > MAX_ATTACHED_IMAGES) {
        handleError(`Attach at most ${MAX_ATTACHED_IMAGES} files per message.`);
        return;
      }
      const insert = (file: File, edited?: File) => {
        if (!isCurrent()) return;
        const meta = createDraftAttachment(file, edited);
        if (edit) edit.insertFile?.(meta);
        else dispatch(addThreadAttachment({ id: chatId, file: meta }));
      };
      const images = [];
      for (const file of incoming) {
        const error = attachmentFileError(file);
        if (error) handleError(error);
        else if (
          isSupportedImageFile(file) &&
          enqueue &&
          file.size <= 32 * 1024 * 1024
        )
          images.push({ file, accept: (edited: File) => insert(file, edited) });
        else insert(file);
      }
      if (images.length) enqueue?.(images);
    },
    [chatId, dispatch, edit, enqueue, fileCount, handleError, isCurrent],
  );

  const removeFile = (index: number) => {
    if (!isCurrent() || !files[index]) return;
    if (edit) edit.removeFile?.(index);
    else
      dispatch(
        removeThreadAttachments({ id: chatId, fileIds: [files[index].id] }),
      );
  };

  const resetAllTextFiles = useCallback(() => {
    dispatch(resetThreadTextFiles({ id: chatId }));
  }, [dispatch, chatId]);

  const freshSendPending = useAppSelector(
    (state) => state.chat.threads[chatId]?.fresh_send_pending,
  );
  const draftModelUnconfirmed = Boolean(Boolean(draft) || freshSendPending);

  useEffect(() => {
    // Only reset once caps have resolved: while they load the multimodality
    // flag is false-by-default and this effect used to wipe the user's
    // attached images on every caps refetch (audit N-40).
    if (!capsData) return;
    if (
      !preserveDraftImages &&
      !isMultimodalitySupportedForCurrentModel &&
      !currentModelDiscoveryPending &&
      !draftModelUnconfirmed
    ) {
      dispatch(resetThreadImages({ id: chatId }));
    }
  }, [
    capsData,
    isMultimodalitySupportedForCurrentModel,
    currentModelDiscoveryPending,
    preserveDraftImages,
    draftModelUnconfirmed,
    dispatch,
    chatId,
  ]);

  return {
    images: edit?.images ?? draftImages,
    textFiles: edit?.textFiles ?? draftTextFiles,
    attachmentSession: session,
    attachmentsLocked: !!locked,
    isCurrent,
    setError: handleError,
    files,
    storedFiles: edit?.storedFiles,
    removeStoredFile: edit?.removeStoredFile,
    removeFile,
    removeImage,
    processFiles,
    removeTextFile,
    resetAllTextFiles,
  };
}
