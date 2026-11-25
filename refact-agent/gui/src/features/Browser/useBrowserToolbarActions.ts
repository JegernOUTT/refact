import { useEffect, useCallback, useRef, useState } from "react";
import { useAppDispatch, useAppSelector } from "../../hooks";
import { browserApi } from "../../services/refact/browser";
import type {
  BrowserAnnotation,
  BrowserSelection,
} from "../../services/refact/browser";
import {
  selectBrowserRuntime,
  shiftPendingToolbarAction,
  updateBrowserFrame,
  setPickerActive,
  setAnnotateActive,
  setBrowserNotification,
} from "./browserSlice";
import { addThreadImage } from "../Chat/Thread/actions";
import { formatBrowserDraftBlock, insertBrowserDraft } from "./draftInsert";
import {
  requestBusTopicReset,
  useBusProjection,
  useBusTopic,
} from "../../services/refact/eventBus/store";

function formatAnnotationsText(annotations: BrowserAnnotation[]): string {
  if (annotations.length === 0) return "(no annotations)";
  return annotations
    .map((a) => {
      const caption = a.caption ? ` "${a.caption}"` : "";
      const bbox = `(${a.bbox.x},${a.bbox.y} ${a.bbox.width}×${a.bbox.height})`;
      if (a.type === "rect") {
        return `[${a.index}] Rectangle${caption} ${bbox}`;
      }
      const text = a.innerText ? ` — "${a.innerText.substring(0, 120)}"` : "";
      return `[${a.index}] ${a.selector}${caption}${text} ${bbox}`;
    })
    .join("\n");
}

type PickerSession = {
  runtimeId: string;
  token?: number;
  completed: Map<number, BrowserSelection["picker"]["picked"]>;
  stopped: boolean;
  finish: (picked: BrowserSelection["picker"]["picked"]) => void;
};

