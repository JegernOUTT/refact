import { render, screen, waitFor } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { Menu } from "./Menu";

describe("Menu virtual anchor", () => {
  it("measures a virtual point without introducing a DOM trigger", async () => {
    const getBoundingClientRect = vi.fn(() => new DOMRect(31, 47));
    const virtualRef = { current: { getBoundingClientRect } };
    render(
      <Menu open>
        <Menu.Anchor virtualRef={virtualRef} />
        <Menu.Content>
          <Menu.Item>Action</Menu.Item>
        </Menu.Content>
      </Menu>,
    );
    expect(
      screen.getByRole("menuitem", { name: "Action" }),
    ).toBeInTheDocument();
    expect(screen.queryByRole("button")).not.toBeInTheDocument();
    await waitFor(() => expect(getBoundingClientRect).toHaveBeenCalled());
  });
});
