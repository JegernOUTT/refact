import { render, screen } from "@testing-library/react";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { describe, expect, it } from "vitest";
import { Avatar, type AvatarSize } from "./Avatar";
import styles from "./Avatar.module.css";

const avatarCss = readFileSync(
  join(process.cwd(), "src/components/ui/Avatar/Avatar.module.css"),
  "utf8",
);
const tokensCss = readFileSync(
  join(process.cwd(), "src/styles/tokens.css"),
  "utf8",
);

const MOCKUP_PALETTE = {
  deep: [
    "#4c5ea8",
    "#2e7a5a",
    "#9a6a1f",
    "#b04a43",
    "#2b7b8f",
    "#77539f",
    "#a5612f",
    "#52637a",
  ],
  mid: [
    "#8798dc",
    "#62b28f",
    "#d1a553",
    "#dc7a73",
    "#6fbacc",
    "#b28fd4",
    "#d79f70",
    "#94a7bc",
  ],
  light: [
    "#d3daf6",
    "#c6e7d7",
    "#f3e0b9",
    "#f5cfcb",
    "#cbeaf1",
    "#e6d7f3",
    "#f4dcc8",
    "#dbe2ea",
  ],
};

const MARIA_K_PERSON = {
  background: "#b04a43",
  band: {
    fill: "#62b28f",
    x: "-16",
    y: "23",
    width: "96",
    height: "18",
    transform: "translate(8 11) rotate(300 32 32)",
  },
  disc: {
    fill: "#f3e0b9",
    cx: "28",
    cy: "43",
    r: "14",
  },
  line: {
    stroke: "#c6e7d7",
    x1: "-8",
    y1: "32",
    x2: "72",
    y2: "32",
    "stroke-width": "2.5",
    transform: "rotate(160 32 32)",
  },
};

const SAM_LEE_PERSON = {
  background: "#4c5ea8",
  band: {
    fill: "#d1a553",
    x: "-16",
    y: "17",
    width: "96",
    height: "30",
    transform: "translate(5 1) rotate(62 32 32)",
  },
  disc: {
    fill: "#dbe2ea",
    cx: "25",
    cy: "36",
    r: "13",
  },
  line: {
    stroke: "#f3e0b9",
    x1: "-8",
    y1: "32",
    x2: "72",
    y2: "32",
    "stroke-width": "2.5",
    transform: "rotate(14 32 32)",
  },
};

const MARIA_K_AGENT = {
  background: "#b04a43",
  glyph: "#c6e7d7",
  shapeRendering: "crispEdges",
  cells: [
    "8,17.6",
    "46.4,17.6",
    "17.6,17.6",
    "36.8,17.6",
    "27.2,27.2",
    "17.6,36.8",
    "36.8,36.8",
    "17.6,46.4",
    "36.8,46.4",
  ],
};

const OTTER_41_AGENT = {
  background: "#77539f",
  glyph: "#cbeaf1",
  shapeRendering: "crispEdges",
  cells: [
    "8,8",
    "46.4,8",
    "17.6,8",
    "36.8,8",
    "27.2,8",
    "17.6,17.6",
    "36.8,17.6",
    "17.6,27.2",
    "36.8,27.2",
    "8,36.8",
    "46.4,36.8",
    "17.6,46.4",
    "36.8,46.4",
  ],
};

const OTTER_42_AGENT = {
  background: "#52637a",
  glyph: "#f5cfcb",
  shapeRendering: "crispEdges",
  cells: [
    "17.6,17.6",
    "36.8,17.6",
    "27.2,17.6",
    "17.6,27.2",
    "36.8,27.2",
    "27.2,27.2",
    "8,36.8",
    "46.4,36.8",
    "17.6,46.4",
    "36.8,46.4",
  ],
};

const SIZES: [AvatarSize, string][] = [
  ["xs", "16px"],
  ["sm", "20px"],
  ["md", "28px"],
  ["lg", "36px"],
  ["xl", "52px"],
];

