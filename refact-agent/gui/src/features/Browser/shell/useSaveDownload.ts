import { useEffect, useRef, useState } from "react";
import { visibleText } from "../../../components/ChatContent/ToolCard/safeText";
import { useAppSelector } from "../../../hooks";
import { prepareBrowserHeaders } from "../../../services/refact/browser";
import { browserShellErrorMessage } from "../../../services/refact/browserShellApi";
import { downloadContentUrl } from "../../../services/refact/browserShell/downloads";
import type { ShellDownload } from "../../../services/refact/browserShellEvents";
import { selectConfig } from "../../Config/configSlice";

const LARGE_BLOB_BYTES = 200 * 1_024 ** 2;
const OBJECT_URL_REVOKE_DELAY_MS = 60_000;

type FilePicker = (options: { suggestedName: string }) => Promise<{
  createWritable: () => Promise<WritableStream<Uint8Array>>;
}>;

function clickDownload(url: string, filename: string) {
  const anchor = document.createElement("a");
  anchor.href = url;
  anchor.download = filename;
  anchor.referrerPolicy = "no-referrer";
  document.body.appendChild(anchor);
  try {
    anchor.click();
  } finally {
    anchor.remove();
  }
}

export function useSaveDownload(download: ShellDownload) {
  const config = useAppSelector(selectConfig);
  const [saving, setSaving] = useState(false);
  const [needsConfirmation, setNeedsConfirmation] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const pending = useRef<AbortController>();

  useEffect(() => () => pending.current?.abort(), []);

  async function save(confirmBlob = false) {
    if (pending.current !== undefined) return;
    if (download.state !== "completed" || !download.available) return;
    const controller = new AbortController();
    const { signal } = controller;
    const canceled = () => signal.aborted;
    pending.current = controller;
    setNeedsConfirmation(false);
    setError(null);
    setSaving(true);
    try {
      const url = downloadContentUrl(config, download.download_id);
      const sameOrigin =
        new URL(url, window.location.href).origin === window.location.origin;
      const filename = visibleText(download.filename)
        .replace(/[/\\]/g, "_")
        .trim();
      const suggestedName =
        filename && filename !== "." && filename !== ".."
          ? filename
          : "download";
      if (config.host === "web" && sameOrigin) {
        clickDownload(url, suggestedName);
        return;
      }
      let handle: Awaited<ReturnType<FilePicker>> | undefined;
      const picker = (window as Window & { showSaveFilePicker?: FilePicker })
        .showSaveFilePicker;
      if (picker && !confirmBlob) {
        try {
          handle = await picker.call(window, { suggestedName });
        } catch (cause) {
          if (cause instanceof DOMException && cause.name === "AbortError")
            return;
          if (
            !(cause instanceof DOMException) ||
            (cause.name !== "SecurityError" &&
              cause.name !== "NotSupportedError")
          )
            throw cause;
        }
      }
      if (canceled()) return;
      if (
        !handle &&
        !confirmBlob &&
        Math.max(download.received_bytes, download.total_bytes ?? 0) >
          LARGE_BLOB_BYTES
      ) {
        setNeedsConfirmation(true);
        return;
      }
      const response = await fetch(url, {
        credentials: "same-origin",
        headers: prepareBrowserHeaders(new Headers(), config.apiKey),
        redirect: "error",
        signal,
      });
      if (canceled()) return;
      if (!response.ok) {
        const data: unknown = await response.json().catch(() => null);
        throw new Error(
          browserShellErrorMessage({ status: response.status, data }),
        );
      }
      if (handle) {
        const body = response.body;
        if (!body) throw new Error("Download content is missing.");
        let stream: WritableStream<Uint8Array>;
        try {
          stream = await handle.createWritable();
        } catch (cause) {
          await body.cancel();
          throw cause;
        }
        await body.pipeTo(stream, { signal });
        return;
      }
      if (
        !confirmBlob &&
        Number(response.headers.get("content-length")) > LARGE_BLOB_BYTES
      ) {
        await response.body?.cancel();
        if (!canceled()) setNeedsConfirmation(true);
        return;
      }
      const blob = await response.blob();
      if (canceled()) return;
      const objectUrl = URL.createObjectURL(blob);
      try {
        clickDownload(objectUrl, suggestedName);
      } finally {
        window.setTimeout(
          () => URL.revokeObjectURL(objectUrl),
          OBJECT_URL_REVOKE_DELAY_MS,
        );
      }
    } catch (cause) {
      if (canceled()) return;
      setError(
        visibleText(
          cause instanceof Error
            ? cause.message
            : "Could not save the download.",
        ),
      );
    } finally {
      pending.current = undefined;
      if (!canceled()) setSaving(false);
    }
  }

  return {
    save,
    saving,
    error,
    needsConfirmation,
    dismissWarning: () => setNeedsConfirmation(false),
  };
}
