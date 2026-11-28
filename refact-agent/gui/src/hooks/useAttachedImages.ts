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
  addThreadImage,
  removeThreadImageByIndex,
  resetThreadImages,
  addThreadTextFile,
  removeThreadTextFileByIndex,
  resetThreadTextFiles,
  type ImageFile,
  type TextFile,
} from "../features/Chat";
import { setError } from "../features/Errors/errorsSlice";
import { setInformation } from "../features/Errors/informationSlice";
import { useCapsForToolUse } from "./useCapsForToolUse";
import { useThreadId } from "../features/Chat/Thread";
import {
  attachmentFileError,
  isSupportedImageFile,
  MAX_ATTACHED_IMAGES,
} from "../utils/attachmentFiles";

import { ImageAttachmentEditorContext } from "../components/ImageAttachmentEditor/context";
import { useImageAttachmentScope } from "../components/ImageAttachmentEditor/useImageAttachmentScope";

export type EditAttachments = {
  key: number;
  locked: boolean;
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
  const {
    locked,
    insertImage: insertEditImage,
    removeImage: removeEditImage,
    insertTextFile: insertEditTextFile,
    removeTextFile: removeEditTextFile,
  } = edit ?? {};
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

  // Async file reads can complete after the model changed to a
  // non-multimodal one; gate the insert at dispatch time so a late read
  // cannot reinsert an image the reset effect already cleared. While caps
  // are still loading the insert proceeds — the reset effect below cleans
  // up if resolution reveals the model lacks multimodality.
  const multimodalityBlockedRef = useRef(false);

  const insertImage = useCallback(
    (file: ImageFile) => {
      if (multimodalityBlockedRef.current) return;
      if (!isCurrent()) return;
      if (insertEditImage) insertEditImage(file);
      else dispatch(addThreadImage({ id: chatId, image: file }));
    },
    [dispatch, chatId, isCurrent, insertEditImage],
  );

  const removeTextFile = useCallback(
    (index: number) => {
      if (!isCurrent()) return;
      if (removeEditTextFile) removeEditTextFile(index);
      else dispatch(removeThreadTextFileByIndex({ id: chatId, index }));
    },
    [dispatch, chatId, isCurrent, removeEditTextFile],
  );

  const insertTextFile = useCallback(
    (file: TextFile) => {
      if (!isCurrent()) return;
      if (insertEditTextFile) insertEditTextFile(file);
      else dispatch(addThreadTextFile({ id: chatId, file }));
    },
    [dispatch, chatId, isCurrent, insertEditTextFile],
  );

  const handleError = useCallback(
    (error: string) => {
      const action = setError(error);
      dispatch(action);
    },
    [dispatch],
  );

  const handleWarning = useCallback(
    (warning: string) => {
      const action = setInformation(warning);
      dispatch(action);
    },
    [dispatch],
  );

  const processEditedImages = useCallback(
    (files: File[], recipient?: (image: ImageFile) => void) => {
      const valid = () => isCurrent() && !multimodalityBlockedRef.current;
      if (!valid()) return;
      if (files.length > MAX_ATTACHED_IMAGES) {
        handleError(
          `You can only upload ${MAX_ATTACHED_IMAGES} images at a time`,
        );
        return;
      }
      void processImages(
        files,
        (image) => {
          if (valid()) (recipient ?? insertImage)(image);
        },
        (error) => {
          if (valid()) handleError(error);
        },
        (warning) => {
          if (valid()) handleWarning(warning);
        },
        valid,
      );
    },
    [handleError, handleWarning, insertImage, isCurrent],
  );

  const processAndInsertImages = useCallback(
    (files: File[]) => {
      if (!isCurrent()) return;
      if (!scopeRef.current.allowed) {
        handleError(
          scopeRef.current.companion
            ? "Buddy accepts text messages only"
            : "Current model does not support images",
        );
        return;
      }
      if (!enqueue) {
        handleError("Image editor is not available");
        return;
      }
      const validFiles = files.filter((file) => {
        const error =
          attachmentFileError(file) ??
          (!isSupportedImageFile(file)
            ? `Could not attach ${file.name}: unsupported image type`
            : null);
        if (error) handleError(error);
        return !error;
      });
      enqueue(
        validFiles.map((file) => ({
          file,
          accept: (edited) => processEditedImages([edited]),
        })),
      );
    },
    [enqueue, handleError, isCurrent, processEditedImages],
  );

  const processAndInsertTextFiles = useCallback(
    (files: File[]) => {
      if (!isCurrent()) return;
      void processTextFiles(files, insertTextFile, (error) => {
        if (isCurrent()) handleError(error);
      });
    },
    [handleError, insertTextFile, isCurrent],
  );

  const resetAllTextFiles = useCallback(() => {
    dispatch(resetThreadTextFiles({ id: chatId }));
  }, [dispatch, chatId]);

  const draftModelUnconfirmed = Boolean(
    draft &&
      !draft.admitted &&
      (!draft.receipt ||
        Boolean(draft.unknown) ||
        Boolean(draft.needsReview) ||
        Boolean(draft.denied)),
  );

  useEffect(() => {
    // Only reset once caps have resolved: while they load the multimodality
    // flag is false-by-default and this effect used to wipe the user's
    // attached images on every caps refetch (audit N-40).
    if (!capsData) return;
    multimodalityBlockedRef.current = !isMultimodalitySupportedForCurrentModel;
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
    setWarning: handleWarning,
    insertImage,
    removeImage,
    processAndInsertImages,
    processEditedImages,
    removeTextFile,
    processAndInsertTextFiles,
    resetAllTextFiles,
  };
}

async function processImages(
  files: File[],
  onSuccess: (image: ImageFile) => void,
  onError: (reason: string) => void,
  onAbort: (reason: string) => void,
  valid: () => boolean,
) {
  for (const file of files) {
    if (!valid()) return;
    const validationError =
      attachmentFileError(file) ??
      (!isSupportedImageFile(file)
        ? `Could not attach ${file.name}: unsupported image type`
        : null);
    if (validationError) {
      onError(validationError);
      continue;
    }
    try {
      const fileForChat = {
        name: file.name,
        content: await readImageFile(file),
        type: file.type,
      };
      onSuccess(fileForChat);
    } catch (error) {
      if (error === "abort") {
        onAbort(`file ${file.name} reading was aborted`);
      } else {
        onError(`file ${file.name} processing has failed`);
      }
    }
  }
}

function readImageFile(file: File): Promise<string> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => resolve(reader.result as string);
    reader.onabort = () => reject("abort");
    reader.onerror = () => reject("error");
    reader.readAsDataURL(file);
  });
}

async function processTextFiles(
  files: File[],
  onSuccess: (file: TextFile) => void,
  onError: (reason: string) => void,
) {
  for (const file of files) {
    try {
      const content = await readTextFile(file);
      onSuccess({ name: file.name, content });
    } catch (error) {
      onError(`file ${file.name} processing has failed`);
    }
  }
}

function readTextFile(file: File): Promise<string> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => {
      resolve(reader.result as string);
    };
    reader.onabort = () => reject("abort");
    reader.onerror = () => reject("error");
    reader.readAsText(file);
  });
}
