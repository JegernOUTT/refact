let owner: string | undefined;
const listeners = new Set<() => void>();

export function watchMicrophone(listener: () => void) {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

export const microphoneBusy = () => owner !== undefined;

export function claimMicrophone(id: string) {
  if (owner !== undefined) return false;
  owner = id;
  listeners.forEach((listener) => listener());
  return true;
}

export function releaseMicrophone(id: string) {
  if (owner !== id) return;
  owner = undefined;
  listeners.forEach((listener) => listener());
}
