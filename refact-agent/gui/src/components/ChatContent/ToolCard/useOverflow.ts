import { useEffect, useState, type RefObject } from "react";

/** Whether the element holds more than it shows. Measured again with other content. */
export function useOverflow(ref: RefObject<HTMLElement>, content: unknown) {
  const [overflows, setOverflows] = useState(false);
  useEffect(() => {
    const node = ref.current;
    if (!node) return;
    const measure = () =>
      setOverflows(node.scrollHeight > node.clientHeight + 1);
    measure();
    const observer =
      typeof ResizeObserver === "undefined"
        ? undefined
        : new ResizeObserver(measure);
    observer?.observe(node);
    return () => observer?.disconnect();
  }, [ref, content]);
  return overflows;
}
