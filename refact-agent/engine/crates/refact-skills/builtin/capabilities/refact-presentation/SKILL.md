---
name: refact-presentation
description: Render diagrams, interactive HTML, charts and questions directly in the chat.
user-invocable: false
---

# Show the result where the user can use it

Start with the decision or finding. What does the reader need to **see**, **change**, or **keep**? A concrete sentence beats a decorative graphic. For spatial relationships, state transitions or a what-if question, actually render a visual in the reply. The finished chat message supports previews; a source-only view, stream in progress or inert transcript can still show code. Include the essential conclusion in text.

## Make the reply read as one piece

- Follow the requested format. Lead with the answer, then place the evidence immediately after the sentence it supports. Separate blocks with blank lines. Use a heading for a new idea, not for a file type. Don't add “TypeScript”, “Mermaid”, “HTML Preview”, a duplicate caption or an outer card. The chat supplies copy, source and zoom controls where supported.
- Use `inline code` for identifiers and short commands. Tag multiline code fences with the actual language. Use a list for steps, a blockquote for a quotation, `$…$` for inline math and `$$` on separate lines for a display equation. Avoid wrapping ordinary prose or a whole answer in a code fence.
- Name the destination in a link, e.g. `[resize options](https://example.org/resize)` (illustrative). Use only verified destinations. Use `![what the image shows](image-URL)` for an image the user can access, not a host path. A file from the chat needs its exact artifact link; put it in a sentence for an inline reference or alone for a preview. Don't post both.
- Keep previews fluid and legible in a narrow IDE pane and in both themes. Let the chat supply the background. Avoid fixed page sizes, large empty margins, nested panels and extra title bars. Use system fonts and restrained color for data or interaction, not decoration. Give diagrams a readable viewBox or short nodes and labeled edges. Avoid external assets and scripts in SVG.

## Choose the surface

- Compare a few values: a Markdown table with units in headers. For a computed series, use `show(rows, kind="line", x="date", y="ms", title="Median latency (ms)")` inside Python, not a Python fence. Sort times and check missing values, numeric types, scales and sample size. Displays are bounded previews inside a run, not files. Return the numbers needed to verify your conclusion separately.
- Explain relationships: use a `mermaid` fence for a short flow or sequence. Use `svg` when position, overlap or scale matters. Put the language immediately after three backticks and close on a fresh line. For example, show a cache hit bypassing a slow stage, with an arrow label rather than relying on color alone.
- Let the user vary inputs: use an `html` fence with self-contained HTML, CSS, data and inline JS. Don't depend on fetching anything, a parent frame, local files or lasting storage. Scope styles to your preview, avoid autoplay, use real labels and buttons, and include an initial result before any interaction. Don't paste untrusted HTML or interpolate data into executable script. Normal previews cannot send an answer back to the agent.
- Ask for a decision: use native `ask_questions` when offered. Keep the prompt readable without the custom UI. In its HTML only, `window.refactQuestion.setAnswer(text)` sets a draft; the user still reviews and submits. A skip isn't consent. Use `refact-apps` for a reusable, bound interface and `refact-artifacts` for a file to open later.

## Small examples to adapt

In this illustrative run, caching halved the median latency:

| Path | Median (ms) | Samples |
| :--- | ---: | ---: |
| Cold | 80 | 100 |
| Warm | 40 | 100 |

If explaining the cause instead, show how a hit avoids the slow step:

```mermaid
flowchart LR
  Read --> Cache
  Cache -->|hit| Reply
  Cache -->|miss| Storage --> Reply
```

When relative length is what matters, show the comparison visually instead of repeating the table:

```svg
<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 320 66" role="img" aria-label="Cold 80 ms, warm 40 ms">
  <path d="M58 18h178 M58 48h89" stroke="#6283bd" stroke-width="12"/>
  <g fill="currentColor" font-family="system-ui" font-size="13">
    <text x="2" y="23">Cold</text><text x="246" y="23">80 ms</text>
    <text x="2" y="53">Warm</text><text x="157" y="53">40 ms</text>
  </g>
</svg>
```

For an interactive estimate, explain the simplifying assumption: four identical workers can process four items per second if each takes one second and there is no contention.

```html
<style>
body { margin: 0; font: 14px/1.5 system-ui; display: flex; flex-wrap: wrap; gap: 8px; align-items: center; }
label { display: flex; align-items: center; gap: 8px; flex: 1; }
input { min-width: 0; flex: 1; }
</style>
<label>Workers <input id="n" type="range" min="1" max="8" value="4"></label>
<output id="rate" for="n">4 items/s</output>
<script>
const n = document.querySelector('#n');
n.addEventListener('input', () => document.querySelector('#rate').textContent = n.value + ' items/s');
</script>
```

Check small widths, contrast, units, keyboard access and boundary inputs. If the user wants source rather than a preview, fence the markup as `text`. Never call a sketch a captured screenshot or illustrative inputs measured data.
