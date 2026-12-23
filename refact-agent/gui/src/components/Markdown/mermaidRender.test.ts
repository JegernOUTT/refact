import { expect, test } from "vitest";
import { renderMermaid } from "./mermaidRender";

test("a diagram that cannot be parsed leaves nothing in the page", async () => {
  const before = document.body.innerHTML;
  await expect(
    renderMermaid("light", "broken", "sequenceDiagram\n  A->>"),
  ).rejects.toThrow();
  expect(document.body.innerHTML).toBe(before);
});
