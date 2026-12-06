import { describe, expect, it, vi } from "vitest";

import { fireEvent, render, screen } from "../../../utils/test-utils";
import { ToolboxCommandForm } from "./ToolboxCommandForm";

describe("Customization form numeric fields", () => {
  it("does not patch NaN for toolbox selection range inputs", () => {
    const onPatch = vi.fn();
    render(
      <ToolboxCommandForm
        config={{ selection_needed: [1, 100], messages: [] }}
        onPatch={onPatch}
      />,
    );

    fireEvent.change(screen.getByDisplayValue("1"), {
      target: { value: "abc" },
    });

    expect(onPatch).not.toHaveBeenCalled();
  });
});
