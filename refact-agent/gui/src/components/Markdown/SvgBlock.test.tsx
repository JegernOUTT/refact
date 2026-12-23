import { describe, expect, test } from "vitest";
import { render, screen } from "../../utils/test-utils";
import diagramStyles from "./DiagramBlock.module.css";
import { SvgBlock } from "./SvgBlock";

describe("SvgBlock", () => {
  test("fits a drawing that can scale into its box and leaves a fixed-size one scrollable", () => {
    expect(diagramStyles.diagram_fit).toBeTruthy();
    const scalable = render(
      <SvgBlock code='<svg viewBox="0 0 200 1600" width="200" height="1600"><rect width="200" height="1600"/></svg>' />,
    );
    expect(screen.getByTestId("svg-render")).toHaveClass(
      diagramStyles.diagram_fit,
    );
    scalable.unmount();

    const rect = '<rect width="200" height="1600"/>';
    const tall = `<svg viewBox="0 0 200 1600">${rect}</svg>`;
    for (const code of [
      `<svg width="200" height="1600">${rect}</svg>`,
      `<svg viewBox="0 0 200 1600" style="min-height: 1600px">${rect}</svg>`,
      tall + tall,
    ]) {
      const fixed = render(<SvgBlock code={code} />);
      expect(screen.getByTestId("svg-render")).toHaveClass(
        diagramStyles.svg_render,
      );
      expect(screen.getByTestId("svg-render")).not.toHaveClass(
        diagramStyles.diagram_fit,
      );
      fixed.unmount();
    }
  });
});