export function useBrowserToolbarActions(chatId: string) {
  const dispatch = useAppDispatch();
  const runtime = useAppSelector((state) =>
    selectBrowserRuntime(state, chatId),
  );
  const runtimeId = runtime?.connected ? runtime.runtime_id : undefined;
  const runtimeIdRef = useRef(runtimeId);
  runtimeIdRef.current = runtimeId;
  const pendingActions = runtime?.pending_toolbar_actions ?? [];
  const nextAction = pendingActions.length > 0 ? pendingActions[0] : null;
  const [processing, setProcessing] = useState(false);
  const processingRef = useRef(false);
  const interest = runtimeId
    ? { topic: "browser.selection", resource_id: chatId }
    : undefined;
  const { data: selection, error: selectionError } =
    useBusProjection<BrowserSelection>(interest);
  const currentSelection =
    selection?.runtime_id === runtimeId ? selection : undefined;
  const selectionRef = useRef({ selection: currentSelection, selectionError });
  selectionRef.current = { selection: currentSelection, selectionError };
  const pickerRef = useRef<PickerSession>();

  const [browserScreenshot] = browserApi.useBrowserScreenshotMutation();
  const [browserContext] = browserApi.useBrowserContextMutation();
  const [browserCurl] = browserApi.useBrowserCurlMutation();
  const [browserElementPick] = browserApi.useBrowserElementPickMutation();
  const [browserElementPickCancel] =
    browserApi.useBrowserElementPickCancelMutation();
  const [browserAnnotateStart] = browserApi.useBrowserAnnotateStartMutation();
  const [browserAnnotateClear] = browserApi.useBrowserAnnotateClearMutation();

  const cancelPicker = useCallback(() => {
    void browserElementPickCancel({ chat_id: chatId })
      .unwrap()
      .catch(() => undefined);
  }, [browserElementPickCancel, chatId]);

  useEffect(
    () => () => {
      const session = pickerRef.current;
      if (!session) return;
      pickerRef.current = undefined;
      session.stopped = true;
      session.finish(null);
      if (
        session.token !== undefined &&
        runtimeIdRef.current === session.runtimeId
      )
        cancelPicker();
    },
    [cancelPicker, runtimeId],
  );

  useBusTopic(interest, (frame) => {
    const session = pickerRef.current;
    if (!session || frame.type !== "snapshot") return;
    const selected = frame.payload as BrowserSelection;
    if (selected.runtime_id !== session.runtimeId) return;
    const picker = selected.picker;
    if (picker.active) return;
    if (session.token === undefined) {
      if (!session.completed.has(picker.token))
        session.completed.set(picker.token, picker.picked);
    } else if (picker.token === session.token) {
      pickerRef.current = undefined;
      session.finish(picker.picked);
    }
  });

  const previousRuntimeId = useRef(runtimeId);
  useEffect(() => {
    const previous = previousRuntimeId.current;
    previousRuntimeId.current = runtimeId;
    if (previous && runtimeId && previous !== runtimeId) {
      dispatch(
        requestBusTopicReset({
          topic: "browser.selection",
          resource_id: chatId,
        }),
      );
    }
  }, [chatId, dispatch, runtimeId]);

  const notifyError = useCallback(
    (action: string, err: unknown) => {
      const message = err instanceof Error ? err.message : String(err);
      dispatch(
        setBrowserNotification({
          chatId,
          notification: {
            type: "timeout",
            message: `Action "${action}" failed: ${message}`,
          },
        }),
      );
    },
    [chatId, dispatch],
  );

  const executeAction = useCallback(
    async (action: string) => {
      switch (action) {
        case "annotate":
        case "rect_highlight": {
          await browserAnnotateStart({ chat_id: chatId }).unwrap();
          dispatch(setAnnotateActive({ chatId, active: true }));
          break;
        }
        case "annotate_send": {
          try {
            const { selection, selectionError } = selectionRef.current;
            if (!selection)
              throw new Error(
                selectionError?.message ??
                  "Browser annotations are not available",
              );
            const annotations = selection.annotations.items;
            const screenshotResult = await browserScreenshot({
              chat_id: chatId,
              full_page: false,
            }).unwrap();
            const ext = screenshotResult.mime === "image/png" ? "png" : "jpg";
            dispatch(
              addThreadImage({
                id: chatId,
                image: {
                  name: `annotated_screenshot.${ext}`,
                  content: `data:${screenshotResult.mime};base64,${screenshotResult.data}`,
                  type: screenshotResult.mime,
                },
              }),
            );
            const annotText = formatAnnotationsText(annotations);
            insertBrowserDraft(
              formatBrowserDraftBlock(
                "Browser Annotations",
                `The screenshot has numbered annotations:\n${annotText}`,
              ),
              chatId,
            );
            await browserAnnotateClear({ chat_id: chatId })
              .unwrap()
              .catch((_: unknown) => {
                /* best-effort cleanup */
              });
          } finally {
            dispatch(setAnnotateActive({ chatId, active: false }));
          }
          break;
        }
        case "annotate_clear": {
          try {
            await browserAnnotateClear({ chat_id: chatId }).unwrap();
          } finally {
            dispatch(setAnnotateActive({ chatId, active: false }));
          }
          break;
        }

        case "screenshot":
        case "screenshot_full": {
          const fullPage = action === "screenshot_full";
          const result = await browserScreenshot({
            chat_id: chatId,
            full_page: fullPage,
          }).unwrap();
          const ext = result.mime === "image/png" ? "png" : "jpg";
          dispatch(
            addThreadImage({
              id: chatId,
              image: {
                name: fullPage ? `full_page.${ext}` : `screenshot.${ext}`,
                content: `data:${result.mime};base64,${result.data}`,
                type: result.mime,
              },
            }),
          );
          break;
        }

        case "pick_element": {
          if (!runtimeId) throw new Error("Browser selection is not available");
          const session: PickerSession = {
            runtimeId,
            completed: new Map(),
            stopped: false,
            finish: () => undefined,
          };
          const result = new Promise<BrowserSelection["picker"]["picked"]>(
            (finish) => {
              session.finish = finish;
            },
          );
          pickerRef.current = session;
          dispatch(setPickerActive({ chatId, active: true }));
          try {
            const { token } = await browserElementPick({
              chat_id: chatId,
            }).unwrap();
            if (session.stopped) {
              if (runtimeIdRef.current === session.runtimeId) cancelPicker();
              break;
            }
            session.token = token;
            if (session.completed.has(token)) {
              pickerRef.current = undefined;
              session.finish(session.completed.get(token) ?? null);
            }
            session.completed.clear();
            const picked = await result;
            if (picked) {
              const text = `Selector: ${picked.selector}\nText: ${
                picked.innerText
              }\nBbox: ${JSON.stringify(picked.bbox)}`;
              insertBrowserDraft(
                formatBrowserDraftBlock("Browser Picked Element", text),
                chatId,
              );
            }
          } finally {
            if (pickerRef.current === session) pickerRef.current = undefined;
            dispatch(setPickerActive({ chatId, active: false }));
          }
          break;
        }

        case "paste_actions":
        case "paste_console":
        case "paste_network": {
          const fieldMap = {
            paste_actions: "actions",
            paste_console: "console",
            paste_network: "network",
          } as const;
          const field = fieldMap[action as keyof typeof fieldMap];
          const result = await browserContext({
            chat_id: chatId,
            skip_cursor: true,
          }).unwrap();
          const content = JSON.stringify(
            result[field as keyof typeof result],
            null,
            2,
          );
          const title =
            action === "paste_actions"
              ? "Browser Actions"
              : action === "paste_console"
                ? "Browser Console"
                : "Browser Network";
          insertBrowserDraft(formatBrowserDraftBlock(title, content), chatId);
          break;
        }

        case "curl": {
          const result = await browserCurl({ chat_id: chatId }).unwrap();
          insertBrowserDraft(
            formatBrowserDraftBlock("Browser cURL", result.curl),
            chatId,
          );
          break;
        }

        case "summarize":
        case "extract_json": {
          const result = await browserScreenshot({
            chat_id: chatId,
            full_page: false,
          }).unwrap();
          dispatch(
            updateBrowserFrame({
              chatId,
              frame: {
                mime: result.mime,
                data: result.data,
                diff_boxes: [],
              },
            }),
          );
          dispatch(
            addThreadImage({
              id: chatId,
              image: {
                name: "screenshot.png",
                content: `data:${result.mime};base64,${result.data}`,
                type: result.mime,
              },
            }),
          );
          const message =
            action === "summarize"
              ? "Summarize this page"
              : "Extract data as JSON from tables/lists";
          insertBrowserDraft(
            formatBrowserDraftBlock("Browser Task", message),
            chatId,
          );
          break;
        }

        default:
          break;
      }
    },
    [
      browserScreenshot,
      browserContext,
      browserCurl,
      browserElementPick,
      cancelPicker,
      browserAnnotateStart,
      browserAnnotateClear,
      chatId,
      dispatch,
      runtimeId,
    ],
  );

  useEffect(() => {
    if (!nextAction || processing || processingRef.current) return;
    processingRef.current = true;
    setProcessing(true);
    dispatch(shiftPendingToolbarAction({ chatId }));

    void executeAction(nextAction)
      .catch((err: unknown) => {
        notifyError(nextAction, err);
      })
      .finally(() => {
        processingRef.current = false;
        setProcessing(false);
      });
  }, [nextAction, processing, chatId, dispatch, executeAction, notifyError]);
}
