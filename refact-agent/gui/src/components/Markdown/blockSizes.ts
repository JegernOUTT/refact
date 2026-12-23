// Rendered sizes of slow blocks (diagrams, HTML previews), keyed by content.
// A block mounted again after virtualization, or after a reload, reserves its
// final size at once instead of growing under the reader.

export type BlockSize = { width: number; height: number };

const STORAGE_KEY = "refact.blockSizes.v1";
const LIMIT = 2000;
const SAVE_DELAY_MS = 1000;

const sizes = new Map<string, BlockSize>();
let loaded = false;
let saveTimer: ReturnType<typeof setTimeout> | undefined;

function storage(): Storage | null {
  try {
    return typeof window === "undefined" ? null : window.localStorage;
  } catch {
    // Storage can be denied (sandboxed or privacy settings): keep sizes in memory.
    return null;
  }
}

function isSize(value: unknown): value is [string, number, number] {
  return (
    Array.isArray(value) &&
    value.length === 3 &&
    typeof value[0] === "string" &&
    Number.isFinite(value[1]) &&
    Number.isFinite(value[2])
  );
}

function load() {
  if (loaded) return;
  loaded = true;
  const raw = storage()?.getItem(STORAGE_KEY);
  if (!raw) return;
  let entries: unknown;
  try {
    entries = JSON.parse(raw);
  } catch {
    return;
  }
  if (!Array.isArray(entries)) return;
  for (const entry of entries)
    if (isSize(entry))
      sizes.set(entry[0], { width: entry[1], height: entry[2] });
}

function save() {
  if (saveTimer !== undefined) return;
  saveTimer = setTimeout(() => {
    saveTimer = undefined;
    const target = storage();
    if (!target) return;
    const entries = [...sizes].map(([key, size]) => [
      key,
      size.width,
      size.height,
    ]);
    try {
      target.setItem(STORAGE_KEY, JSON.stringify(entries));
    } catch {
      // A full quota only loses persistence; the in-memory sizes still apply.
    }
  }, SAVE_DELAY_MS);
}

export function blockSize(key: string): BlockSize | undefined {
  load();
  const size = sizes.get(key);
  if (size) {
    sizes.delete(key);
    sizes.set(key, size);
  }
  return size;
}

export function rememberBlockSize(key: string, size: BlockSize) {
  load();
  const previous = sizes.get(key);
  sizes.delete(key);
  sizes.set(key, size);
  while (sizes.size > LIMIT) {
    const oldest = sizes.keys().next().value;
    if (oldest === undefined) break;
    sizes.delete(oldest);
  }
  if (previous?.width !== size.width || previous.height !== size.height) save();
}

export function clearBlockSizes() {
  sizes.clear();
  loaded = true;
  if (saveTimer !== undefined) clearTimeout(saveTimer);
  saveTimer = undefined;
  storage()?.removeItem(STORAGE_KEY);
}

// 53-bit string hash (cyrb53): cache keys only, collisions merely mis-size a
// placeholder until the block renders.
export function contentHash(text: string): string {
  let h1 = 0xdeadbeef;
  let h2 = 0x41c6ce57;
  for (let i = 0; i < text.length; i++) {
    const ch = text.charCodeAt(i);
    h1 = Math.imul(h1 ^ ch, 2654435761);
    h2 = Math.imul(h2 ^ ch, 1597334677);
  }
  h1 = Math.imul(h1 ^ (h1 >>> 16), 2246822507);
  h1 ^= Math.imul(h2 ^ (h2 >>> 13), 3266489909);
  h2 = Math.imul(h2 ^ (h2 >>> 16), 2246822507);
  h2 ^= Math.imul(h1 ^ (h1 >>> 13), 3266489909);
  return (4294967296 * (2097151 & h2) + (h1 >>> 0)).toString(36);
}
