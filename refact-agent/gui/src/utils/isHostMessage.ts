export function isHostFrame(source: MessageEventSource | null): boolean {
  if (!source) return false;
  if (source === window || source === window.parent) return true;
  try {
    return "frames" in source && Array.prototype.includes.call(source, window);
  } catch {
    return false;
  }
}

export function isHostMessage(event: MessageEvent): boolean {
  return event.source === null || isHostFrame(event.source);
}
