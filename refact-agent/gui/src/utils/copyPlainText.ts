export async function copyPlainText(text: string, isCurrent: () => boolean) {
  if (!isCurrent()) return false;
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

export async function copyLink(text: string, isCurrent: () => boolean) {
  if (!(await copyPlainText(text, isCurrent)))
    throw new Error("Copy unavailable");
}
