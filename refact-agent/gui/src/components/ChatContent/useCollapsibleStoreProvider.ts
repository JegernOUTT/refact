import { useMemo } from "react";
import type { CollapsibleStore } from "./CollapsibleStore";

const DISCLOSURES = 256;

export function useCollapsibleStoreProvider(
  resetKey: string,
  initial?: ReadonlyMap<string, boolean>,
) {
  return useMemo(() => {
    const values = new Map(initial);
    const store: CollapsibleStore = {
      get: (key) => values.get(key),
      set: (key, open) => {
        values.delete(key);
        if (values.size >= DISCLOSURES)
          values.delete(values.keys().next().value ?? "");
        values.set(key, open);
      },
    };
    return { store, values, sessionKey: resetKey };
  }, [resetKey, initial]);
}
