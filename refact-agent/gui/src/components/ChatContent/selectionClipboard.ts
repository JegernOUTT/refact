// Keep the original range (and focus) intact on failure. On HTTP or when
// permissions are denied, copy just that range as plain text via the browser.
export async function copySelection(text: string, isCurrent: () => boolean) {
  try {
    if (
      typeof navigator.clipboard !== "undefined" &&
      typeof navigator.clipboard.writeText === "function"
    ) {
      await navigator.clipboard.writeText(text);
      return true;
    }
  } catch {
    // Some embedded hosts expose the API but reject the write.
  }
  if (!isCurrent()) return false;
  let written = false;
  const onCopy = (event: ClipboardEvent) => {
    if (!event.clipboardData) return;
    event.clipboardData.setData("text/plain", text);
    event.preventDefault();
    written = true;
  };
  document.addEventListener("copy", onCopy);
  try {
    return document.execCommand("copy") && written;
  } catch {
    return false;
  } finally {
    document.removeEventListener("copy", onCopy);
  }
}
