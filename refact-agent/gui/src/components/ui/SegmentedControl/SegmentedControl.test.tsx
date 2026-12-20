import { screen } from "@testing-library/react";
import { Circle } from "lucide-react";
import { describe, expect, it } from "vitest";

import { render } from "../../../utils/test-utils";
import { Icon } from "../Icon";
import { SegmentedControl } from "./SegmentedControl";

const options = [
  { value: "compact", label: "Compact" },
  { value: "regular", label: "Regular" },
  { value: "roomy", label: "Roomy" },
];

function GlobeIcon() {
  return (
    <svg aria-hidden="true" data-testid="globe-icon" viewBox="0 0 16 16">
      <circle cx="8" cy="8" r="6" />
    </svg>
  );
}

function CustomLabel() {
  return <span>Custom component label</span>;
}

describe("SegmentedControl", () => {
  it("names icon-only segments and shows the hint on keyboard focus", async () => {
    const { user } = render(
      <SegmentedControl
        options={[
          {
            value: "global",
            label: <GlobeIcon />,
            iconOnly: true,
            ariaLabel: "Global scope",
            tooltip: "Apply across all projects",
          },
          { value: "project", label: "Project" },
        ]}
        value="global"
        onValueChange={() => undefined}
      />,
    );

    expect(screen.getByRole("radio", { name: "Global scope" })).toBeChecked();
    expect(screen.getByTestId("globe-icon")).toBeInTheDocument();
    await user.tab();
    expect(screen.getByRole("radio", { name: "Global scope" })).toHaveFocus();
    expect(await screen.findByRole("tooltip")).toHaveTextContent(
      "Apply across all projects",
    );
  });

  it("auto-detects intrinsic svg and shared Icon labels as icon-only", () => {
    render(
      <SegmentedControl
        options={[
          {
            value: "svg",
            label: (
              <svg aria-hidden="true" viewBox="0 0 16 16">
                <circle cx="8" cy="8" r="6" />
              </svg>
            ),
          },
          { value: "icon", label: <Icon icon={Circle} size="sm" /> },
        ]}
        value="icon"
        onValueChange={() => undefined}
      />,
    );

    expect(screen.getByRole("radio", { name: "svg" })).not.toBeChecked();
    expect(screen.getByRole("radio", { name: "icon" })).toBeChecked();
  });

  it("does not infer icon-only layout for custom component labels", () => {
    render(
      <SegmentedControl
        options={[
          { value: "custom", label: <CustomLabel /> },
          { value: "text", label: "Text label" },
        ]}
        value="custom"
        onValueChange={() => undefined}
      />,
    );

    expect(
      screen.getByRole("radio", { name: "Custom component label" }),
    ).toBeChecked();
    expect(screen.queryByRole("radio", { name: "custom" })).toBeNull();
  });

  it("renders an empty disabled root without an indicator", () => {
    const { container } = render(
      <SegmentedControl
        aria-label="Empty segments"
        options={[]}
        value="missing"
        onValueChange={() => undefined}
      />,
    );

    const root = screen.getByRole("radiogroup", { name: "Empty segments" });

    expect(root).toHaveAttribute("aria-disabled", "true");
    expect(root).toHaveStyle({
      "--rf-segment-count": "1",
      "--rf-segment-index": "0",
    });
    expect(container.querySelector("span[aria-hidden='true']")).toBeNull();
  });

  it("sizes content-layout segments to their labels without a shared indicator", () => {
    const { container } = render(
      <SegmentedControl
        layout="content"
        options={options}
        value="roomy"
        onValueChange={() => undefined}
      />,
    );

    expect(screen.getByRole("radiogroup")).toHaveAttribute(
      "data-layout",
      "content",
    );
    expect(container.querySelector("span[aria-hidden='true']")).toBeNull();
    expect(screen.getByRole("radio", { name: "Roomy" })).toBeChecked();
  });

  it("positions the selected indicator from segment variables", () => {
    const { container } = render(
      <SegmentedControl
        options={options}
        value="regular"
        onValueChange={() => undefined}
      />,
    );

    const root = screen.getByRole("radiogroup");
    const indicator = container.querySelector("span[aria-hidden='true']");

    expect(root).toHaveStyle({
      "--rf-segment-count": "3",
      "--rf-segment-index": "1",
    });
    expect(indicator).not.toBeNull();
  });

  it("keeps text segments labelled by their visible text", () => {
    render(
      <SegmentedControl
        options={options}
        value="compact"
        onValueChange={() => undefined}
      />,
    );

    expect(screen.getByRole("radio", { name: "Compact" })).toBeChecked();
    expect(screen.getByRole("radio", { name: "Regular" })).not.toBeChecked();
    expect(screen.getByText("Roomy")).toBeVisible();
  });
});
