import { bundledLanguages } from "shiki/langs";
import type { BundledLanguage } from "shiki";
import ShikiWorker from "./shiki.worker?worker&inline";
import type {
  HighlightResponse,
  ShikiHighlightResult,
} from "./shikiWorkerProtocol";

// The worker is inline so the same library works from the standalone app and
// IDE webviews. Fetch grammars lazily from the host's regular asset origin.
let worker: Worker | undefined;
let disabled = false;
let nextId = 0;
let queue: Promise<unknown> = Promise.resolve();
const registered = new Set<string>();

const aliases: Readonly<Record<string, string>> = {
  sh: "bash",
  zsh: "bash",
  "c++": "cpp",
  "c#": "csharp",
};

function stopWorker() {
  worker?.terminate();
  worker = undefined;
  disabled = true;
}

async function runHighlight(
  code: string,
  language: string,
  isDark: boolean,
  signal?: AbortSignal,
): Promise<ShikiHighlightResult> {
  if (signal?.aborted) throw new DOMException("Aborted", "AbortError");
  if (disabled || typeof Worker !== "function")
    throw new Error("Code highlighting worker unavailable");

  const lower = language.toLowerCase();
  const candidate = Object.prototype.hasOwnProperty.call(aliases, lower)
    ? aliases[lower]
    : lower;
  const hasGrammar = Object.prototype.hasOwnProperty.call(
    bundledLanguages,
    candidate,
  );
  const lang = hasGrammar ? candidate : "plaintext";
  const grammar =
    hasGrammar && !registered.has(lang)
      ? await bundledLanguages[lang as BundledLanguage]().then(
          (module) => module.default,
        )
      : undefined;
  if (signal?.aborted) throw new DOMException("Aborted", "AbortError");

  try {
    worker ??= new ShikiWorker();
  } catch (error) {
    stopWorker();
    throw error;
  }
  const current = worker;
  const id = ++nextId;
  return new Promise((resolve, reject) => {
    const finish = () => {
      clearTimeout(timer);
      current.removeEventListener("message", onMessage);
      current.removeEventListener("messageerror", onError);
      current.removeEventListener("error", onError);
    };
    const onMessage = ({ data }: MessageEvent<HighlightResponse>) => {
      if (data.id !== id) return;
      finish();
      if ("error" in data) reject(new Error(data.error));
      else {
        if (hasGrammar) registered.add(lang);
        resolve(data.result);
      }
    };
    const onError = () => {
      finish();
      stopWorker();
      reject(new Error("Code highlighting worker failed"));
    };
    const timer = setTimeout(onError, 15_000);
    current.addEventListener("message", onMessage);
    current.addEventListener("error", onError);
    current.addEventListener("messageerror", onError);
    try {
      current.postMessage({ id, code, language: lang, grammar, isDark });
    } catch {
      onError();
    }
  });
}

function highlight(
  code: string,
  language: string,
  isDark: boolean,
  signal?: AbortSignal,
) {
  // Keep just one request in flight. Work that has gone offscreen can be
  // cancelled before its grammar is loaded or it is posted to the worker.
  const result = queue.then(() => runHighlight(code, language, isDark, signal));
  queue = result.catch(() => undefined);
  return result;
}

export function useShiki() {
  return { highlight, isReady: typeof Worker === "function" && !disabled };
}
