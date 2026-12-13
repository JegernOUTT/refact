export function appendSelectionQuote(draft: string, selection: string): string {
  // Browser selections can include paragraph boundaries. Keep code indentation,
  // trailing spaces and blank lines *within* the block intact.
  const text = selection.replace(/\r\n?/g, "\n").replace(/^\n+|\n+$/g, "");
  if (!text.trim()) return draft;
  const quote = text
    .split("\n")
    .map((line) => `> ${line}`)
    .join("\n");
  const gap =
    !draft || /\n[ \t]*\r?\n$/.test(draft)
      ? ""
      : draft.endsWith("\n")
        ? "\n"
        : "\n\n";
  return `${draft}${gap}${quote}\n\n`;
}