const PALETTE_CLASSES = Object.keys(MOCKUP_PALETTE).flatMap((tone) =>
  [1, 2, 3, 4, 5, 6, 7, 8].map((slot) => `${tone}${slot}`),
);

function rule(className: string): string {
  return (
    new RegExp(`\\.${className}\\s*\\{([^}]*)\\}`).exec(avatarCss)?.[1] ?? ""
  );
}

function token(name: string): string | undefined {
  return new RegExp(`${name}:\\s*([^;]+);`).exec(tokensCss)?.[1];
}

function paintOf(element: Element): string | undefined {
  const classes = PALETTE_CLASSES.filter((key) =>
    element.classList.contains(styles[key]),
  );
  expect(classes).toHaveLength(1);
  const variable = /color:\s*var\((--rf-avatar-[a-z]+-\d)\)/.exec(
    rule(classes[0]),
  )?.[1];
  return variable === undefined ? undefined : token(variable);
}

function attributes(element: Element, names: string[]) {
  return Object.fromEntries(
    names.map((name) => [name, element.getAttribute(name)]),
  );
}

function artParts(container: HTMLElement): Element[] {
  const svg = container.querySelector("svg");
  if (!svg) {
    throw new Error("Avatar rendered no svg");
  }
  expect(svg).toHaveAttribute("viewBox", "0 0 64 64");
  expect(svg).toHaveAttribute("aria-hidden", "true");
  expect(svg.querySelector("image, use, foreignObject, text")).toBeNull();
  expect(svg.outerHTML).not.toMatch(/#[0-9a-f]{3,8}/i);
  return Array.from(svg.children);
}

function personArt(name: string) {
  const { container } = render(<Avatar kind="person" name={name} />);
  const parts = artParts(container);
  expect(parts.map((part) => part.tagName.toLowerCase())).toEqual([
    "rect",
    "rect",
    "circle",
    "line",
  ]);
  const [background, band, disc, line] = parts;
  expect(attributes(background, ["width", "height", "fill"])).toEqual({
    width: "64",
    height: "64",
    fill: "currentColor",
  });
  expect(band).toHaveAttribute("fill", "currentColor");
  expect(disc).toHaveAttribute("fill", "currentColor");
  expect(line).toHaveAttribute("stroke", "currentColor");
  return {
    background: paintOf(background),
    band: {
      fill: paintOf(band),
      ...attributes(band, ["x", "y", "width", "height", "transform"]),
    },
    disc: { fill: paintOf(disc), ...attributes(disc, ["cx", "cy", "r"]) },
    line: {
      stroke: paintOf(line),
      ...attributes(line, [
        "x1",
        "y1",
        "x2",
        "y2",
        "stroke-width",
        "transform",
      ]),
    },
  };
}

function agentArt(name: string) {
  const { container } = render(<Avatar kind="agent" name={name} />);
  const parts = artParts(container);
  expect(parts.map((part) => part.tagName.toLowerCase())).toEqual([
    "rect",
    "g",
  ]);
  const [background, glyph] = parts;
  expect(background).toHaveAttribute("fill", "currentColor");
  expect(glyph).toHaveAttribute("fill", "currentColor");
  const cells = Array.from(glyph.children);
  for (const cell of cells) {
    expect(cell.tagName.toLowerCase()).toBe("rect");
    expect(attributes(cell, ["width", "height"])).toEqual({
      width: "9.6",
      height: "9.6",
    });
  }
  return {
    background: paintOf(background),
    glyph: paintOf(glyph),
    shapeRendering: glyph.getAttribute("shape-rendering"),
    cells: cells.map((cell) =>
      [cell.getAttribute("x"), cell.getAttribute("y")].join(","),
    ),
  };
}

describe("Avatar", () => {
  it("keeps the mockup palette in avatar design tokens", () => {
    for (const [tone, colors] of Object.entries(MOCKUP_PALETTE)) {
      colors.forEach((color, index) => {
        const name = `--rf-avatar-${tone}-${index + 1}`;
        expect(token(name)).toBe(color);
        expect(rule(`${tone}${index + 1}`)).toContain(`color: var(${name})`);
      });
    }
  });

  it("draws maria.k with the original person shapes", () => {
    expect(personArt("maria.k")).toEqual(MARIA_K_PERSON);
  });

  it("draws otter-41 with the original agent pixel glyph", () => {
    expect(agentArt("otter-41")).toEqual(OTTER_41_AGENT);
  });

  it("seeds the art from the case-folded name", () => {
    expect(personArt("Maria.K")).toEqual(MARIA_K_PERSON);
    expect(personArt("MARIA.K")).toEqual(MARIA_K_PERSON);
    expect(agentArt("Otter-41")).toEqual(OTTER_41_AGENT);
    expect(agentArt("OTTER-41")).toEqual(OTTER_41_AGENT);
  });

  it("gives different names different art", () => {
    const maria = personArt("maria.k");
    const sam = personArt("sam.lee");
    expect(sam).toEqual(SAM_LEE_PERSON);
    expect(sam.background).not.toBe(maria.background);
    expect(sam.band).not.toEqual(maria.band);

    const otter41 = agentArt("otter-41");
    const otter42 = agentArt("otter-42");
    expect(otter42).toEqual(OTTER_42_AGENT);
    expect(otter42.background).not.toBe(otter41.background);
    expect(otter42.cells).not.toEqual(otter41.cells);
  });

  it("draws people as rounded shapes and agents as round pixel glyphs", () => {
    const person = render(<Avatar kind="person" name="maria.k" />).container
      .firstElementChild;
    const agent = render(<Avatar kind="agent" name="maria.k" />).container
      .firstElementChild;

    expect(person).toHaveClass(styles.person);
    expect(person).not.toHaveClass(styles.agent);
    expect(agent).toHaveClass(styles.agent);
    expect(agent).not.toHaveClass(styles.person);
    expect(agentArt("maria.k")).toEqual(MARIA_K_AGENT);
    expect(rule("person")).toContain("border-radius: var(--rf-avatar-radius)");
    expect(token("--rf-avatar-radius")).toBe("26%");
    expect(rule("agent")).toContain("border-radius: var(--rf-radius-pill)");
  });

  it("labels the image with the name as written", () => {
    render(<Avatar kind="person" name="Maria.K" />);

    const avatar = screen.getByRole("img", { name: "Maria.K" });
    expect(avatar).not.toHaveAttribute("aria-hidden");
    expect(avatar.querySelector("svg")).toHaveAttribute("aria-hidden", "true");
  });

  it("hides a decorative avatar next to a visible name", () => {
    render(
      <span>
        <Avatar decorative kind="agent" name="otter-41" />
        otter-41
      </span>,
    );

    const avatar = screen.getByText("otter-41").firstElementChild;
    expect(avatar).toHaveAttribute("aria-hidden", "true");
    expect(avatar).not.toHaveAttribute("role");
    expect(avatar).not.toHaveAttribute("aria-label");
    expect(screen.queryByRole("img", { hidden: true })).toBeNull();
  });

  it("renders the name as text, never as markup", () => {
    const name = '<img src="x" onerror="alert(1)">';
    const { container } = render(<Avatar kind="person" name={name} />);

    expect(screen.getByRole("img", { name })).toBe(container.firstElementChild);
    expect(container.querySelector("img")).toBeNull();
  });

  it("defaults to the 20px mockup size", () => {
    const { container } = render(<Avatar kind="person" name="maria.k" />);

    expect(container.firstElementChild).toHaveClass(styles.sm);
    expect(token("--rf-avatar-sm")).toBe("20px");
  });

  it.each(SIZES)("sizes %s avatars from a %s token", (size, pixels) => {
    const { container } = render(
      <Avatar kind="agent" name="otter-41" size={size} />,
    );

    expect(container.firstElementChild).toHaveClass(styles[size]);
    expect(rule(size)).toContain(`width: var(--rf-avatar-${size})`);
    expect(rule(size)).toContain(`height: var(--rf-avatar-${size})`);
    expect(token(`--rf-avatar-${size}`)).toBe(pixels);
  });
});
