import { afterEach, describe, expect, it, vi } from "vitest";
import {
  APP_UI_STYLE_ID,
  appUiKitRuntime,
  type AppUiKit,
  type AppUiTone,
} from "./appUiKit";

const hostile = '<img src=x onerror="alert(1)"><script>bad()</script>';

afterEach(() => {
  document.body.replaceChildren();
  document.getElementById(APP_UI_STYLE_ID)?.remove();
  vi.useRealTimers();
});

const key = (target: Element, name: string) =>
  target.dispatchEvent(
    new KeyboardEvent("keydown", {
      key: name,
      bubbles: true,
      cancelable: true,
    }),
  );

describe("refactApp.ui", () => {
  it("renders untrusted values only as text and rejects unsafe markup", () => {
    const ui = appUiKitRuntime(document);
    const table = ui.table({
      caption: hostile,
      columns: ["name", { key: "meta", label: hostile }],
      rows: [{ name: hostile, meta: { nested: hostile } }],
    });
    const node = ui.el("p", { "aria-label": hostile, class: "note" }, [
      hostile,
      ui.text(42),
      table,
    ]);
    document.body.append(node);
    expect(document.body.querySelector("img, script")).toBeNull();
    const cells = node.querySelectorAll("td");
    expect(cells[0].textContent).toBe(hostile);
    expect(cells[1].textContent).toBe(JSON.stringify({ nested: hostile }));
    expect(node.querySelector("caption")?.textContent).toBe(hostile);
    expect(node.getAttribute("aria-label")).toBe(hostile);
    expect(node.firstChild?.textContent).toBe(hostile);
    expect(() => ui.el("script")).toThrow(/unsupported tag script/);
    expect(() => ui.el("iframe")).toThrow(/unsupported tag/);
    expect(() => ui.el("div", { onclick: "steal()" })).toThrow(
      /unsupported attribute onclick/,
    );
    expect(() => ui.el("div", { style: "color:red" })).toThrow(
      /unsupported attribute style/,
    );
    expect(() => ui.el("a", { href: "javascript:steal()" })).toThrow();
    expect(() => ui.el("div", { class: 'x" onload="y' })).toThrow(/class/);
  });

  it("injects one zero-specificity stylesheet built from design tokens", () => {
    const ui = appUiKitRuntime(document);
    ui.status();
    ui.table({ columns: ["a"] });
    appUiKitRuntime(document).barChart();
    const styles = document.querySelectorAll(`#${APP_UI_STYLE_ID}`);
    expect(styles).toHaveLength(1);
    const css = styles[0].textContent ?? "";
    expect(css).toContain("var(--rf-chart-1)");
    expect(css).toContain("var(--rf-space-2)");
    expect(css).not.toMatch(/#[0-9a-f]{3,8}\b|rgba?\(/i);
    expect(css).not.toMatch(/[<>]/);
    const rules = css
      .replace(/@keyframes[^{]*\{(?:[^{}]*\{[^}]*\})*\}/g, "")
      .replace(/@media[^{]*\{/g, "")
      .split("}")
      .map((rule) => rule.split("{")[0].trim())
      .filter(Boolean);
    expect(rules.length).toBeGreaterThan(10);
    for (const selector of rules) expect(selector).toMatch(/^:where\(/);
  });

  it("renders an accessible, sortable and bounded table", () => {
    const ui = appUiKitRuntime(document);
    const clicked = vi.fn();
    const table = ui.table({
      caption: "Builds",
      columns: [
        { key: "name", label: "Name" },
        { key: "ms", label: "Duration", align: "end" },
        { key: "note", label: "Note", sortable: false },
      ],
      rows: [
        { name: "b", ms: 30 },
        { name: "a", ms: 5 },
        { name: "c", ms: 100 },
      ],
      maxRows: 2,
      onRowClick: clicked,
    });
    document.body.append(table.el);
    const names = () =>
      Array.from(table.el.querySelectorAll("tbody tr")).map(
        (row) => row.firstElementChild?.textContent,
      );
    expect(table.el.getAttribute("role")).toBe("region");
    expect(table.el.getAttribute("aria-label")).toBe("Builds");
    const headers = table.el.querySelectorAll("th");
    expect(Array.from(headers, (th) => th.getAttribute("scope"))).toEqual([
      "col",
      "col",
      "col",
    ]);
    expect(headers[2].querySelector("button")).toBeNull();
    expect(headers[2].hasAttribute("aria-sort")).toBe(false);
    expect(names()).toEqual(["b", "a"]);
    expect(table.el.querySelector(".rf-ui-table-more")?.textContent).toBe(
      "Showing 2 of 3 rows",
    );
    const sortByDuration = headers[1].querySelector("button");
    if (!sortByDuration) throw new Error("sort button missing");
    sortByDuration.click();
    expect(headers[1].getAttribute("aria-sort")).toBe("ascending");
    expect(headers[0].getAttribute("aria-sort")).toBe("none");
    expect(names()).toEqual(["a", "b"]);
    sortByDuration.click();
    expect(headers[1].getAttribute("aria-sort")).toBe("descending");
    expect(names()).toEqual(["c", "b"]);
    const first = table.el.querySelector("tbody tr");
    if (!first) throw new Error("row missing");
    expect(first.getAttribute("tabindex")).toBe("0");
    key(first, "Enter");
    expect(clicked).toHaveBeenCalledWith({ name: "c", ms: 100 }, 2);
    expect(
      table.el.querySelector("tbody td[data-align=end]")?.textContent,
    ).toBe("100");
    table.update([]);
    expect(table.el.querySelector(".rf-ui-empty")?.textContent).toBe("No rows");
    expect(
      table.el.querySelector<HTMLElement>(".rf-ui-table-more")?.hidden,
    ).toBe(true);
    expect(() => table.update("rows" as unknown as unknown[])).toThrow(
      /rows must be an array/,
    );
    expect(() => ui.table({ columns: [] })).toThrow(/columns/);
  });

  it("debounces a labelled filter input and filters rows as text", () => {
    vi.useFakeTimers();
    const ui = appUiKitRuntime(document);
    const onChange = vi.fn();
    const filter = ui.filterInput({
      label: "Filter builds",
      debounceMs: 100,
      onChange,
    });
    document.body.append(filter.el);
    const label = filter.el.querySelector("label");
    expect(label?.htmlFor).toBe(filter.input.id);
    expect(label?.textContent).toBe("Filter builds");
    expect(filter.input.type).toBe("search");
    filter.input.value = "Ab";
    filter.input.dispatchEvent(new Event("input"));
    vi.advanceTimersByTime(50);
    expect(onChange).not.toHaveBeenCalled();
    vi.advanceTimersByTime(60);
    expect(onChange).toHaveBeenCalledWith("Ab");
    key(filter.input, "Escape");
    expect(filter.value).toBe("");
    expect(onChange).toHaveBeenLastCalledWith("");
    filter.input.value = "late";
    filter.input.dispatchEvent(new Event("input"));
    filter.destroy();
    vi.advanceTimersByTime(500);
    expect(onChange).toHaveBeenCalledTimes(2);
    expect(document.body.contains(filter.el)).toBe(false);
    const rows = [
      { name: "Alpha", owner: "zed" },
      { name: "beta", owner: "alpha team" },
    ];
    expect(ui.filter(rows, "ALPHA")).toEqual(rows);
    expect(ui.filter(rows, "alpha", ["name"])).toEqual([rows[0]]);
    expect(ui.filter(rows, "  ")).toEqual(rows);
    expect(
      ui.filter(
        [
          ["x", 1],
          ["y", 2],
        ],
        "2",
      ),
    ).toEqual([["y", 2]]);
  });

  it("keeps one status live region and expresses urgency through aria-live", () => {
    const ui = appUiKitRuntime(document);
    const status = ui.status({ text: "Loading", tone: "info" });
    expect(status.el.getAttribute("role")).toBe("status");
    expect(status.el.getAttribute("aria-live")).toBe("polite");
    expect(status.el.getAttribute("data-tone")).toBe("info");
    expect(status.el.textContent).toBe("Loading");
    status.set(hostile, "danger");
    expect(status.el.getAttribute("role")).toBe("status");
    expect(status.el.getAttribute("aria-live")).toBe("assertive");
    expect(status.el.textContent).toBe(hostile);
    expect(status.el.children).toHaveLength(0);
    status.set("Done", "bogus" as AppUiTone);
    expect(status.el.getAttribute("data-tone")).toBe("neutral");
    status.busy(true);
    expect(status.el.getAttribute("aria-busy")).toBe("true");
  });

  it("follows the WAI-ARIA tabs pattern with roving focus", () => {
    const ui = appUiKitRuntime(document);
    const onChange = vi.fn();
    const tabs = ui.tabs({
      label: "Views",
      tabs: [
        { id: "overview", label: "Overview" },
        { id: "details", label: hostile },
        { id: "raw" },
      ],
      onChange,
    });
    document.body.append(tabs.el);
    const list = tabs.el.querySelector("[role=tablist]");
    expect(list?.getAttribute("aria-label")).toBe("Views");
    const buttons = Array.from(
      tabs.el.querySelectorAll<HTMLButtonElement>("[role=tab]"),
    );
    expect(buttons.map((b) => b.textContent)).toEqual([
      "Overview",
      hostile,
      "raw",
    ]);
    for (const button of buttons) {
      const panel = document.getElementById(
        button.getAttribute("aria-controls") ?? "",
      );
      expect(panel?.getAttribute("role")).toBe("tabpanel");
      expect(panel?.getAttribute("aria-labelledby")).toBe(button.id);
    }
    const state = () =>
      buttons.map((b) => [
        b.getAttribute("aria-selected"),
        b.tabIndex,
        tabs.panel(["overview", "details", "raw"][buttons.indexOf(b)]).hidden,
      ]);
    expect(tabs.selected).toBe("overview");
    expect(state()).toEqual([
      ["true", 0, false],
      ["false", -1, true],
      ["false", -1, true],
    ]);
    buttons[0].focus();
    key(buttons[0], "ArrowRight");
    expect(tabs.selected).toBe("details");
    expect(document.activeElement).toBe(buttons[1]);
    expect(onChange).toHaveBeenLastCalledWith("details");
    key(buttons[1], "End");
    expect(tabs.selected).toBe("raw");
    key(buttons[2], "ArrowRight");
    expect(tabs.selected).toBe("overview");
    key(buttons[0], "ArrowLeft");
    expect(tabs.selected).toBe("raw");
    key(buttons[2], "Home");
    expect(tabs.selected).toBe("overview");
    buttons[1].click();
    expect(tabs.selected).toBe("details");
    tabs.select("details");
    expect(onChange).toHaveBeenCalledTimes(6);
    expect(() => tabs.panel("missing")).toThrow(/unknown tab/);
    expect(() => ui.tabs({ tabs: [{ id: "a" }, { id: "a" }] })).toThrow(
      /invalid tab id/,
    );
    expect(() => ui.tabs({ tabs: [{ id: "bad id" }] })).toThrow(
      /invalid tab id/,
    );
  });

  it("draws a text-labelled bar chart that ignores non-finite values", () => {
    const ui = appUiKitRuntime(document);
    const chart = ui.barChart({
      label: "CPU by host",
      colorful: true,
      format: (value) => `${value}%`,
      data: [
        { label: "a", value: 50 },
        { label: "b", value: 100 },
        { label: hostile, value: Number.NaN },
        { label: "neg", value: -5 },
      ],
    });
    document.body.append(chart.el);
    const caption = chart.el.querySelector("figcaption");
    expect(caption?.textContent).toBe("CPU by host");
    expect(chart.el.querySelector("ul")?.getAttribute("aria-labelledby")).toBe(
      caption?.id,
    );
    const fills = Array.from(
      chart.el.querySelectorAll<HTMLElement>(".rf-ui-bar-fill"),
    );
    expect(fills.map((fill) => fill.style.width)).toEqual([
      "50%",
      "100%",
      "0%",
      "0%",
    ]);
    expect(fills[1].style.getPropertyValue("--rf-ui-bar-color")).toBe(
      "var(--rf-chart-2)",
    );
    expect(
      Array.from(
        chart.el.querySelectorAll(".rf-ui-bar-value"),
        (v) => v.textContent,
      ),
    ).toEqual(["50%", "100%", "\u2014", "-5%"]);
    expect(
      chart.el.querySelector(".rf-ui-bar-track")?.getAttribute("aria-hidden"),
    ).toBe("true");
    expect(chart.el.querySelector("img, script")).toBeNull();
    chart.update([]);
    expect(chart.el.querySelectorAll("li")).toHaveLength(0);
    expect(() => chart.update({} as unknown as [])).toThrow(/array/);
  });

  it("creates plain buttons with safe labels", () => {
    const ui = appUiKitRuntime(document);
    const onClick = vi.fn();
    const button = ui.button({ label: hostile, onClick });
    expect(button.el.type).toBe("button");
    expect(button.el.textContent).toBe(hostile);
    button.el.click();
    expect(onClick).toHaveBeenCalledOnce();
    button.setDisabled(true);
    expect(button.el.disabled).toBe(true);
  });
  it("pages and sorts a grid behind a labelled pager", () => {
    const ui = appUiKitRuntime(document);
    const onSortChange = vi.fn();
    const rows = [
      { name: "e", ms: 5 },
      { name: "a", ms: 1 },
      { name: "c", ms: 3 },
      { name: "b", ms: 2 },
      { name: "d", ms: 4 },
    ];
    const grid = ui.table({
      caption: "Runs",
      columns: [
        "name",
        { key: "ms", label: "Duration", align: "end" },
        { key: "note", sortable: false },
      ],
      rows,
      pageSize: 2,
      onSortChange,
    });
    document.body.append(grid.el);
    const names = () =>
      Array.from(
        grid.el.querySelectorAll("tbody tr"),
        (row) => row.firstElementChild?.textContent,
      );
    const pager = grid.el.querySelector<HTMLElement>("nav.rf-ui-pager");
    const [prev, next] = Array.from(pager?.querySelectorAll("button") ?? []);
    const range = pager?.querySelector("[role=status]");
    expect(pager?.hidden).toBe(false);
    expect(pager?.getAttribute("aria-label")).toBe("Runs pagination");
    expect(
      grid.el.querySelector<HTMLElement>(".rf-ui-table-more")?.hidden,
    ).toBe(true);
    expect(names()).toEqual(["e", "a"]);
    expect(range?.textContent).toBe("Rows 1\u20132 of 5");
    expect(prev.disabled).toBe(true);
    expect([grid.page, grid.pageCount]).toEqual([0, 3]);
    next.click();
    expect(names()).toEqual(["c", "b"]);
    expect(range?.textContent).toBe("Rows 3\u20134 of 5");
    next.click();
    expect(names()).toEqual(["d"]);
    expect(next.disabled).toBe(true);
    grid.el.querySelector<HTMLButtonElement>("th button")?.click();
    expect(onSortChange).toHaveBeenLastCalledWith("name", "ascending");
    expect(grid.page).toBe(0);
    expect(names()).toEqual(["a", "b"]);
    grid.sortBy("ms", "descending");
    expect(names()).toEqual(["e", "d"]);
    expect(onSortChange).toHaveBeenCalledTimes(1);
    grid.setPage(99);
    expect(grid.page).toBe(2);
    expect(names()).toEqual(["a"]);
    grid.update(rows.slice(0, 3));
    expect(grid.page).toBe(1);
    expect(range?.textContent).toBe("Rows 3\u20133 of 3");
    grid.update(rows.slice(0, 2));
    expect(pager?.hidden).toBe(true);
    grid.sortBy(null);
    expect(grid.el.querySelector("th")?.getAttribute("aria-sort")).toBe("none");
    expect(() => grid.sortBy("missing")).toThrow(/unknown column/);
    expect(() => grid.sortBy("note")).toThrow(/not sortable/);
  });

  it("keeps an agent timeline bounded, text-only and announced by tone", () => {
    const ui = appUiKitRuntime(document);
    const onSelect = vi.fn();
    const timeline = ui.timeline({
      label: "Agent activity",
      maxItems: 3,
      items: Array.from({ length: 5 }, (_, i) => ({
        id: `e${i}`,
        title: `Step ${i}`,
        actor: "agent-1",
      })),
      formatTime: (date) => date.toISOString().slice(11, 19),
      onSelect,
    });
    document.body.append(timeline.el);
    const titles = (root: HTMLElement) =>
      Array.from(
        root.querySelectorAll(".rf-ui-tl-title"),
        (node) => node.textContent,
      );
    expect(timeline.el.getAttribute("aria-label")).toBe("Agent activity");
    expect(timeline.size).toBe(3);
    expect(titles(timeline.el)).toEqual(["Step 2", "Step 3", "Step 4"]);
    expect(timeline.el.firstElementChild?.textContent).toBe(
      "2 earlier events not shown",
    );
    timeline.append({
      title: hostile,
      tone: "danger",
      detail: "x".repeat(5000),
      time: Date.UTC(2024, 0, 2, 3, 4, 5),
      evidence: Array.from({ length: 10 }, (_, i) => `file${i}.ts:${i}`),
    });
    expect(timeline.size).toBe(3);
    expect(titles(timeline.el)).toEqual([
      "Step 3",
      "Step 4",
      "Error: " + hostile,
    ]);
    expect(timeline.el.firstElementChild?.textContent).toBe(
      "3 earlier events not shown",
    );
    const last = timeline.el.querySelector<HTMLElement>(
      ".rf-ui-tl-item:last-child",
    );
    expect(last?.getAttribute("data-tone")).toBe("danger");
    expect(last?.querySelector(".rf-ui-visually-hidden")?.textContent).toBe(
      "Error: ",
    );
    expect(
      last?.querySelector(".rf-ui-tl-marker")?.getAttribute("aria-hidden"),
    ).toBe("true");
    const time = last?.querySelector("time");
    expect(time?.getAttribute("datetime")).toBe("2024-01-02T03:04:05.000Z");
    expect(time?.textContent).toBe("03:04:05");
    expect(last?.querySelector(".rf-ui-tl-detail")?.textContent).toHaveLength(
      4001,
    );
    expect(last?.querySelectorAll(".rf-ui-tl-evidence code")).toHaveLength(8);
    expect(last?.querySelector(".rf-ui-tl-more")?.textContent).toBe("+2 more");
    expect(timeline.el.querySelector("img, script")).toBeNull();
    last?.querySelector("button")?.click();
    expect(onSelect).toHaveBeenCalledWith(
      expect.objectContaining({ tone: "danger" }),
    );
    timeline.update([]);
    expect(timeline.size).toBe(0);
    const notes = timeline.el.querySelectorAll<HTMLElement>(".rf-ui-note");
    expect(
      Array.from(notes, (note) => [note.hidden, note.textContent]),
    ).toEqual([
      [true, ""],
      [false, "No events yet"],
    ]);
    expect(() => timeline.update("x" as unknown as [])).toThrow(/array/);

    const newest = ui.timeline({
      order: "newest-first",
      items: [{ title: "old" }, { title: "new" }],
    });
    newest.append({ title: "newer", time: "step 3" });
    expect(titles(newest.el)).toEqual(["newer", "new", "old"]);
    expect(newest.el.querySelector(".rf-ui-tl-meta")?.textContent).toBe(
      "step 3",
    );
    expect(newest.el.querySelector("time, button")).toBeNull();
  });

  it("draws an accessible SVG line chart with gaps and bounded series", () => {
    const ui = appUiKitRuntime(document);
    const chart = ui.lineChart({
      label: "Latency",
      format: (value) => `${value}ms`,
      xLabels: ["09:00", "09:01", "09:02", "09:03"],
      series: [
        { label: hostile, values: [0, 10, null, 5] },
        { label: "p50", values: [2, Number.NaN, 4, 6] },
      ],
    });
    document.body.append(chart.el);
    const svg = chart.el.querySelector("svg");
    expect(svg?.namespaceURI).toBe("http://www.w3.org/2000/svg");
    expect(svg?.getAttribute("role")).toBe("img");
    expect(svg?.style.height).toBe("160px");
    const [captionId, summaryId] = (
      svg?.getAttribute("aria-labelledby") ?? ""
    ).split(" ");
    expect(document.getElementById(captionId)?.textContent).toBe("Latency");
    expect(document.getElementById(summaryId)?.textContent).toBe(
      "2 series, 4 points, range 0ms to 10ms, from 09:00 to 09:03",
    );
    const lines = () =>
      Array.from(chart.el.querySelectorAll("polyline"), (line) => [
        line.getAttribute("class"),
        line.getAttribute("points"),
      ]);
    expect(lines()).toEqual([
      ["rf-ui-series rf-ui-series-1", "0,300 333.3,0"],
      ["rf-ui-series rf-ui-series-1", "1000,150 1000,150"],
      ["rf-ui-series rf-ui-series-2", "0,240 0,240"],
      ["rf-ui-series rf-ui-series-2", "666.7,180 1000,120"],
    ]);
    expect(chart.el.querySelectorAll("line.rf-ui-grid")).toHaveLength(3);
    expect(
      Array.from(
        chart.el.querySelectorAll(".rf-ui-line-axis span"),
        (n) => n.textContent,
      ),
    ).toEqual(["10ms", "0ms"]);
    expect(
      Array.from(
        chart.el.querySelectorAll(".rf-ui-line-x span"),
        (n) => n.textContent,
      ),
    ).toEqual(["09:00", "09:03"]);
    expect(chart.el.querySelector(".rf-ui-legend li")?.textContent).toBe(
      hostile + ", latest 5ms, min 0ms, max 10ms",
    );
    expect(chart.el.querySelector("img, script")).toBeNull();
    chart.update([{ label: "flat", values: [5, 5] }]);
    expect(lines()).toEqual([
      ["rf-ui-series rf-ui-series-1", "0,150 1000,150"],
    ]);
    chart.update(
      Array.from({ length: 12 }, (_, i) => ({ label: `s${i}`, values: [i] })),
    );
    expect(chart.el.querySelectorAll(".rf-ui-legend li")).toHaveLength(8);
    chart.update([]);
    expect(lines()).toEqual([]);
    expect(document.getElementById(summaryId)?.textContent).toBe("No data");
    expect(() => chart.update({} as unknown as [])).toThrow(/array/);
  });

  it("renders a heatmap as a labelled table with bounded cells", () => {
    const ui = appUiKitRuntime(document);
    const map = ui.heatmap({
      label: "Failures by day",
      rows: ["api", hostile],
      columns: ["Mon", "Tue", "Wed"],
      values: [
        [0, 5, 10],
        [null, 2.5],
      ],
    });
    document.body.append(map.el);
    expect(map.el.getAttribute("role")).toBe("region");
    expect(map.el.querySelector("caption")?.textContent).toBe(
      "Failures by day",
    );
    expect(
      Array.from(
        map.el.querySelectorAll("th[scope=col]"),
        (n) => n.textContent,
      ),
    ).toEqual(["Mon", "Tue", "Wed"]);
    expect(
      Array.from(
        map.el.querySelectorAll("th[scope=row]"),
        (n) => n.textContent,
      ),
    ).toEqual(["api", hostile]);
    const cells = Array.from(map.el.querySelectorAll("tbody td"));
    expect(
      cells.map(
        (td) =>
          td.querySelector<HTMLElement>(".rf-ui-heat-fill")?.style.opacity ??
          null,
      ),
    ).toEqual(["0.08", "0.54", "1", null, "0.31", null]);
    expect(cells[1].getAttribute("title")).toBe("api \u00b7 Tue: 5");
    expect(cells[3].hasAttribute("data-empty")).toBe(true);
    expect(cells[3].textContent).toBe("\u2014");
    expect(cells[0].querySelector(".rf-ui-heat-value")?.className).toContain(
      "rf-ui-visually-hidden",
    );
    expect(map.el.querySelector(".rf-ui-note")?.textContent).toBe(
      "Scale 0 to 10",
    );
    expect(map.el.querySelector("img, script")).toBeNull();
    map.update({ values: Array.from({ length: 205 }, () => [1, 2]) });
    expect(map.el.querySelectorAll("tbody tr")).toHaveLength(200);
    expect(map.el.querySelector(".rf-ui-note")?.textContent).toBe(
      "Scale 1 to 2; showing 200 of 205 rows",
    );
    map.update({ values: [Array.from({ length: 120 }, (_, i) => i)] });
    expect(map.el.querySelectorAll("th[scope=col]")).toHaveLength(100);
    expect(map.el.querySelector(".rf-ui-note")?.textContent).toBe(
      "Scale 0 to 99; showing 100 of 120 columns",
    );
    expect(() => map.update({} as never)).toThrow(/values must be an array/);
    const shown = ui.heatmap({ showValues: true, values: [[7]] });
    expect(shown.el.querySelector(".rf-ui-heat-value")?.className).toBe(
      "rf-ui-heat-value",
    );
    expect(
      shown.el.querySelector<HTMLElement>(".rf-ui-heat-fill")?.style.opacity,
    ).toBe("1");
  });

  it("shows literal line diffs with numbers, context and limits", () => {
    const ui = appUiKitRuntime(document);
    const view = ui.diff({
      label: "src/a.ts",
      before: "a\n\tb\nc\n",
      after: "a\n  B <b>\nc\nd",
    });
    document.body.append(view.el);
    const rows = () =>
      Array.from(view.el.querySelectorAll("tbody tr"), (tr) => [
        tr.getAttribute("data-kind"),
        ...Array.from(tr.children, (td) => td.textContent),
      ]);
    expect(view.el.getAttribute("aria-label")).toBe("src/a.ts");
    expect(rows()).toEqual([
      ["ctx", "1", "1", "", "a"],
      ["del", "2", "", "\u2212Removed", "\tb"],
      ["add", "", "2", "+Added", "  B <b>"],
      ["ctx", "3", "3", "", "c"],
      ["add", "", "4", "+Added", "d"],
    ]);
    expect(view.stats).toEqual({
      added: 2,
      removed: 1,
      truncated: false,
      simplified: false,
    });
    expect(view.el.querySelector(".rf-ui-diff-counts")?.textContent).toBe(
      "+2 added,\u22121 removed",
    );
    expect(view.el.querySelector("b, img, script")).toBeNull();

    const before = Array.from({ length: 20 }, (_, i) => `line ${i + 1}`).join(
      "\n",
    );
    view.update({ before, after: before.replace("line 10", "line ten") });
    const collapsed = rows();
    expect(collapsed.map((row) => row[0])).toEqual([
      "skip",
      "ctx",
      "ctx",
      "ctx",
      "del",
      "add",
      "ctx",
      "ctx",
      "ctx",
      "skip",
    ]);
    expect(collapsed[0]).toEqual(["skip", "\u22ef 6 unchanged lines"]);
    expect(collapsed[9]).toEqual(["skip", "\u22ef 7 unchanged lines"]);
    expect(collapsed[5]).toEqual(["add", "", "10", "+Added", "line ten"]);

    view.update({ before: "same", after: "same" });
    expect(rows()).toEqual([]);
    expect(view.el.querySelector(".rf-ui-note")?.textContent).toBe(
      "No differences",
    );

    view.update({
      patch: [
        "diff --git a/x.ts b/x.ts",
        "--- a/x.ts",
        "+++ b/x.ts",
        "@@ -10,3 +10,3 @@ function f() {",
        " keep",
        "--- not a header",
        "+++ added literally",
        " tail",
        "\\ No newline at end of file",
      ].join("\n"),
    });
    expect(rows()).toEqual([
      ["file", "diff --git a/x.ts b/x.ts"],
      ["file", "--- a/x.ts"],
      ["file", "+++ b/x.ts"],
      ["hunk", "@@ -10,3 +10,3 @@ function f() {"],
      ["ctx", "10", "10", "", "keep"],
      ["del", "11", "", "\u2212Removed", "-- not a header"],
      ["add", "", "11", "+Added", "++ added literally"],
      ["ctx", "12", "12", "", "tail"],
      ["meta", "\\ No newline at end of file"],
    ]);
    expect(view.stats.added).toBe(1);

    const big = ui.diff({
      maxLines: 5,
      before: Array.from({ length: 2100 }, (_, i) => `a${i}`).join("\n"),
      after: Array.from({ length: 2100 }, (_, i) => `b${i}`).join("\n"),
    });
    expect(big.stats).toEqual({
      added: 2100,
      removed: 2100,
      truncated: true,
      simplified: true,
    });
    expect(big.el.querySelectorAll("tbody tr")).toHaveLength(5);
    expect(big.el.querySelector(".rf-ui-note")?.textContent).toBe(
      "Large change shown as a full replacement; 4195 more lines not shown",
    );
    expect(() => view.update({ before: 42 } as never)).toThrow(
      /before must be a string/,
    );
    expect(() => view.update(null as never)).toThrow(/object/);
  });

  it("builds labelled schema forms that validate before submitting", async () => {
    const ui = appUiKitRuntime(document);
    const onSubmit = vi.fn();
    const onChange = vi.fn();
    const form = ui.form({
      label: "Run settings",
      submitLabel: "Run",
      fields: [
        {
          name: "title",
          label: hostile,
          required: true,
          help: "Shown in the log",
          maxLength: 20,
        },
        {
          name: "count",
          type: "integer",
          label: "Count",
          min: 1,
          max: 10,
          value: 3,
        },
        {
          name: "mode",
          type: "select",
          required: true,
          options: ["fast", { value: "slow", label: "Slow and careful" }],
        },
        { name: "notes", type: "textarea" },
        {
          name: "confirm",
          type: "boolean",
          label: "I understand",
          required: true,
        },
      ],
      onSubmit,
      onChange,
    });
    document.body.append(form.el);
    const q = <T extends Element>(selector: string) => {
      const node = form.el.querySelector<T>(selector);
      if (!node) throw new Error(`missing ${selector}`);
      return node;
    };
    expect(form.el.getAttribute("role")).toBe("form");
    expect(form.el.getAttribute("aria-label")).toBe("Run settings");
    for (const input of Array.from(
      form.el.querySelectorAll("input, select, textarea"),
    ))
      expect(form.el.querySelector(`label[for="${input.id}"]`)).not.toBeNull();
    const title = q<HTMLInputElement>("input[name=title]");
    expect(q(`label[for="${title.id}"]`).textContent).toBe(hostile + " *");
    expect(title.getAttribute("aria-required")).toBe("true");
    expect(title.maxLength).toBe(20);
    expect(form.el.querySelector("img, script")).toBeNull();
    expect(
      Array.from(q("select[name=mode]").querySelectorAll("option"), (o) => [
        o.getAttribute("value"),
        o.textContent,
      ]),
    ).toEqual([
      ["", "Select\u2026"],
      ["fast", "fast"],
      ["slow", "Slow and careful"],
    ]);
    expect(form.values()).toEqual({
      title: "",
      count: 3,
      mode: "",
      notes: "",
      confirm: false,
    });
    const submit = q<HTMLButtonElement>(".rf-ui-form-actions button");
    const status = q(".rf-ui-form-actions [role=status]");
    expect(submit.textContent).toBe("Run");
    expect(submit.type).toBe("button");
    submit.click();
    expect(onSubmit).not.toHaveBeenCalled();
    expect(title.getAttribute("aria-invalid")).toBe("true");
    const described = (title.getAttribute("aria-describedby") ?? "").split(" ");
    expect(described).toHaveLength(2);
    expect(document.getElementById(described[0])?.textContent).toBe(
      "Shown in the log",
    );
    expect(document.getElementById(described[1])?.textContent).toBe("Required");
    expect(document.activeElement).toBe(title);
    expect(status.textContent).toBe("Fix 3 fields");
    title.value = "Nightly";
    title.dispatchEvent(new Event("input"));
    expect(title.hasAttribute("aria-invalid")).toBe(false);
    expect(onChange).toHaveBeenLastCalledWith(
      expect.objectContaining({ title: "Nightly" }),
    );
    const count = q<HTMLInputElement>("input[name=count]");
    count.value = "2.5";
    expect(form.validate().errors.count).toBe("Enter a whole number");
    count.value = "99";
    expect(form.validate().errors.count).toBe("Must be at most 10");
    form.setValues({ count: 4, mode: "slow", confirm: true, unknown: "x" });
    key(title, "Enter");
    expect(onSubmit).toHaveBeenCalledWith({
      title: "Nightly",
      count: 4,
      mode: "slow",
      notes: "",
      confirm: true,
    });
    onSubmit.mockImplementationOnce(() =>
      Promise.reject(new Error("Server said no")),
    );
    submit.click();
    expect(submit.disabled).toBe(true);
    expect(form.el.getAttribute("aria-busy")).toBe("true");
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(submit.disabled).toBe(false);
    expect(status.textContent).toBe("Server said no");
    expect(status.getAttribute("aria-live")).toBe("assertive");
    form.setErrors({ title: "Already taken", _form: "Quota exceeded" });
    expect(title.getAttribute("aria-invalid")).toBe("true");
    expect(q(".rf-ui-field-error:not([hidden])").textContent).toBe(
      "Already taken",
    );
    expect(status.textContent).toBe("Quota exceeded");
    form.reset();
    expect(form.values()).toEqual({
      title: "",
      count: 3,
      mode: "",
      notes: "",
      confirm: false,
    });
    expect(title.hasAttribute("aria-invalid")).toBe(false);

    const fromSchema = ui.form({
      schema: {
        properties: {
          name: { type: "string", title: "Name", default: "demo" },
          retries: { type: "integer", minimum: 0, default: 2 },
          level: { enum: ["low", "high"], default: "high" },
          dry: { type: "boolean", description: "Only plan", default: true },
        },
        required: ["name"],
      },
    });
    expect(fromSchema.values()).toEqual({
      name: "demo",
      retries: 2,
      level: "high",
      dry: true,
    });
    expect(
      fromSchema.el.querySelector("input[name=dry]")?.getAttribute("type"),
    ).toBe("checkbox");
    expect(
      fromSchema.el
        .querySelector("input[name=name]")
        ?.getAttribute("aria-required"),
    ).toBe("true");
    expect(() => ui.form({ fields: [{ name: "__proto__" }] })).toThrow(
      /invalid field name/,
    );
    expect(() => ui.form({ fields: [{ name: "a b" }] })).toThrow(
      /invalid field name/,
    );
    expect(() =>
      ui.form({ fields: [{ name: "a", type: "file" as never }] }),
    ).toThrow(/unsupported field type/);
    expect(() =>
      ui.form({ schema: { properties: { tags: { type: "array" } } } }),
    ).toThrow(/unsupported schema type/);
    expect(() => ui.form({ fields: [] })).toThrow(/fields are required/);
  });

  it("inspects nested values compactly with cycle, depth and size limits", () => {
    const ui = appUiKitRuntime(document);
    const value: Record<string, unknown> = {
      name: hostile,
      count: 3,
      nothing: null,
      when: new Date(Date.UTC(2024, 0, 1)),
      list: Array.from({ length: 300 }, (_, i) => i),
      nested: { deeper: { deepest: { bottom: 1 } } },
      map: new Map([["k", 1]]),
    };
    value.self = value;
    Object.defineProperty(value, "boom", {
      enumerable: true,
      get() {
        throw new Error("nope");
      },
    });
    const view = ui.inspector({
      label: "Payload",
      value,
      maxEntries: 20,
      maxDepth: 3,
    });
    document.body.append(view.el);
    expect(view.el.getAttribute("role")).toBe("group");
    expect(view.el.getAttribute("aria-label")).toBe("Payload");
    expect(view.el.querySelector("img, script")).toBeNull();
    const leaves = new Map(
      Array.from(view.el.querySelectorAll(".rf-ui-inspect-value"), (node) => [
        node.previousElementSibling?.textContent,
        [node.textContent, node.getAttribute("data-type")],
      ]),
    );
    expect(leaves.get("name")).toEqual([JSON.stringify(hostile), "string"]);
    expect(leaves.get("count")).toEqual(["3", "number"]);
    expect(leaves.get("nothing")).toEqual(["null", "null"]);
    expect(leaves.get("when")).toEqual(["2024-01-01T00:00:00.000Z", "date"]);
    expect(leaves.get("self")).toEqual(["[circular]", "error"]);
    expect(leaves.get("boom")).toEqual(["[unreadable]", "error"]);
    expect(leaves.get("deepest")).toEqual(["{1 key} \u2026", "object"]);
    expect(leaves.get("k")).toEqual(["1", "number"]);
    const previews = Array.from(
      view.el.querySelectorAll("summary"),
      (node) => node.textContent,
    );
    expect(previews).toEqual([
      "{9 keys}",
      "listArray(300)",
      "nested{1 key}",
      "deeper{1 key}",
      "mapMap(1)",
    ]);
    const details = Array.from(view.el.querySelectorAll("details"));
    expect(details.map((node) => node.open)).toEqual([
      true,
      false,
      false,
      false,
      false,
    ]);
    expect(view.el.querySelector(".rf-ui-inspect-more")?.textContent).toBe(
      "\u2026 280 more",
    );
    view.update(42);
    expect(view.el.textContent).toBe("42");
  });

  it("stays self-contained when serialized into the sandbox document", () => {
    // The SDK ships `appUiKitRuntime.toString()` into the app frame, so the
    // body must not reference anything outside itself.
    // eslint-disable-next-line @typescript-eslint/no-implied-eval
    const factory = new Function(
      "doc",
      `return (${appUiKitRuntime.toString()})(doc);`,
    ) as (doc: Document) => AppUiKit;
    const ui = factory(document);
    document.body.append(
      ui.timeline({ items: [{ title: "start" }] }).el,
      ui.lineChart({ series: [{ label: "a", values: [1, 2] }] }).el,
      ui.heatmap({ values: [[1, 2]] }).el,
      ui.diff({ before: "a", after: "b" }).el,
      ui.form({ fields: [{ name: "a" }] }).el,
      ui.inspector({ value: { a: [1] } }).el,
      ui.table({ columns: ["a"], rows: [["x"], ["y"]], pageSize: 1 }).el,
    );
    expect(document.querySelectorAll(`#${APP_UI_STYLE_ID}`)).toHaveLength(1);
    expect(document.body.querySelectorAll("polyline")).toHaveLength(1);
    expect(document.body.querySelectorAll("tr[data-kind=add]")).toHaveLength(1);
    expect(
      document.body.querySelector(".rf-ui-pager")?.hasAttribute("hidden"),
    ).toBe(false);
  });
});
