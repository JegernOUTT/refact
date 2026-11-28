import { createHighlighterCore } from "shiki/core";
import { createOnigurumaEngine } from "shiki/engine/oniguruma";
import wasm from "shiki/wasm";
import light from "shiki/themes/github-light.mjs";
import dark from "shiki/themes/github-dark.mjs";
import type {
  HighlightRequest,
  HighlightResponse,
} from "./shikiWorkerProtocol";

let highlighter: ReturnType<typeof createHighlighterCore> | undefined;

self.addEventListener("message", (event: MessageEvent<HighlightRequest>) => {
  const { id, code, language, grammar, isDark } = event.data;
  void (async () => {
    let response: HighlightResponse;
    try {
      const instance = await (highlighter ??= createHighlighterCore({
        themes: [light, dark],
        engine: createOnigurumaEngine(wasm),
      }));
      if (grammar && !instance.getLoadedLanguages().includes(language)) {
        instance.loadLanguageSync(grammar);
      }
      const lang = instance.getLoadedLanguages().includes(language)
        ? language
        : "plaintext";
      response = {
        id,
        result: {
          html: instance.codeToHtml(code, {
            lang,
            theme: isDark ? "github-dark" : "github-light",
          }),
          language: lang,
        },
      };
    } catch {
      response = { id, error: "Could not highlight code" };
    }
    self.postMessage(response);
  })();
});
