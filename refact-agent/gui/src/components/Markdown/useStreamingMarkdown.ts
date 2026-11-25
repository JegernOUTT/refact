import {
  useDeferredValue,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
} from "react";

const STREAMING_MARKDOWN_UPDATE_MS = 150;

export function useStreamingMarkdown(
  text: string | null,
  isStreaming: boolean,
): string | null {
  const deferredText = useDeferredValue(text);
  const [mountedText, setMountedText] = useState(text);
  const hasStreamingText = useRef(false);
  const latestTextRef = useRef(text);
  const timerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  useLayoutEffect(() => {
    if (!isStreaming) {
      hasStreamingText.current = false;
      if (timerRef.current !== null) {
        clearTimeout(timerRef.current);
        timerRef.current = null;
      }
      setMountedText(text);
      return;
    }

    if (!hasStreamingText.current && text !== null && /\S/.test(text)) {
      hasStreamingText.current = true;
      setMountedText(text);
    }
  }, [isStreaming, text]);

  useEffect(() => {
    latestTextRef.current = deferredText;
    if (
      !isStreaming ||
      !hasStreamingText.current ||
      deferredText === mountedText
    )
      return;
    if (timerRef.current !== null) return;

    timerRef.current = setTimeout(() => {
      timerRef.current = null;
      setMountedText(latestTextRef.current);
    }, STREAMING_MARKDOWN_UPDATE_MS);
  }, [deferredText, isStreaming, mountedText]);

  useEffect(() => {
    return () => {
      if (timerRef.current !== null) {
        clearTimeout(timerRef.current);
        timerRef.current = null;
      }
    };
  }, []);

  return isStreaming ? mountedText : text;
}
